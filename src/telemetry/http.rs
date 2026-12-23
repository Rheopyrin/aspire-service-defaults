//! What the telemetry of the HTTP server and client have in common, after the OpenTelemetry
//! semantic conventions for HTTP.

use std::borrow::Cow;
use std::time::Instant;

use http::{Method, StatusCode, Version};
use opentelemetry::metrics::{Histogram, Meter};
use opentelemetry::trace::{Status, TraceContextExt};
use opentelemetry::{KeyValue, Value};
use opentelemetry_semantic_conventions::attribute::{
    ERROR_TYPE, HTTP_REQUEST_METHOD, HTTP_REQUEST_METHOD_ORIGINAL, HTTP_RESPONSE_STATUS_CODE,
    NETWORK_PROTOCOL_VERSION,
};
use tracing::Span;
use tracing_opentelemetry::OpenTelemetrySpanExt;

/// The bucket boundaries the conventions advise, in seconds.
const DURATION_BOUNDARIES: [f64; 14] = [
    0.005, 0.01, 0.025, 0.05, 0.075, 0.1, 0.25, 0.5, 0.75, 1.0, 2.5, 5.0, 7.5, 10.0,
];
const REDACTED: &str = "REDACTED";

pub(crate) fn duration_histogram(
    meter: &Meter,
    name: &'static str,
    description: &'static str,
) -> Histogram<f64> {
    meter
        .f64_histogram(name)
        .with_unit("s")
        .with_description(description)
        .with_boundaries(DURATION_BOUNDARIES.to_vec())
        .build()
}

/// The method as an attribute: a client may send any text, metrics need a fixed set.
pub(crate) fn method_name(method: &Method) -> &'static str {
    match *method {
        Method::GET => "GET",
        Method::POST => "POST",
        Method::PUT => "PUT",
        Method::DELETE => "DELETE",
        Method::HEAD => "HEAD",
        Method::OPTIONS => "OPTIONS",
        Method::PATCH => "PATCH",
        Method::CONNECT => "CONNECT",
        Method::TRACE => "TRACE",
        Method::QUERY => "QUERY",
        _ => "_OTHER",
    }
}

/// The name of a span: the method, and the route when there is one.
pub(crate) fn span_name(method: &Method, route: Option<&str>) -> String {
    let method = match method_name(method) {
        "_OTHER" => "HTTP",
        known => known,
    };
    route.map_or_else(|| method.to_owned(), |route| format!("{method} {route}"))
}

/// The query with its values hidden: they may be secrets or personal data.
pub(crate) fn redact_query(query: &str) -> String {
    query
        .split('&')
        .map(|pair| {
            pair.split_once('=').map_or_else(
                || REDACTED.to_owned(),
                |(key, _)| format!("{key}={REDACTED}"),
            )
        })
        .collect::<Vec<_>>()
        .join("&")
}

/// The URL with its credentials and the values of its query hidden.
#[cfg(feature = "reqwest")]
pub(crate) fn redact_url(url: &url::Url) -> url::Url {
    let mut url = url.clone();
    // These fail only for URLs that cannot have credentials.
    if !url.username().is_empty() || url.password().is_some() {
        let _ = url.set_username(REDACTED);
        let _ = url.set_password(Some(REDACTED));
    }
    let query = url.query().map(redact_query);
    url.set_query(query.as_deref());
    url.set_fragment(None);
    url
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum Side {
    #[cfg(feature = "axum")]
    Server,
    #[cfg(feature = "reqwest")]
    Client {
        /// When the request is dropped for want of an answer.
        deadline: Option<tokio::time::Instant>,
    },
}

/// One request being answered. Records its duration and outcome when it ends or, for a request that
/// is given up, is dropped.
pub(crate) struct Exchange {
    pub(crate) span: Span,
    side: Side,
    start: Instant,
    duration: Histogram<f64>,
    /// Attributes of the metric.
    attributes: Vec<KeyValue>,
    /// The type and the status of the first error.
    error: Option<(Cow<'static, str>, Status)>,
    ended: bool,
}

impl Exchange {
    pub(crate) fn start(
        side: Side,
        span: Span,
        method: &Method,
        duration: Histogram<f64>,
        mut attributes: Vec<KeyValue>,
    ) -> Self {
        let name = method_name(method);
        attributes.push(KeyValue::new(HTTP_REQUEST_METHOD, name));
        span.set_attribute(HTTP_REQUEST_METHOD, name);
        if name != method.as_str() {
            span.set_attribute(HTTP_REQUEST_METHOD_ORIGINAL, method.to_string());
        }
        Self {
            span,
            side,
            start: Instant::now(),
            duration,
            attributes,
            error: None,
            ended: false,
        }
    }

    pub(crate) fn protocol(&mut self, version: Version) {
        if let Some(version) = protocol_version(version) {
            self.set(NETWORK_PROTOCOL_VERSION, version);
        }
    }

    /// Takes the status of the response. A server is at fault only for those from 500 on, for a
    /// client those from 400 on are errors too.
    pub(crate) fn respond(&mut self, status: StatusCode) {
        self.set(HTTP_RESPONSE_STATUS_CODE, i64::from(status.as_u16()));
        let failed = match self.side {
            #[cfg(feature = "axum")]
            Side::Server => status.as_u16() >= 500,
            #[cfg(feature = "reqwest")]
            Side::Client { .. } => status.as_u16() >= 400,
        };
        if failed {
            self.error = Some((status.as_str().to_owned().into(), Status::error("")));
        }
    }

    pub(crate) fn end(mut self) {
        self.finish();
    }

    /// Ends with an error, unless the status of the response was one already.
    pub(crate) fn fail(mut self, error_type: &'static str, description: String) {
        let error = (error_type.into(), Status::error(description));
        self.error.get_or_insert(error);
        self.finish();
    }

    fn set(&mut self, key: &'static str, value: impl Into<Value>) {
        let value = value.into();
        self.span.set_attribute(key, value.clone());
        self.attributes.push(KeyValue::new(key, value));
    }

    fn finish(&mut self) {
        self.ended = true;
        if let Some((error_type, status)) = self.error.take() {
            self.set(ERROR_TYPE, error_type);
            self.span.set_status(status);
        }
        self.duration
            .record(self.start.elapsed().as_secs_f64(), &self.attributes);
        // Not left to the end of the `tracing` span, which spawned work may hold for long.
        self.span.context().span().end();
    }
}

/// A timeout, a caller that lost interest and a panic drop the request instead of ending it.
impl Drop for Exchange {
    fn drop(&mut self) {
        if self.ended {
            return;
        }
        let failed = |error_type| Some((Cow::from(error_type), Status::error(error_type)));
        let error = if std::thread::panicking() {
            failed("panic")
        } else {
            match self.side {
                // A client that hangs up is not a fault of the server.
                #[cfg(feature = "axum")]
                Side::Server => Some(("cancelled".into(), Status::Unset)),
                #[cfg(feature = "reqwest")]
                Side::Client {
                    deadline: Some(deadline),
                } if deadline <= tokio::time::Instant::now() => failed("timeout"),
                #[cfg(feature = "reqwest")]
                Side::Client { .. } => None,
            }
        };
        self.error = self.error.take().or(error);
        self.finish();
    }
}

fn protocol_version(version: Version) -> Option<&'static str> {
    match version {
        Version::HTTP_10 => Some("1.0"),
        Version::HTTP_11 => Some("1.1"),
        Version::HTTP_2 => Some("2"),
        Version::HTTP_3 => Some("3"),
        _ => None,
    }
}
