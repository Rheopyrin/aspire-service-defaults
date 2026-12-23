//! An HTTP client with service discovery, timeouts and retries.
//!
//! The counterpart of `AddServiceDiscovery` with `AddStandardResilienceHandler`, without the rate
//! limiter and the circuit breaker. It is used like a [`reqwest::Client`]:
//!
//! ```no_run
//! # use aspire_service_defaults::discovery::ServiceDiscovery;
//! # use aspire_service_defaults::http_client::{self, HttpClientBuilder};
//! # async fn run(discovery: ServiceDiscovery) -> Result<(), Box<dyn std::error::Error>> {
//! let client = HttpClientBuilder::new(discovery).build(http_client::reqwest_client()?);
//! let response = client.get("https+http://basket/items").send().await?;
//! # Ok(())
//! # }
//! ```
//!
//! # Retries
//!
//! A request is sent again after a transport error, a timed-out attempt, and the statuses 408, 429
//! and 500 or above. The wait grows exponentially with jitter unless the response has a
//! `Retry-After` header. When the retries are used up, the last response or error is returned.
//! Each attempt goes to the next configured endpoint of the service.
//!
//! Only idempotent methods are retried after all of these. Others, such as POST and PATCH, are by
//! default sent again only when no connection could be made, because then the server got nothing;
//! see [`retry_non_idempotent_methods`](HttpClientBuilder::retry_non_idempotent_methods). One case
//! looks the same though the server did get the request: it answered with a redirect to a server
//! that cannot be reached. Where that matters, turn redirects off in the [`reqwest::Client`].
//!
//! A request whose body is a stream cannot be sent twice and is never retried.
//!
//! # Timeouts
//!
//! The timeouts end when the response headers arrive; reading the body is not limited, as in .NET.
//! [`RequestBuilder::timeout`] keeps its meaning from `reqwest`: it limits the whole call, retries
//! and the response body included. It can shorten the configured timeouts but not extend them. A
//! timeout set on the [`reqwest::Client`] itself applies to each attempt.
//!
//! # Errors
//!
//! Errors of `reqwest` arrive as [`Error::Reqwest`], those of this module as
//! [`Error::Middleware`] holding an [`HttpClientError`]. `Error::is_timeout` knows only the
//! former. An error of `reqwest` prints the URL of the request with its query, so mind secrets
//! there before logging it.
//!
//! ```
//! use aspire_service_defaults::http_client::{Error, HttpClientError};
//!
//! fn timed_out(error: &Error) -> bool {
//!     match error {
//!         Error::Reqwest(error) => error.is_timeout(),
//!         Error::Middleware(error) => matches!(
//!             error.downcast_ref(),
//!             Some(HttpClientError::AttemptTimeout(_) | HttpClientError::TotalTimeout(_))
//!         ),
//!     }
//! }
//! ```
//!
//! # Telemetry
//!
//! Each attempt has its own client span and its own value in the metric
//! `http.client.request.duration`, and sends the trace on in `traceparent`, `tracestate` and
//! `baggage`. Credentials and query values of the URL are left out of the span. Create the client
//! after [`telemetry::init`](crate::telemetry::init), which sets the meter provider.
//!
//! # TLS
//!
//! TLS is `rustls` with `aws-lc`. [`reqwest_client`] also trusts the certificates in
//! `SSL_CERT_DIR`, where Aspire puts its development certificate; a client the application builds
//! itself may not.

mod backoff;
mod resilience;
mod telemetry;
#[cfg(test)]
mod tests;

use std::time::Duration;

use opentelemetry::global;
pub use reqwest_middleware::{ClientWithMiddleware, Error, RequestBuilder};

use crate::discovery::{DiscoveryError, Environment, ServiceDiscovery};
use crate::tls;
use resilience::Resilience;
use telemetry::Telemetry;

/// Why a request failed before or besides `reqwest`; found inside [`Error::Middleware`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum HttpClientError {
    /// The address could not be resolved.
    #[error(transparent)]
    Discovery(#[from] DiscoveryError),
    /// The last attempt got no response in time.
    #[error("the attempt got no response within {0:?}")]
    AttemptTimeout(Duration),
    /// The attempts and the waits between them took too long.
    #[error("the request got no response within {0:?}, retries included")]
    TotalTimeout(Duration),
}

impl From<HttpClientError> for Error {
    fn from(error: HttpClientError) -> Self {
        Self::middleware(error)
    }
}

/// A `reqwest` client that trusts the public certificate authorities and the certificates in
/// `SSL_CERT_DIR` and `SSL_CERT_FILE`, so that it can call other Aspire services over HTTPS.
///
/// # Errors
///
/// Fails when TLS cannot be set up, for example because of a malformed certificate.
pub fn reqwest_client() -> Result<reqwest::Client, reqwest::Error> {
    reqwest::Client::builder()
        .tls_certs_merge(tls::extra_roots(&Environment::from_env()))
        .build()
}

/// Settings of the HTTP client; the defaults are those of .NET.
#[derive(Debug, Clone)]
#[must_use]
pub struct HttpClientBuilder {
    discovery: ServiceDiscovery,
    total_timeout: Duration,
    attempt_timeout: Duration,
    max_retries: u32,
    base_delay: Duration,
    retry_non_idempotent_methods: bool,
}

impl HttpClientBuilder {
    /// Starts from the default settings.
    pub fn new(discovery: ServiceDiscovery) -> Self {
        Self {
            discovery,
            total_timeout: Duration::from_secs(30),
            attempt_timeout: Duration::from_secs(10),
            max_retries: 3,
            base_delay: Duration::from_secs(2),
            retry_non_idempotent_methods: false,
        }
    }

    /// Limits a request with all its attempts and the waits between them. 30 seconds by default.
    pub fn total_timeout(mut self, timeout: Duration) -> Self {
        self.total_timeout = timeout;
        self
    }

    /// Limits each attempt. 10 seconds by default.
    pub fn attempt_timeout(mut self, timeout: Duration) -> Self {
        self.attempt_timeout = timeout;
        self
    }

    /// Sets how many times a request is sent again after the first attempt. 3 by default.
    pub fn max_retries(mut self, retries: u32) -> Self {
        self.max_retries = retries;
        self
    }

    /// Sets the median wait before the first retry; it doubles with each further one. 2 seconds by
    /// default.
    pub fn base_delay(mut self, delay: Duration) -> Self {
        self.base_delay = delay;
        self
    }

    /// Retries methods that are not idempotent, such as POST and PATCH, after every failure, as .NET
    /// does. Off by default, which leaves only failed connections: a server that failed late may
    /// have done the work already, and does it again.
    pub fn retry_non_idempotent_methods(mut self, retry: bool) -> Self {
        self.retry_non_idempotent_methods = retry;
        self
    }

    /// Builds the client on top of a `reqwest` client, which keeps its own settings.
    #[must_use]
    pub fn build(self, client: reqwest::Client) -> ClientWithMiddleware {
        reqwest_middleware::ClientBuilder::new(client)
            .with(Resilience::new(self))
            .with(Telemetry::new(&global::meter(env!("CARGO_PKG_NAME"))))
            .build()
    }
}
