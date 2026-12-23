//! Telemetry of an axum server.

mod body;
#[cfg(test)]
mod tests;

use std::any::type_name;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use axum::BoxError;
use axum::body::{Body, Bytes, HttpBody};
use axum::extract::MatchedPath;
use axum::http::header::{HOST, HeaderMap, USER_AGENT};
use axum::http::uri::Authority;
use axum::http::{Method, Request, Response};
use opentelemetry::metrics::{Histogram, Meter, UpDownCounter};
use opentelemetry::{KeyValue, context::FutureExt as _, global};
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
use crate::telemetry::sampler::untraced;
use body::{Ongoing, end_with_body};

/// Not in the released constants without a feature: the conventions still call it experimental.
const HTTP_SERVER_ACTIVE_REQUESTS: &str = "http.server.active_requests";

/// Gives each request a span and records the metrics `http.server.request.duration` and
/// `http.server.active_requests`.
///
/// The span continues the trace of the caller and is the parent of the spans and logs of the
/// handlers and of streamed response bodies. A request ends, for the span and both metrics, when the
/// last of its response body goes to the server, or when the client disconnects. A WebSocket counts
/// as finished at the handshake: an open one is not among the active requests.
///
/// Requests to `/health` and `/alive`, and all below them, have metrics but no span, and neither has
/// what they call: health checks start no traces. Without [`telemetry::init`](crate::telemetry::init)
/// the latter needs a sampler that follows the parent, such as `Sampler::ParentBased` of the
/// OpenTelemetry SDK; `Sampler::AlwaysOn` traces what a check does.
///
/// `server.address` and `url.scheme` are those of the request as it arrived. Headers of a proxy, such
/// as `Forwarded` and `X-Forwarded-Host`, are ignored.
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
///
/// An application that sets up `tracing` itself needs the layer of `tracing-opentelemetry` 0.34, the
/// version of this crate. With another one spans have no attributes and do not continue the trace.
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

impl<S, RequestBody, ResponseBody> Service<Request<RequestBody>> for TelemetryService<S>
where
    S: Service<Request<RequestBody>, Response = Response<ResponseBody>>,
    S::Future: Send + 'static,
    ResponseBody: HttpBody<Data = Bytes> + Send + 'static,
    ResponseBody::Error: Into<BoxError>,
{
    type Response = Response<Body>;
    type Error = S::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Response<Body>, S::Error>> + Send>>;

    fn poll_ready(&mut self, context: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(context)
    }

    fn call(&mut self, request: Request<RequestBody>) -> Self::Future {
        let untraced = is_health_check(request.uri().path()).then(untraced);
        let is_head = request.method() == Method::HEAD;
        let mut ongoing = Ongoing {
            _active: self.instruments.count(&request),
            exchange: self.instruments.start(&request, untraced.is_none()),
        };
        let span = ongoing.exchange.span.clone();
        let response = {
            let _attached = untraced.clone().map(opentelemetry::Context::attach);
            span.in_scope(|| self.inner.call(request))
        };
        let respond = async move {
            match response.await {
                Ok(response) => {
                    ongoing.exchange.respond(response.status());
                    Ok(end_with_body(response.map(Body::new), ongoing, is_head))
                }
                Err(error) => {
                    let error_type = type_name::<S::Error>();
                    ongoing.exchange.fail(error_type, String::new());
                    Err(error)
                }
            }
        };
        match untraced {
            Some(context) => Box::pin(respond.with_context(context)),
            None => Box::pin(respond.instrument(span)),
        }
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

    fn start<Body>(&self, request: &Request<Body>, traced: bool) -> Exchange {
        let route = request.extensions().get::<MatchedPath>();
        let route = route.map(MatchedPath::as_str);
        let mut attributes = vec![KeyValue::new(URL_SCHEME, scheme(request))];
        if let Some(route) = route {
            attributes.push(KeyValue::new(HTTP_ROUTE, route.to_owned()));
        }
        let span = if traced {
            span(request, route, &attributes)
        } else {
            Span::none()
        };
        let duration = self.duration.clone();
        let mut exchange =
            Exchange::start(Side::Server, span, request.method(), duration, attributes);
        // A response of a handler does not have the version yet.
        exchange.protocol(request.version());
        exchange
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
