//! Telemetry of an axum server.

#[cfg(test)]
mod tests;

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use axum::extract::MatchedPath;
use axum::http::header::{HOST, HeaderMap, USER_AGENT};
use axum::http::uri::Authority;
use axum::http::{Request, Response};
use opentelemetry::metrics::{Histogram, Meter, UpDownCounter};
use opentelemetry::{KeyValue, global};
use opentelemetry_http::HeaderExtractor;
use opentelemetry_semantic_conventions::attribute::{
    HTTP_REQUEST_METHOD, HTTP_ROUTE, SERVER_ADDRESS, SERVER_PORT, URL_PATH, URL_QUERY, URL_SCHEME,
    USER_AGENT_ORIGINAL,
};
use opentelemetry_semantic_conventions::metric::HTTP_SERVER_REQUEST_DURATION;
use tower_layer::Layer;
use tower_service::Service;
use tracing::{Instrument, Span};
use tracing_opentelemetry::OpenTelemetrySpanExt;

use crate::telemetry::http::{
    Exchange, Side, duration_histogram, method_name, redact_query, span_name,
};

/// Not in the released constants without a feature: the conventions still call it experimental.
const HTTP_SERVER_ACTIVE_REQUESTS: &str = "http.server.active_requests";

/// Gives each request a span and records the metrics `http.server.request.duration` and
/// `http.server.active_requests`.
///
/// The span continues the trace of the caller and is the parent of the spans and logs of the
/// handlers. Requests to `/health` and `/alive` get none, only metrics. Span and duration end when
/// the response headers are ready, before the body is sent.
///
/// Create it after [`telemetry::init`](crate::telemetry::init), which sets the meter provider, and
/// add it after the routes, so that it sees which one matched:
///
/// ```
/// use aspire_service_defaults::axum::TelemetryLayer;
///
/// let app: axum::Router = axum::Router::new()
///     .route("/", axum::routing::get(|| async { "hello" }))
///     .layer(TelemetryLayer::new());
/// ```
#[derive(Debug, Clone)]
pub struct TelemetryLayer(Arc<Instruments>);

impl TelemetryLayer {
    /// Records to the global meter provider.
    #[must_use]
    pub fn new() -> Self {
        Self::with_meter(&global::meter(env!("CARGO_PKG_NAME")))
    }

    fn with_meter(meter: &Meter) -> Self {
        Self(Arc::new(Instruments {
            duration: duration_histogram(
                meter,
                HTTP_SERVER_REQUEST_DURATION,
                "Duration of HTTP server requests.",
            ),
            active: meter
                .i64_up_down_counter(HTTP_SERVER_ACTIVE_REQUESTS)
                .with_unit("{request}")
                .with_description("Number of active HTTP server requests.")
                .build(),
        }))
    }
}

impl Default for TelemetryLayer {
    fn default() -> Self {
        Self::new()
    }
}

impl<S> Layer<S> for TelemetryLayer {
    type Service = TelemetryService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        TelemetryService {
            inner,
            instruments: Arc::clone(&self.0),
        }
    }
}

/// The service [`TelemetryLayer`] makes.
#[derive(Debug, Clone)]
pub struct TelemetryService<S> {
    inner: S,
    instruments: Arc<Instruments>,
}

impl<S, Body, ResponseBody> Service<Request<Body>> for TelemetryService<S>
where
    S: Service<Request<Body>, Response = Response<ResponseBody>>,
    S::Future: Send + 'static,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = Pin<Box<dyn Future<Output = Result<S::Response, S::Error>> + Send>>;

    fn poll_ready(&mut self, context: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(context)
    }

    fn call(&mut self, request: Request<Body>) -> Self::Future {
        let active = self.instruments.count(&request);
        let exchange = self.instruments.start(&request);
        let span = exchange.span.clone();
        let response = span.in_scope(|| self.inner.call(request));
        let respond = async move {
            let _active = active;
            let response = response.await?;
            exchange.respond(response.status(), response.version());
            Ok(response)
        };
        Box::pin(respond.instrument(span))
    }
}

#[derive(Debug)]
struct Instruments {
    duration: Histogram<f64>,
    active: UpDownCounter<i64>,
}

impl Instruments {
    fn count<Body>(&self, request: &Request<Body>) -> Active {
        let attributes = [
            KeyValue::new(HTTP_REQUEST_METHOD, method_name(request.method())),
            KeyValue::new(URL_SCHEME, scheme(request)),
        ];
        self.active.add(1, &attributes);
        Active {
            counter: self.active.clone(),
            attributes,
        }
    }

    fn start<Body>(&self, request: &Request<Body>) -> Exchange {
        let route = request.extensions().get::<MatchedPath>();
        let route = route.map(MatchedPath::as_str);
        let mut attributes = vec![KeyValue::new(URL_SCHEME, scheme(request))];
        if let Some(route) = route {
            attributes.push(KeyValue::new(HTTP_ROUTE, route.to_owned()));
        }
        let span = if is_health_check(request.uri().path()) {
            Span::none()
        } else {
            span(request, route, &attributes)
        };
        let duration = self.duration.clone();
        Exchange::start(Side::Server, span, request.method(), duration, attributes)
    }
}

fn span<Body>(request: &Request<Body>, route: Option<&str>, attributes: &[KeyValue]) -> Span {
    let name = span_name(request.method(), route);
    let span = tracing::info_span!("request", otel.name = name, otel.kind = "server");
    let parent = global::get_text_map_propagator(|propagator| {
        propagator.extract(&HeaderExtractor(request.headers()))
    });
    // Fails when no OpenTelemetry layer is installed, and then there is nothing to do.
    let _ = span.set_parent(parent);

    for attribute in attributes {
        span.set_attribute(attribute.key.clone(), attribute.value.clone());
    }
    span.set_attribute(URL_PATH, request.uri().path().to_owned());
    if let Some(query) = request.uri().query() {
        span.set_attribute(URL_QUERY, redact_query(query));
    }
    if let Some(authority) = authority(request) {
        span.set_attribute(SERVER_ADDRESS, authority.host().to_owned());
        if let Some(port) = authority.port_u16() {
            span.set_attribute(SERVER_PORT, i64::from(port));
        }
    }
    if let Some(agent) = header(request.headers(), &USER_AGENT) {
        span.set_attribute(USER_AGENT_ORIGINAL, agent.to_owned());
    }
    span
}

/// The paths the .NET template leaves out, `/health` and `/alive` with everything below.
fn is_health_check(path: &str) -> bool {
    ["/health", "/alive"].iter().any(|prefix| {
        path.strip_prefix(prefix)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    })
}

/// Only HTTP/2 requests say whether they came over TLS.
fn scheme<Body>(request: &Request<Body>) -> &'static str {
    match request.uri().scheme_str() {
        Some("https") => "https",
        _ => "http",
    }
}

/// The host the client asked for.
fn authority<Body>(request: &Request<Body>) -> Option<Authority> {
    let requested = request.uri().authority().cloned();
    requested.or_else(|| header(request.headers(), &HOST)?.parse().ok())
}

fn header<'a>(headers: &'a HeaderMap, name: &axum::http::HeaderName) -> Option<&'a str> {
    headers.get(name)?.to_str().ok()
}

/// A request in progress; takes itself off the count also when it is dropped halfway.
struct Active {
    counter: UpDownCounter<i64>,
    attributes: [KeyValue; 2],
}

impl Drop for Active {
    fn drop(&mut self) {
        self.counter.add(-1, &self.attributes);
    }
}
