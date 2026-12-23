use std::convert::Infallible;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::header::LOCATION;
use axum::http::{Request, StatusCode};
use axum::response::{IntoResponse, Response};
use futures_util::stream::{self, StreamExt};
use tokio::net::TcpListener;
use tokio::time::sleep;

use super::*;

const SHORT: Duration = Duration::from_millis(300);
/// Longer than any timeout under test; no test waits for it to pass.
const LONG: Duration = Duration::from_secs(60);

#[derive(Clone, Copy)]
enum Answer {
    Status(StatusCode),
    RetryAfter(&'static str),
    Redirect(&'static str),
    Hang,
    /// Sends the headers at once and the body after the given time.
    SlowBody(Duration),
}

/// A server that gives the answers in order and records the requests.
#[derive(Clone)]
struct Server {
    address: String,
    answers: Arc<Mutex<VecDeque<Answer>>>,
    /// Method, path with query, value of `x-test`, and body.
    requests: Arc<Mutex<Vec<String>>>,
}

impl Server {
    async fn start(answers: impl IntoIterator<Item = Answer>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server = Self {
            address: format!("http://{}", listener.local_addr().unwrap()),
            answers: Arc::new(Mutex::new(answers.into_iter().collect())),
            requests: Arc::default(),
        };
        let app = Router::new().fallback(answer).with_state(server.clone());
        tokio::spawn(async move { axum::serve(listener, app).await });
        server
    }

    fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }
}

async fn answer(State(server): State<Server>, request: Request<Body>) -> Response {
    let (parts, body) = request.into_parts();
    let header = parts
        .headers
        .get("x-test")
        .map_or("", |value| value.to_str().unwrap());
    let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
    let body = String::from_utf8_lossy(&body);
    let record = format!("{} {} {header} {body}", parts.method, parts.uri);
    server.requests.lock().unwrap().push(record.trim().into());

    let answer = server.answers.lock().unwrap().pop_front().unwrap();
    match answer {
        Answer::Status(status) => status.into_response(),
        Answer::RetryAfter(value) => {
            (StatusCode::TOO_MANY_REQUESTS, [(RETRY_AFTER, value)]).into_response()
        }
        Answer::Redirect(to) => (StatusCode::SEE_OTHER, [(LOCATION, to)]).into_response(),
        Answer::Hang => {
            sleep(LONG).await;
            StatusCode::OK.into_response()
        }
        Answer::SlowBody(delay) => {
            let body = stream::once(async move {
                sleep(delay).await;
                Ok::<_, Infallible>(Bytes::from("done"))
            });
            Body::from_stream(body).into_response()
        }
    }
}

const OK: Answer = Answer::Status(StatusCode::OK);
const UNAVAILABLE: Answer = Answer::Status(StatusCode::SERVICE_UNAVAILABLE);

/// A client that hardly waits between attempts and does not use a proxy set on the machine.
fn build(builder: HttpClientBuilder) -> ClientWithMiddleware {
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    builder.base_delay(Duration::from_millis(1)).build(client)
}

/// Knows the addresses as the endpoints of the service `basket`.
fn discovery(addresses: &[&str]) -> ServiceDiscovery {
    let variables = addresses.iter().enumerate();
    let variables = variables.map(|(i, url)| (format!("services__basket__http__{i}"), *url));
    ServiceDiscovery::new(&variables.collect())
}

/// Port 1 is reserved and nothing listens on it. A port that was free a moment ago may be taken by
/// another test, and on macOS a port only bound does not refuse connections but ignores them.
const REFUSING: &str = "http://127.0.0.1:1";

#[tokio::test]
async fn sends_the_same_request_to_a_resolved_service_again() {
    let server = Server::start([UNAVAILABLE, OK]).await;
    let client = build(HttpClientBuilder::new(discovery(&[&server.address])));
    let request = client.put("https+http://basket/items?x=1");
    let request = request.header("x-test", "kept").body("payload");
    let response = request.send().await.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(server.requests(), ["PUT /items?x=1 kept payload"; 2]);
}

#[tokio::test]
async fn resolves_a_named_endpoint() {
    let server = Server::start([OK]).await;
    let discovery = ServiceDiscovery::new(&Environment::from_iter([(
        "services__basket__admin__0",
        server.address.as_str(),
    )]));
    let client = build(HttpClientBuilder::new(discovery));
    let request = client.get("http://_admin.basket/");
    assert_eq!(request.send().await.unwrap().status(), 200);
}

#[tokio::test]
async fn retry_after_replaces_the_backoff() {
    let server = Server::start([Answer::RetryAfter("1"), OK]).await;
    let client = build(builder());
    let start = Instant::now();
    let response = client.get(&server.address).send().await.unwrap();
    assert_eq!(response.status(), 200);
    assert!(start.elapsed() >= Duration::from_secs(1));
}

#[tokio::test]
async fn a_hanging_attempt_is_retried() {
    let server = Server::start([Answer::Hang, OK]).await;
    let client = build(builder().attempt_timeout(SHORT));
    let response = client.get(&server.address).send().await.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(server.requests().len(), 2);
}

#[tokio::test]
async fn the_total_timeout_ends_a_hanging_attempt() {
    let server = Server::start([Answer::Hang]).await;
    let client = build(builder().total_timeout(SHORT));
    let error = client.get(&server.address).send().await.unwrap_err();
    assert_eq!(own_error(&error), &HttpClientError::TotalTimeout(SHORT));
}

#[tokio::test]
async fn a_refused_connection_falls_back_to_the_next_endpoint() {
    let server = Server::start([OK]).await;
    let discovery = discovery(&[REFUSING, &server.address]);
    let client = build(HttpClientBuilder::new(discovery));
    let response = client.get("http://basket/").send().await.unwrap();
    assert_eq!(response.status(), 200);
}

/// Whatever the method: nothing was sent, so nothing can happen twice. An answer ends that.
#[tokio::test]
async fn a_request_that_was_never_sent_goes_to_the_next_endpoint() {
    let server = Server::start([UNAVAILABLE]).await;
    let client = build(HttpClientBuilder::new(discovery(&[
        REFUSING,
        &server.address,
    ])));
    let request = client.post("http://basket/").body("order");
    assert_eq!(request.send().await.unwrap().status(), 503);
    assert_eq!(server.requests(), ["POST /  order"]);
}

/// Not wanted, but documented. If this fails, `reqwest` may tell the two connections apart now.
#[tokio::test]
async fn a_post_redirected_to_a_dead_address_is_sent_again() {
    let server = Server::start([Answer::Redirect(REFUSING), OK]).await;
    let request = build(builder()).post(&server.address).body("order");
    assert_eq!(request.send().await.unwrap().status(), 200);
    assert_eq!(server.requests(), ["POST /  order"; 2]);

    let server = Server::start([Answer::Redirect(REFUSING)]).await;
    let client = reqwest::Client::builder().no_proxy();
    let client = client.redirect(reqwest::redirect::Policy::none());
    let client = builder().build(client.build().unwrap());
    let request = client.post(&server.address).body("order");
    assert_eq!(request.send().await.unwrap().status(), 303);
    assert_eq!(server.requests(), ["POST /  order"]);
}

#[tokio::test]
async fn a_refused_connection_is_an_error_of_reqwest_in_the_end() {
    let client = build(builder());
    let request = client.get(REFUSING);
    assert!(request.send().await.unwrap_err().is_connect());
}

#[tokio::test]
async fn a_dropped_connection_is_retried() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let accepted = tokio::spawn(async move {
        for _ in 0..4 {
            drop(listener.accept().await.unwrap());
        }
    });
    let error = build(builder()).get(url).send().await.unwrap_err();
    assert!(error.is_request(), "{error:?}");
    // Ends only when all four attempts have connected.
    accepted.await.unwrap();
}

#[tokio::test]
async fn post_is_sent_again_only_with_the_option() {
    let server = Server::start([UNAVAILABLE]).await;
    let request = build(builder()).post(&server.address).body("order");
    assert_eq!(request.send().await.unwrap().status(), 503);
    assert_eq!(server.requests(), ["POST /  order"]);

    let server = Server::start([UNAVAILABLE, OK]).await;
    let client = build(builder().retry_non_idempotent_methods(true));
    let request = client.post(&server.address).body("order");
    assert_eq!(request.send().await.unwrap().status(), 200);
    assert_eq!(server.requests(), ["POST /  order"; 2]);
}

#[tokio::test]
async fn a_streamed_body_is_sent_once() {
    let server = Server::start([UNAVAILABLE]).await;
    let client = build(builder().retry_non_idempotent_methods(true));
    let chunks = stream::iter(["a", "b"]).map(Ok::<_, Infallible>);
    let request = client.put(&server.address);
    let request = request.body(reqwest::Body::wrap_stream(chunks));
    assert_eq!(request.send().await.unwrap().status(), 503);
    assert_eq!(server.requests(), ["PUT /  ab"]);
}

#[tokio::test]
async fn the_timeouts_of_the_client_leave_the_body_alone() {
    let server = Server::start([Answer::SlowBody(SHORT * 2)]).await;
    let client = build(builder().attempt_timeout(SHORT).total_timeout(SHORT));
    let response = client.get(&server.address).send().await.unwrap();
    assert_eq!(response.text().await.unwrap(), "done");
}

#[tokio::test]
async fn the_timeout_of_a_request_covers_all_attempts_and_the_body() {
    let server = Server::start([UNAVAILABLE, Answer::SlowBody(LONG)]).await;
    let start = Instant::now();
    let request = build(builder()).get(&server.address).timeout(SHORT);
    let response = request.send().await.unwrap();
    assert!(response.text().await.unwrap_err().is_timeout());
    assert!(start.elapsed() >= SHORT);
}

#[tokio::test]
async fn a_timeout_of_the_reqwest_client_applies_to_each_attempt() {
    let server = Server::start([Answer::Hang, OK]).await;
    let client = reqwest::Client::builder().no_proxy().timeout(SHORT);
    let builder = builder().base_delay(Duration::from_millis(1));
    let client = builder.build(client.build().unwrap());
    let response = client.get(&server.address).send().await.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(server.requests().len(), 2);
}
