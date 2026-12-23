use std::sync::{Arc, Mutex};
use std::time::Duration;

use http::HeaderMap;
use opentelemetry::baggage::BaggageExt;
use opentelemetry::trace::{SpanKind, Status};
use reqwest_middleware::ClientBuilder;

use super::*;
use crate::telemetry::test_support::{Recorder, attributes, expected, is_root};

const DURATION: &str = HTTP_CLIENT_REQUEST_DURATION;

/// Answers instead of a server; no status means never. Keeps the headers it gets.
#[derive(Clone, Default)]
struct End {
    status: Option<u16>,
    headers: Arc<Mutex<Vec<HeaderMap>>>,
}

#[async_trait]
impl Middleware for End {
    async fn handle(&self, request: Request, _: &mut Extensions, _: Next<'_>) -> Result<Response> {
        self.headers.lock().unwrap().push(request.headers().clone());
        let Some(status) = self.status else {
            return std::future::pending().await;
        };
        let response = http::Response::builder().status(status).body("");
        Ok(response.unwrap().into())
    }
}

/// Sends every request twice, whatever the answer.
struct Twice;

#[async_trait]
impl Middleware for Twice {
    async fn handle(
        &self,
        request: Request,
        extensions: &mut Extensions,
        next: Next<'_>,
    ) -> Result<Response> {
        let again = request.try_clone().unwrap();
        next.clone().run(request, extensions).await?;
        next.run(again, extensions).await
    }
}

fn client(recorder: &Recorder) -> ClientBuilder {
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    ClientBuilder::new(client).with(Telemetry::new(&recorder.meter()))
}

#[tokio::test]
async fn an_attempt_has_a_span_and_a_duration() {
    let recorder = Recorder::start();
    let end = End {
        status: Some(200),
        ..End::default()
    };
    let client = client(&recorder).with(end).build();
    let url = "https://api.example/items?token=secret";
    client.get(url).send().await.unwrap();

    let spans = recorder.spans();
    assert_eq!(spans[0].name, "GET");
    assert_eq!(spans[0].span_kind, SpanKind::Client);
    assert_eq!(spans[0].status, Status::Unset);
    assert_eq!(
        attributes(&spans[0].attributes),
        expected(&[
            ("http.request.method", "GET"),
            ("http.response.status_code", "200"),
            ("network.protocol.version", "1.1"),
            ("server.address", "api.example"),
            ("server.port", "443"),
            ("target", "aspire_service_defaults::http_client::telemetry"),
            ("url.full", "https://api.example/items?token=REDACTED"),
            ("url.scheme", "https"),
        ])
    );
    assert_eq!(
        recorder.metric(DURATION),
        [(
            expected(&[
                ("http.request.method", "GET"),
                ("http.response.status_code", "200"),
                ("network.protocol.version", "1.1"),
                ("server.address", "api.example"),
                ("server.port", "443"),
                ("url.scheme", "https"),
            ]),
            1
        )]
    );
}

#[test]
fn a_url_is_shown_without_secrets() {
    for (url, expected) in [
        ("http://api.example/a", "http://api.example/a"),
        (
            "https://user:password@api.example/?a=1&b=2=3&key#part",
            "https://REDACTED:REDACTED@api.example/?a=REDACTED&b=REDACTED&REDACTED",
        ),
        (
            "http://token@api.example/",
            "http://REDACTED:REDACTED@api.example/",
        ),
    ] {
        assert_eq!(redact_url(&url.parse().unwrap()).as_str(), expected);
    }
}

#[tokio::test]
async fn each_attempt_passes_its_own_span_and_the_baggage_on() {
    let recorder = Recorder::start();
    let end = End {
        status: Some(404),
        ..End::default()
    };
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let client = ClientBuilder::new(http)
        .with(Twice)
        .with(Telemetry::new(&recorder.meter()))
        .with(end.clone())
        .build();
    let context = opentelemetry::Context::current_with_baggage([KeyValue::new("tenant", "blue")]);
    let parent = {
        let _attached = context.attach();
        tracing::info_span!("parent")
    };
    let request = client.get("http://api.example/").send();
    request.instrument(parent).await.unwrap();

    let spans = recorder.spans();
    let [first, second, parent] = &spans[..] else {
        panic!("{spans:?}")
    };
    let resends = |span: &opentelemetry_sdk::trace::SpanData| {
        let attributes = attributes(&span.attributes);
        attributes.get(HTTP_REQUEST_RESEND_COUNT).cloned()
    };
    assert_eq!(resends(first), None);
    assert_eq!(resends(second), Some("1".into()));
    assert!(is_root(parent));

    let headers = end.headers.lock().unwrap();
    for (span, headers) in [first, second].into_iter().zip(headers.iter()) {
        assert_eq!(span.parent_span_id, parent.span_context.span_id());
        assert_eq!(span.status, Status::error(""));
        assert_eq!(attributes(&span.attributes)["error.type"], "404");
        let context = &span.span_context;
        assert_eq!(
            headers["traceparent"],
            format!("00-{}-{}-01", context.trace_id(), context.span_id())
        );
        assert_eq!(headers["baggage"], "tenant=blue");
    }
}

#[tokio::test]
async fn an_error_shows_no_secrets_of_the_url() {
    let recorder = Recorder::start();
    let client = client(&recorder).build();
    // Port 1 is reserved and nothing listens on it.
    let request = client.get("http://127.0.0.1:1/?token=secret").send();
    let error = request.await.unwrap_err();
    assert!(error.is_connect());
    assert!(!format!("{error:?}").contains("secret"), "{error:?}");
    let url = "http://127.0.0.1:1/?token=REDACTED";
    assert!(error.to_string().contains(url), "{error}");

    let span = &recorder.spans()[0];
    assert_eq!(attributes(&span.attributes)["error.type"], "connect");
    let Status::Error { description } = &span.status else {
        panic!("{:?}", span.status)
    };
    assert!(description.contains("refused"), "{description}");
    assert!(!format!("{span:?}").contains("secret"));
    assert_eq!(recorder.metric(DURATION)[0].0["error.type"], "connect");
}

#[tokio::test]
async fn an_attempt_the_caller_gives_up_is_no_error() {
    let recorder = Recorder::start();
    let client = client(&recorder).with(End::default()).build();
    let request = client.get("http://api.example/").send();
    let limit = Duration::from_millis(20);
    assert!(tokio::time::timeout(limit, request).await.is_err());

    let span = &recorder.spans()[0];
    assert!(!attributes(&span.attributes).contains_key("error.type"));
    assert_eq!(span.status, Status::Unset);
    assert_eq!(recorder.metric(DURATION).len(), 1);
}

/// Through the real builder: the limits are kept outside the telemetry.
#[tokio::test(start_paused = true)]
async fn an_attempt_without_an_answer_in_time_is_a_timeout() {
    use crate::discovery::ServiceDiscovery;
    use crate::http_client::HttpClientBuilder;

    let second = Duration::from_secs(1);
    let builder = || HttpClientBuilder::new(ServiceDiscovery::default()).max_retries(0);
    for builder in [
        builder().attempt_timeout(second),
        builder().total_timeout(second),
    ] {
        let recorder = Recorder::start();
        let client = builder.build(reqwest::Client::new());
        let client = ClientBuilder::from_client(client)
            .with(End::default())
            .build();
        client.get("http://api.example/").send().await.unwrap_err();

        let span = &recorder.spans()[0];
        assert_eq!(attributes(&span.attributes)["error.type"], "timeout");
        assert_eq!(span.status, Status::error("timeout"));
    }
}
