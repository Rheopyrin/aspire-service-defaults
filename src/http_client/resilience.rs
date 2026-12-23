use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use http::{Extensions, StatusCode};
use reqwest::{Request, Response};
use reqwest_middleware::{Error, Middleware, Next, Result};
use tokio::time::{Instant, sleep, timeout};

use super::backoff::{Backoff, retry_after};
use super::telemetry::Deadline;
use super::{HttpClientBuilder, HttpClientError};

/// Resolves the address, then sends the request until it succeeds or may not be sent again. What
/// comes after it in the chain runs once per attempt and sees the resolved address.
pub(super) struct Resilience {
    settings: HttpClientBuilder,
}

impl Resilience {
    pub(super) fn new(settings: HttpClientBuilder) -> Self {
        Self { settings }
    }

    async fn send(
        &self,
        mut request: Request,
        extensions: &mut Extensions,
        next: Next<'_>,
        last: Option<Instant>,
    ) -> Result<Response> {
        let settings = &self.settings;
        // Once per request is enough: the configuration does not change.
        let mut endpoints = settings
            .discovery
            .resolve_all(request.url().as_str())
            .map_err(HttpClientError::from)?
            .into_iter()
            .cycle();
        let deadline = request
            .timeout()
            .and_then(|timeout| Instant::now().checked_add(*timeout));
        let repeatable = settings.retry_non_idempotent_methods || request.method().is_idempotent();
        let mut retries = settings.max_retries;
        let mut backoff = Backoff::new(settings.base_delay);

        loop {
            if let Some(url) = endpoints.next() {
                *request.url_mut() = url;
            }
            // reqwest starts this timeout anew with every attempt, the caller meant one for all.
            if let Some(deadline) = deadline {
                *request.timeout_mut() = Some(deadline.saturating_duration_since(Instant::now()));
            }
            let replay = if retries > 0 {
                request.try_clone()
            } else {
                None
            };

            let end = Instant::now().checked_add(settings.attempt_timeout);
            extensions.insert(Deadline([end, last].into_iter().flatten().min()));
            let attempt = next.clone().run(request, extensions);
            let outcome = timeout(settings.attempt_timeout, attempt)
                .await
                .unwrap_or_else(|_| {
                    Err(HttpClientError::AttemptTimeout(settings.attempt_timeout).into())
                });
            let may_retry = if repeatable {
                is_transient(&outcome)
            } else {
                was_not_sent(&outcome)
            };
            let Some(replay) = replay.filter(|_| may_retry) else {
                return outcome;
            };

            let delay = delay(&mut backoff, &outcome);
            // Frees the connection for the time of the wait.
            drop(outcome);
            sleep(delay).await;
            request = replay;
            retries -= 1;
        }
    }
}

#[async_trait]
impl Middleware for Resilience {
    async fn handle(
        &self,
        request: Request,
        extensions: &mut Extensions,
        next: Next<'_>,
    ) -> Result<Response> {
        let total = self.settings.total_timeout;
        let total = request.timeout().map_or(total, |own| total.min(*own));
        // Before the clock of the timeout starts, so that the attempt it drops is past this.
        let last = Instant::now().checked_add(total);
        timeout(total, self.send(request, extensions, next, last))
            .await
            .unwrap_or_else(|_| Err(HttpClientError::TotalTimeout(total).into()))
    }
}

/// The outcomes `HttpClientResiliencePredicates.IsTransient` accepts.
fn is_transient(outcome: &Result<Response>) -> bool {
    match outcome {
        Ok(response) => {
            let status = response.status();
            status.as_u16() >= 500
                || status == StatusCode::REQUEST_TIMEOUT
                || status == StatusCode::TOO_MANY_REQUESTS
        }
        // Leaves out invalid requests and redirect loops, which fail the same way every time.
        Err(Error::Reqwest(error)) => {
            error.is_connect() || error.is_request() || error.is_timeout()
        }
        Err(Error::Middleware(error)) => matches!(
            error.downcast_ref(),
            Some(HttpClientError::AttemptTimeout(_))
        ),
    }
}

/// Without a connection the server cannot have acted on the request. The exception is a failed
/// connection for a redirect: `reqwest` reports it exactly like one for the request itself.
fn was_not_sent(outcome: &Result<Response>) -> bool {
    matches!(outcome, Err(Error::Reqwest(error)) if error.is_connect())
}

/// The backoff advances even when the server's `Retry-After` takes its place, as in Polly.
fn delay(backoff: &mut Backoff, outcome: &Result<Response>) -> Duration {
    let delay = backoff.next_delay(fastrand::f64());
    outcome
        .as_ref()
        .ok()
        .and_then(|response| retry_after(response.headers(), SystemTime::now()))
        .unwrap_or(delay)
}
