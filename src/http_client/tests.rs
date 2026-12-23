//! The retry loop with the real default times, on a paused clock and with a scripted end of the
//! middleware chain instead of a network. `server` holds the tests with real connections.

mod server;

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use async_trait::async_trait;
use http::header::RETRY_AFTER;
use http::{Extensions, Method};
use reqwest_middleware::{ClientBuilder, Middleware, Next, Result};
use tokio::time::Instant;

use super::*;
use crate::discovery::Environment;

#[derive(Clone)]
enum Reply {
    Status(u16),
    RetryAfter(u16, String),
    Hang,
}

/// Plays the replies in order, the last one again and again, and records the attempts.
#[derive(Clone)]
struct Script {
    start: Instant,
    replies: Arc<Mutex<VecDeque<Reply>>>,
    attempts: Arc<Mutex<Vec<(Duration, String)>>>,
}

impl Script {
    fn new(replies: impl IntoIterator<Item = Reply>) -> Self {
        Self {
            start: Instant::now(),
            replies: Arc::new(Mutex::new(replies.into_iter().collect())),
            attempts: Arc::default(),
        }
    }

    fn client(&self, builder: HttpClientBuilder) -> ClientWithMiddleware {
        ClientBuilder::from_client(builder.build(reqwest::Client::new()))
            .with(self.clone())
            .build()
    }

    /// When each attempt started, in seconds.
    fn times(&self) -> Vec<f64> {
        let attempts = self.attempts.lock().unwrap();
        attempts.iter().map(|(at, _)| at.as_secs_f64()).collect()
    }

    fn urls(&self) -> Vec<String> {
        let attempts = self.attempts.lock().unwrap();
        attempts.iter().map(|(_, url)| url.clone()).collect()
    }
}

#[async_trait]
impl Middleware for Script {
    async fn handle(
        &self,
        request: reqwest::Request,
        _: &mut Extensions,
        _: Next<'_>,
    ) -> Result<reqwest::Response> {
        let attempt = (self.start.elapsed(), request.url().to_string());
        self.attempts.lock().unwrap().push(attempt);
        let reply = {
            let mut replies = self.replies.lock().unwrap();
            let reply = replies.pop_front().unwrap();
            if replies.is_empty() {
                replies.push_back(reply.clone());
            }
            reply
        };
        let response = match reply {
            Reply::Status(status) => http::Response::builder().status(status),
            Reply::RetryAfter(status, value) => http::Response::builder()
                .status(status)
                .header(RETRY_AFTER, value),
            Reply::Hang => std::future::pending().await,
        };
        Ok(response.body("").unwrap().into())
    }
}

fn builder() -> HttpClientBuilder {
    HttpClientBuilder::new(ServiceDiscovery::default())
}

fn own_error(error: &Error) -> &HttpClientError {
    match error {
        Error::Middleware(error) => error.downcast_ref().unwrap(),
        Error::Reqwest(error) => panic!("{error}"),
    }
}

fn assert_seconds(actual: f64, expected: f64) {
    assert!((actual - expected).abs() < 0.01, "{actual} != {expected}");
}

#[tokio::test(start_paused = true)]
async fn returns_the_last_response_after_three_retries() {
    let script = Script::new([Reply::Status(503)]);
    let client = script.client(builder());
    let response = client.get("http://basket/").send().await.unwrap();
    assert_eq!(response.status(), 503);

    let times = script.times();
    assert_eq!(times.len(), 4);
    // The waits add up to a value the random number of the last one alone decides.
    assert!((5.67..11.44).contains(&times[3]), "{times:?}");
    // The bounds of the formula for a random number of 0 and of 1.
    for (wait, bounds) in
        times
            .windows(2)
            .map(|pair| pair[1] - pair[0])
            .zip([(0.0, 2.8), (0.0, 5.8), (0.0, 11.5)])
    {
        assert!((bounds.0..bounds.1).contains(&wait), "{wait}");
    }
}

#[tokio::test(start_paused = true)]
async fn retries_the_statuses_net_calls_transient() {
    for (status, attempts) in [
        (200, 1),
        (304, 1),
        (400, 1),
        (404, 1),
        (408, 2),
        (429, 2),
        (500, 2),
        (501, 2),
        (599, 2),
    ] {
        let script = Script::new([Reply::Status(status), Reply::Status(200)]);
        let client = script.client(builder());
        client.get("http://basket/").send().await.unwrap();
        assert_eq!(script.times().len(), attempts, "{status}");
    }
}

#[tokio::test(start_paused = true)]
async fn retries_only_idempotent_methods_unless_told_otherwise() {
    for (method, idempotent) in [
        (Method::GET, true),
        (Method::HEAD, true),
        (Method::OPTIONS, true),
        (Method::TRACE, true),
        (Method::PUT, true),
        (Method::DELETE, true),
        (Method::POST, false),
        (Method::PATCH, false),
    ] {
        for all in [false, true] {
            let script = Script::new([Reply::Status(503), Reply::Status(200)]);
            let client = script.client(builder().retry_non_idempotent_methods(all));
            let request = client.request(method.clone(), "http://basket/");
            request.send().await.unwrap();
            let expected = if idempotent || all { 2 } else { 1 };
            assert_eq!(script.times().len(), expected, "{method} {all}");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn no_retries_when_set_to_zero() {
    let script = Script::new([Reply::Status(503)]);
    let client = script.client(builder().max_retries(0));
    client.get("http://basket/").send().await.unwrap();
    assert_eq!(script.times().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn the_largest_settings_do_not_overflow() {
    let mut replies = vec![Reply::Status(503); 20];
    replies.push(Reply::Status(200));
    let script = Script::new(replies);
    let unlimited = builder()
        .total_timeout(Duration::MAX)
        .attempt_timeout(Duration::MAX)
        .max_retries(u32::MAX);
    let client = script.client(unlimited.clone().base_delay(Duration::ZERO));
    let request = client.get("http://basket/").timeout(Duration::MAX);
    assert_eq!(request.send().await.unwrap().status(), 200);
    assert_eq!(script.times().len(), 21);

    let script = Script::new([Reply::Status(503)]);
    let limited = unlimited.total_timeout(Duration::from_secs(30));
    let client = script.client(limited.base_delay(Duration::MAX));
    let error = client.get("http://basket/").send().await.unwrap_err();
    let expected = HttpClientError::TotalTimeout(Duration::from_secs(30));
    assert_eq!(own_error(&error), &expected);
}

#[tokio::test(start_paused = true)]
async fn waits_as_long_as_retry_after_says() {
    let script = Script::new([
        Reply::RetryAfter(429, "7".into()),
        Reply::RetryAfter(503, "0".into()),
        Reply::Status(200),
    ]);
    let client = script.client(builder());
    client.get("http://basket/").send().await.unwrap();
    let times = script.times();
    assert_eq!(times.len(), 3);
    assert_seconds(times[1], 7.0);
    assert_seconds(times[2], 7.0);
}

#[tokio::test(start_paused = true)]
async fn waits_until_the_date_in_retry_after() {
    let date = httpdate::fmt_http_date(SystemTime::now() + Duration::from_secs(20));
    let script = Script::new([Reply::RetryAfter(503, date), Reply::Status(200)]);
    let client = script.client(builder());
    client.get("http://basket/").send().await.unwrap();
    // The date has whole seconds and is compared to the real clock.
    let wait = script.times()[1];
    assert!((15.0..=20.0).contains(&wait), "{wait}");
}

#[tokio::test(start_paused = true)]
async fn gives_up_on_each_attempt_after_ten_seconds() {
    let script = Script::new([Reply::Hang]);
    let client = script.client(
        builder()
            .total_timeout(Duration::from_secs(3600))
            .base_delay(Duration::ZERO),
    );
    let error = client.get("http://basket/").send().await.unwrap_err();
    assert_eq!(
        own_error(&error),
        &HttpClientError::AttemptTimeout(Duration::from_secs(10))
    );
    let times = script.times();
    assert_eq!(times.len(), 4);
    for (time, expected) in times.into_iter().zip([0.0, 10.0, 20.0, 30.0]) {
        assert_seconds(time, expected);
    }
}

#[tokio::test(start_paused = true)]
async fn the_total_timeout_ends_a_hanging_attempt_and_a_wait() {
    for reply in [Reply::Hang, Reply::RetryAfter(503, "3600".into())] {
        let script = Script::new([reply]);
        let client = script.client(builder().attempt_timeout(Duration::from_secs(3600)));
        let error = client.get("http://basket/").send().await.unwrap_err();
        assert_eq!(
            own_error(&error),
            &HttpClientError::TotalTimeout(Duration::from_secs(30))
        );
        assert_seconds(script.start.elapsed().as_secs_f64(), 30.0);
        assert_eq!(script.times().len(), 1);
    }
}

#[tokio::test(start_paused = true)]
async fn the_timeout_of_a_request_shortens_the_total_but_does_not_extend_it() {
    for (own, expected) in [(5, 5), (60, 30)] {
        let script = Script::new([Reply::RetryAfter(503, "3600".into())]);
        let client = script.client(builder());
        let request = client.get("http://basket/");
        let request = request.timeout(Duration::from_secs(own));
        let error = request.send().await.unwrap_err();
        let expected = Duration::from_secs(expected);
        assert_eq!(own_error(&error), &HttpClientError::TotalTimeout(expected));
        assert_seconds(script.start.elapsed().as_secs_f64(), expected.as_secs_f64());
    }
}

#[tokio::test(start_paused = true)]
async fn each_attempt_goes_to_the_next_endpoint() {
    let discovery = ServiceDiscovery::new(&Environment::from_iter([
        ("services__basket__http__0", "http://first:5000"),
        ("services__basket__http__1", "http://second:5000/base"),
    ]));
    let script = Script::new([Reply::Status(503)]);
    let client = script.client(HttpClientBuilder::new(discovery));
    let request = client.get("https+http://basket/items?x=1");
    request.send().await.unwrap();
    assert_eq!(
        script.urls(),
        [
            "http://first:5000/items?x=1",
            "http://second:5000/base/items?x=1",
            "http://first:5000/items?x=1",
            "http://second:5000/base/items?x=1",
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn an_unknown_service_is_sent_as_it_is() {
    for (address, expected) in [
        (
            "https+http://api.example/a?b=c",
            "https://api.example/a?b=c",
        ),
        ("http://api.example:8080", "http://api.example:8080/"),
    ] {
        let script = Script::new([Reply::Status(200)]);
        script.client(builder()).get(address).send().await.unwrap();
        assert_eq!(script.urls(), [expected]);
    }
}

#[tokio::test(start_paused = true)]
async fn a_broken_endpoint_fails_without_an_attempt() {
    let discovery = ServiceDiscovery::new(&Environment::from_iter([(
        "services__basket__http__0",
        "nonsense",
    )]));
    let script = Script::new([Reply::Status(200)]);
    let client = script.client(HttpClientBuilder::new(discovery));
    let error = client.get("http://basket/").send().await.unwrap_err();
    assert!(matches!(
        own_error(&error),
        HttpClientError::Discovery(DiscoveryError::InvalidEndpoint { .. })
    ));
    assert!(script.times().is_empty());
}
