use axum::body::{Bytes, HttpBody};
use axum::http::header::CONTENT_LENGTH;
use futures_util::stream::{self, StreamExt};
use http_body::Frame;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use super::*;

/// One chunk, then what the test wants.
fn streaming(rest: impl Future<Output = Option<io::Result<Bytes>>> + Send + 'static) -> Body {
    let first = stream::iter([Ok(Bytes::from("first"))]);
    let rest = stream::once(rest).filter_map(async |item| item);
    Body::from_stream(first.chain(rest))
}

#[tracing::instrument]
async fn load() -> Option<io::Result<Bytes>> {
    Some(Ok(Bytes::from("last")))
}

fn app(recorder: &Recorder) -> Router {
    Router::new()
        .route("/", get(|| async { "whole" }))
        .route("/empty", get(|| async {}))
        .route("/none", get(|| async { (StatusCode::NO_CONTENT, "body") }))
        .route("/streamed", get(|| async { streaming(load()) }))
        .route(
            "/endless",
            get(|| async { streaming(std::future::pending()) }),
        )
        .route(
            "/failing",
            get(|| async { streaming(async { Some(Err(io::Error::other("disk"))) }) }),
        )
        .route(
            "/panicking",
            get(|| async { streaming(async { panic!("body") }) }),
        )
        .route(
            "/measured",
            get(|| async { ([(CONTENT_LENGTH, "5")], streaming(std::future::pending())) }),
        )
        .layer(TelemetryLayer::with_meter(&recorder.meter()))
}

async fn frame(body: &mut Body) -> Option<Result<Frame<Bytes>, axum::Error>> {
    std::future::poll_fn(|context| Pin::new(&mut *body).poll_frame(context)).await
}

fn error_type(span: &opentelemetry_sdk::trace::SpanData) -> Option<String> {
    attributes(&span.attributes).get("error.type").cloned()
}

#[tokio::test]
async fn the_request_lasts_until_the_body_is_sent() {
    let recorder = Recorder::start();
    let mut body = call(&mut app(&recorder), request("/streamed"))
        .await
        .into_body();
    assert!(frame(&mut body).await.unwrap().is_ok());
    assert!(recorder.spans().is_empty());
    assert!(recorder.metric(DURATION).is_empty());
    assert_eq!(active(&recorder), 1);

    while let Some(frame) = frame(&mut body).await {
        frame.unwrap();
    }
    let spans = recorder.spans();
    let [child, server] = &spans[..] else {
        panic!("{spans:?}")
    };
    assert_eq!(child.name, "load");
    assert_eq!(child.parent_span_id, server.span_context.span_id());
    assert_eq!(error_type(server), None);
    assert_eq!(active(&recorder), 0);
    drop(body);
    assert_eq!(recorder.spans().len(), 2);
    assert_eq!(recorder.metric(DURATION)[0].1, 1);
}

#[tokio::test]
async fn a_body_that_is_given_up_ends_the_request_once() {
    let recorder = Recorder::start();
    let mut body = call(&mut app(&recorder), request("/endless"))
        .await
        .into_body();
    assert!(frame(&mut body).await.unwrap().is_ok());
    assert!(frame(&mut body).now_or_never().is_none());
    assert_eq!(active(&recorder), 1);
    drop(body);
    assert_eq!(active(&recorder), 0);

    let spans = recorder.spans();
    assert_eq!(spans.len(), 1);
    assert_eq!(error_type(&spans[0]).as_deref(), Some("cancelled"));
    assert_eq!(spans[0].status, Status::Unset);
    let metric = &recorder.metric(DURATION)[0];
    assert_eq!(metric.0["http.response.status_code"], "200");
    assert_eq!(metric.0["error.type"], "cancelled");
    assert_eq!(metric.1, 1);
}

#[tokio::test]
async fn a_body_that_fails_or_panics_fails_the_request() {
    let recorder = Recorder::start();
    let mut app = app(&recorder);
    let mut body = call(&mut app, request("/failing")).await.into_body();
    frame(&mut body).await.unwrap().unwrap();
    assert!(frame(&mut body).await.unwrap().is_err());
    drop(body);

    let mut body = call(&mut app, request("/panicking")).await.into_body();
    frame(&mut body).await.unwrap().unwrap();
    let panicking = std::panic::AssertUnwindSafe(frame(&mut body)).catch_unwind();
    assert!(panicking.await.is_err());
    drop(body);

    let spans = recorder.spans();
    assert_eq!(spans.len(), 2);
    assert_eq!(error_type(&spans[0]).as_deref(), Some("body"));
    assert_eq!(spans[0].status, Status::error("disk"));
    assert_eq!(error_type(&spans[1]).as_deref(), Some("panic"));
    assert_eq!(active(&recorder), 0);
}

/// Servers do not ask a body for more once they have all of it, or when they need none.
#[tokio::test]
async fn a_complete_body_is_not_a_cancelled_one() {
    for (method, path, frames) in [
        (Method::GET, "/", 1),
        (Method::GET, "/measured", 1),
        (Method::GET, "/empty", 0),
        (Method::GET, "/none", 0),
        (Method::HEAD, "/", 0),
        (Method::HEAD, "/endless", 0),
    ] {
        let recorder = Recorder::start();
        let mut request = request(path);
        *request.method_mut() = method.clone();
        let mut body = call(&mut app(&recorder), request).await.into_body();
        for _ in 0..frames {
            frame(&mut body).await.unwrap().unwrap();
        }
        let spans = recorder.spans();
        assert_eq!(spans.len(), 1, "{method} {path}");
        assert_eq!(error_type(&spans[0]), None, "{method} {path}");
        assert_eq!(active(&recorder), 0, "{method} {path}");
    }
}

#[tokio::test]
async fn the_length_of_a_body_is_still_known() {
    let recorder = Recorder::start();
    let body = call(&mut app(&recorder), request("/")).await.into_body();
    assert_eq!(body.size_hint().exact(), Some(5));
}

/// Over a real connection, on the thread of the recorder.
#[tokio::test]
async fn a_client_that_disconnects_ends_the_request() {
    let recorder = Recorder::start();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = app(&recorder);
    tokio::spawn(async move { axum::serve(listener, app).await });

    let mut client = TcpStream::connect(address).await.unwrap();
    let mut buffer = [0; 1024];
    for path in ["/", "/streamed", "/measured", "/endless"] {
        let request = format!("GET {path} HTTP/1.1\r\nhost: localhost\r\n\r\n");
        client.write_all(request.as_bytes()).await.unwrap();
        let end = match path {
            "/" => "whole",
            "/streamed" => "0\r\n\r\n",
            _ => "first",
        };
        let mut answer = String::new();
        while !answer.contains(end) {
            let count = client.read(&mut buffer).await.unwrap();
            assert_ne!(count, 0, "{answer}");
            answer += std::str::from_utf8(&buffer[..count]).unwrap();
        }
    }
    assert_eq!(active(&recorder), 1);
    drop(client);
    while active(&recorder) != 0 {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    let spans = recorder.spans();
    let errors: Vec<_> = spans.iter().filter_map(error_type).collect();
    assert_eq!(errors, ["cancelled"], "{spans:?}");
    assert_eq!(spans.len(), 5);
}
