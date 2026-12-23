//! `body` holds the tests of what happens after the response headers.

mod body;

use std::convert::Infallible;
use std::io;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, StatusCode, Version};
use axum::routing::get;
use futures_util::FutureExt;
use opentelemetry::baggage::BaggageExt;
use opentelemetry::trace::{SpanKind, Status, TraceContextExt};
use opentelemetry_http::HeaderInjector;
use opentelemetry_sdk::trace::Sampler;

use super::*;
use crate::telemetry::test_support::{Recorder, attributes, expected, is_root};

const DURATION: &str = HTTP_SERVER_REQUEST_DURATION;
const TRACE: &str = "0af7651916cd43dd8448eb211c80319c";

fn app(recorder: &Recorder) -> Router {
    #[tracing::instrument]
    async fn load() {}

    let nested = Router::new().route("/{id}", get(|| async { "order" }));
    Router::new()
        .route(
            "/items/{id}",
            get(|| async {
                load().await;
                let context = opentelemetry::Context::current();
                let tenant = context.baggage().get("tenant");
                tenant.map(ToString::to_string).unwrap_or_default()
            }),
        )
        .route("/broken", get(|| async { StatusCode::BAD_GATEWAY }))
        .route("/panic", get(|| async { panic!("handler") }))
        .route("/hang", get(std::future::pending::<()>))
        .route("/health", get(|| async { "Healthy" }))
        .nest("/orders", nested)
        .layer(TelemetryLayer::with_meter(&recorder.meter()))
}

fn request(uri: &str) -> Request<Body> {
    let request = Request::get(uri).header(HOST, "shop.example:8080");
    request.body(Body::empty()).unwrap()
}

async fn call(app: &mut Router, request: Request<Body>) -> Response<Body> {
    let response: Result<_, Infallible> = app.call(request).await;
    response.unwrap()
}

/// Reads the whole response, as a client does.
async fn send(app: &mut Router, request: Request<Body>) -> Response<String> {
    let (parts, body) = call(app, request).await.into_parts();
    let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
    Response::from_parts(parts, String::from_utf8(body.to_vec()).unwrap())
}

fn active(recorder: &Recorder) -> i64 {
    let points = recorder.metric(HTTP_SERVER_ACTIVE_REQUESTS);
    points.iter().map(|(_, value)| value).sum()
}

#[tokio::test]
async fn a_request_has_a_span_and_metrics() {
    let recorder = Recorder::start();
    let mut app = app(&recorder);
    let mut request = request("/items/7?token=secret&flag");
    let agent = "browser".parse().unwrap();
    request.headers_mut().insert(USER_AGENT, agent);
    assert_eq!(send(&mut app, request).await.status(), 200);

    let spans = recorder.spans();
    let [child, server] = &spans[..] else {
        panic!("{spans:?}")
    };
    assert_eq!(child.name, "load");
    assert_eq!(child.parent_span_id, server.span_context.span_id());
    assert_eq!(server.name, "GET /items/{id}");
    assert_eq!(server.span_kind, SpanKind::Server);
    assert_eq!(server.status, Status::Unset);
    assert!(is_root(server));
    assert_eq!(
        attributes(&server.attributes),
        expected(&[
            ("http.request.method", "GET"),
            ("http.response.status_code", "200"),
            ("http.route", "/items/{id}"),
            ("network.protocol.version", "1.1"),
            ("server.address", "shop.example"),
            ("server.port", "8080"),
            ("target", "aspire_service_defaults::axum"),
            ("url.path", "/items/7"),
            ("url.query", "token=REDACTED&REDACTED"),
            ("url.scheme", "http"),
            ("user_agent.original", "browser"),
        ])
    );
    assert_eq!(
        recorder.metric(DURATION),
        [(
            expected(&[
                ("http.request.method", "GET"),
                ("http.response.status_code", "200"),
                ("http.route", "/items/{id}"),
                ("network.protocol.version", "1.1"),
                ("url.scheme", "http"),
            ]),
            1
        )]
    );
}

#[tokio::test]
async fn the_trace_and_baggage_of_the_caller_go_on() {
    let recorder = Recorder::start();
    let mut request = request("/items/7");
    for (name, value) in [
        ("traceparent", format!("00-{TRACE}-b7ad6b7169203331-01")),
        ("baggage", "tenant=blue".to_owned()),
    ] {
        request.headers_mut().insert(name, value.parse().unwrap());
    }
    let response = send(&mut app(&recorder), request).await;
    assert_eq!(response.body(), "blue");

    for span in recorder.spans() {
        assert_eq!(span.span_context.trace_id().to_string(), TRACE);
        assert!(!is_root(&span));
    }
}

#[tokio::test]
async fn health_checks_have_metrics_but_no_span() {
    let recorder = Recorder::start();
    send(&mut app(&recorder), request("/health")).await;
    assert!(recorder.spans().is_empty());
    assert_eq!(recorder.metric(DURATION).len(), 1);

    for (path, expected) in [
        ("/health", true),
        ("/alive/", true),
        ("/health/ready", true),
        ("/healthy", false),
        ("/api/health", false),
    ] {
        assert_eq!(is_health_check(path), expected, "{path}");
    }
}

/// A check that calls another service must not fill the traces of the two with each probe.
#[tokio::test]
async fn a_health_check_starts_no_trace() {
    #[tracing::instrument]
    async fn check() -> String {
        let mut headers = HeaderMap::new();
        let context = Span::current().context();
        global::get_text_map_propagator(|propagator| {
            propagator.inject_context(&context, &mut HeaderInjector(&mut headers));
        });
        headers["traceparent"].to_str().unwrap().to_owned()
    }

    for sampler in [
        Sampler::ParentBased(Box::new(Sampler::AlwaysOn)),
        Sampler::AlwaysOn,
    ] {
        let recorder = Recorder::with_sampler(sampler);
        let layer = TelemetryLayer::with_meter(&recorder.meter());
        let mut app = Router::new().route("/health", get(check)).layer(layer);
        let response = send(&mut app, request("/health")).await;
        assert!(response.body().ends_with("-00"), "{}", response.body());
        assert!(recorder.spans().is_empty());
    }
}

#[tokio::test]
async fn an_unsampled_request_passes_that_on() {
    let recorder = Recorder::with_sampler(Sampler::AlwaysOff);
    let mut app = Router::new()
        .route(
            "/",
            get(async || {
                Span::current()
                    .context()
                    .span()
                    .span_context()
                    .is_sampled()
                    .to_string()
            }),
        )
        .layer(TelemetryLayer::with_meter(&recorder.meter()));
    assert_eq!(send(&mut app, request("/")).await.body(), "false");
    assert!(recorder.spans().is_empty());
    assert_eq!(recorder.metric(DURATION).len(), 1);
}

#[tokio::test]
async fn the_protocol_version_is_that_of_the_request() {
    for (version, expected) in [(Version::HTTP_10, "1.0"), (Version::HTTP_2, "2")] {
        let recorder = Recorder::start();
        let mut request = request("/items/7");
        *request.version_mut() = version;
        send(&mut app(&recorder), request).await;
        let spans = recorder.spans();
        let server = attributes(&spans.last().unwrap().attributes);
        assert_eq!(server["network.protocol.version"], expected);
        let metric = &recorder.metric(DURATION)[0].0;
        assert_eq!(metric["network.protocol.version"], expected);
    }
}

#[tokio::test]
async fn work_left_behind_does_not_hold_up_the_span() {
    let recorder = Recorder::start();
    let mut app = Router::new()
        .route(
            "/",
            get(|| async {
                tokio::spawn(std::future::pending::<()>().in_current_span());
            }),
        )
        .layer(TelemetryLayer::with_meter(&recorder.meter()));
    send(&mut app, request("/")).await;
    assert_eq!(recorder.spans().len(), 1);
}

/// Routes of axum cannot fail, other services can.
#[tokio::test]
async fn an_error_of_the_service_is_recorded() {
    struct Failing;

    impl Service<Request<Body>> for Failing {
        type Response = Response<Body>;
        type Error = io::Error;
        type Future = std::future::Ready<io::Result<Response<Body>>>;

        fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, _: Request<Body>) -> Self::Future {
            std::future::ready(Err(io::Error::other("broken")))
        }
    }

    let recorder = Recorder::start();
    let mut service = TelemetryLayer::with_meter(&recorder.meter()).layer(Failing);
    assert!(service.call(request("/")).await.is_err());
    let span = &recorder.spans()[0];
    let error_type = &attributes(&span.attributes)["error.type"];
    assert_eq!(error_type, type_name::<io::Error>());
    assert_eq!(span.status, Status::error(""));
    assert_eq!(active(&recorder), 0);
}

#[tokio::test]
async fn only_server_errors_fail_the_span() {
    let recorder = Recorder::start();
    let mut app = app(&recorder);
    send(&mut app, request("/unknown")).await;
    send(&mut app, request("/broken")).await;

    let spans = recorder.spans();
    assert_eq!(spans[0].name, "GET");
    assert_eq!(spans[0].status, Status::Unset);
    assert!(!attributes(&spans[0].attributes).contains_key("error.type"));
    assert_eq!(spans[1].status, Status::error(""));
    assert_eq!(attributes(&spans[1].attributes)["error.type"], "502");
}

#[tokio::test]
async fn nested_routes_have_their_full_path_and_unknown_methods_a_fixed_name() {
    let recorder = Recorder::start();
    let mut app = app(&recorder);
    send(&mut app, request("/orders/1")).await;
    let mut unknown = request("/orders/1");
    *unknown.method_mut() = "BREW".parse().unwrap();
    send(&mut app, unknown).await;
    let mut query = request("/orders/1");
    *query.method_mut() = Method::QUERY;
    send(&mut app, query).await;

    let spans = recorder.spans();
    assert_eq!(spans[2].name, "QUERY /orders/{id}");
    assert_eq!(spans[0].name, "GET /orders/{id}");
    assert_eq!(spans[1].name, "HTTP /orders/{id}");
    let attributes = attributes(&spans[1].attributes);
    assert_eq!(attributes["http.request.method"], "_OTHER");
    assert_eq!(attributes["http.request.method_original"], "BREW");
}

#[tokio::test]
async fn a_dropped_request_and_a_panic_are_recorded() {
    let recorder = Recorder::start();
    let mut app = app(&recorder);
    let mut hanging = Box::pin(send(&mut app, request("/hang")));
    assert!((&mut hanging).now_or_never().is_none());
    assert_eq!(active(&recorder), 1);
    drop(hanging);
    assert_eq!(active(&recorder), 0);

    let panicking = send(&mut app, request("/panic"));
    let caught = std::panic::AssertUnwindSafe(panicking).catch_unwind();
    assert!(caught.await.is_err());
    assert_eq!(active(&recorder), 0);

    let spans = recorder.spans();
    assert_eq!(attributes(&spans[0].attributes)["error.type"], "cancelled");
    assert_eq!(spans[0].status, Status::Unset);
    assert_eq!(attributes(&spans[1].attributes)["error.type"], "panic");
    assert_eq!(spans[1].status, Status::error("panic"));
    assert_eq!(recorder.metric(DURATION).len(), 2);
}
