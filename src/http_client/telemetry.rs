#[cfg(test)]
mod tests;

use std::error::Error as _;

use async_trait::async_trait;
use http::Extensions;
use opentelemetry::metrics::{Histogram, Meter};
use opentelemetry::{KeyValue, global};
use opentelemetry_http::HeaderInjector;
use opentelemetry_semantic_conventions::attribute::{
    HTTP_REQUEST_RESEND_COUNT, SERVER_ADDRESS, SERVER_PORT, URL_FULL, URL_SCHEME,
};
use opentelemetry_semantic_conventions::metric::HTTP_CLIENT_REQUEST_DURATION;
use reqwest::{Request, Response};
use reqwest_middleware::{Error, Middleware, Next, Result};
use tokio::time::Instant;
use tracing::{Instrument, Span};
use tracing_opentelemetry::OpenTelemetrySpanExt;

use crate::telemetry::http::{Exchange, Side, duration_histogram, redact_url, span_name};

/// Gives each attempt a span and a duration, and passes the trace on to the server.
pub(super) struct Telemetry {
    duration: Histogram<f64>,
}

/// How many attempts of the request came before; kept in its extensions.
#[derive(Clone, Copy, Default)]
struct Attempts(i64);

/// When `Resilience` gives up on the attempt; left in the extensions of the request, because the
/// attempt is then only dropped and cannot tell why.
#[derive(Clone, Copy, Default)]
pub(super) struct Deadline(pub(super) Option<Instant>);

impl Telemetry {
    pub(super) fn new(meter: &Meter) -> Self {
        Self {
            duration: duration_histogram(
                meter,
                HTTP_CLIENT_REQUEST_DURATION,
                "Duration of HTTP client requests.",
            ),
        }
    }

    fn start(&self, request: &mut Request, resends: i64, deadline: Deadline) -> Exchange {
        let name = span_name(request.method(), None);
        let span = tracing::info_span!("request", otel.name = name, otel.kind = "client");
        global::get_text_map_propagator(|propagator| {
            let context = span.context();
            propagator.inject_context(&context, &mut HeaderInjector(request.headers_mut()));
        });

        let url = request.url();
        span.set_attribute(URL_FULL, redact_url(url).to_string());
        if resends > 0 {
            span.set_attribute(HTTP_REQUEST_RESEND_COUNT, resends);
        }
        let mut attributes = vec![KeyValue::new(URL_SCHEME, url.scheme().to_owned())];
        if let Some(host) = url.host_str() {
            attributes.push(KeyValue::new(SERVER_ADDRESS, host.to_owned()));
        }
        if let Some(port) = url.port_or_known_default() {
            attributes.push(KeyValue::new(SERVER_PORT, i64::from(port)));
        }
        for attribute in &attributes {
            span.set_attribute(attribute.key.clone(), attribute.value.clone());
        }
        let duration = self.duration.clone();
        let side = Side::Client {
            deadline: deadline.0,
        };
        Exchange::start(side, span, request.method(), duration, attributes)
    }
}

#[async_trait]
impl Middleware for Telemetry {
    async fn handle(
        &self,
        mut request: Request,
        extensions: &mut Extensions,
        next: Next<'_>,
    ) -> Result<Response> {
        let attempts = extensions.get_or_insert_default::<Attempts>();
        let resends = attempts.0;
        attempts.0 += 1;
        let deadline = extensions.get().copied().unwrap_or_default();

        let mut exchange = self.start(&mut request, resends, deadline);
        let span: Span = exchange.span.clone();
        async move {
            let mut outcome = next.run(request, extensions).await;
            match &mut outcome {
                Ok(response) => {
                    exchange.protocol(response.version());
                    exchange.respond(response.status());
                    exchange.end();
                }
                Err(error) => {
                    // The text of the error has the URL, and applications log it.
                    if let Some(url) = error.url_mut() {
                        *url = redact_url(url);
                    }
                    exchange.fail(error_type(error), root_cause(error));
                }
            }
            outcome
        }
        .instrument(span)
        .await
    }
}

fn error_type(error: &Error) -> &'static str {
    if error.is_timeout() {
        "timeout"
    } else if error.is_connect() {
        "connect"
    } else if error.is_request() {
        "request"
    } else {
        "_OTHER"
    }
}

/// The innermost error: the outer ones only say that a request failed, and to which URL.
fn root_cause(error: &Error) -> String {
    let mut cause = error.source();
    while let Some(deeper) = cause.and_then(|cause| cause.source()) {
        cause = Some(deeper);
    }
    cause.map(ToString::to_string).unwrap_or_default()
}
