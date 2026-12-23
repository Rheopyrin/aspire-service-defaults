//! Unofficial Rust analogue of the .NET Aspire `ServiceDefaults` project.
//!
//! One value gives a service what every service of an Aspire application needs: traces, metrics and
//! logs in the dashboard, service discovery, a resilient HTTP client, and health endpoints.
//!
#![cfg_attr(all(feature = "axum", feature = "reqwest"), doc = "```no_run")]
#![cfg_attr(not(all(feature = "axum", feature = "reqwest")), doc = "```ignore")]
//! use aspire_service_defaults::{ServiceDefaults, health::HealthChecks, shutdown_signal};
//! use axum::{Router, routing::get};
//!
//! #[tokio::main]
//! async fn main() -> Result<(), Box<dyn std::error::Error>> {
//!     let defaults = ServiceDefaults::init(env!("CARGO_PKG_NAME"))?;
//!     let client = defaults.http_client()?;
//!     let app = Router::new().route("/", get(async move || {
//!         let items = client.get("https+http://basket/items").send().await;
//!         items.map_or_else(|error| error.to_string(), |items| items.status().to_string())
//!     }));
//!     let listener = tokio::net::TcpListener::bind("127.0.0.1:8080").await?;
//!     axum::serve(listener, defaults.apply(app, HealthChecks::new()))
//!         .with_graceful_shutdown(shutdown_signal())
//!         .await?;
//!     Ok(())
//! }
//! ```
//!
//! Telemetry is sent in the background, and the last of it when `defaults` is dropped at the end of
//! `main`. A process that a signal ends before that, SIGTERM included, loses it; hence
//! [`shutdown_signal`].
//!
//! `127.0.0.1` is right for a service that Aspire starts on the same machine. In a container bind
//! `0.0.0.0`, or `[::]` for IPv6 as well, or nothing outside the container can reach the service.
//!
//! The parts also work on their own:
//!
//! - [`telemetry`] sends the spans and events of `tracing`, and metrics, to the endpoint in
//!   `OTEL_EXPORTER_OTLP_ENDPOINT`.
//! - `axum`, with the feature `axum` (on by default), is a layer with the traces and metrics of the
//!   server.
//! - [`discovery`] reads the service URLs and connection strings an Aspire `AppHost` passes in
//!   environment variables and resolves addresses such as `https+http://basket`.
//! - [`health`] holds health checks and, with the feature `axum`, serves them at `/health` and
//!   `/alive`.
//! - `http_client`, with the feature `reqwest` (on by default), is a [reqwest] client that resolves
//!   such addresses itself, limits the time of a request, retries it, and passes the trace on.
//!
//! # Your own `tracing` setup
//!
//! [`ServiceDefaults::init`] and [`telemetry::init`] install the global `tracing` subscriber, so an
//! application that already has one, or needs more layers, cannot use them. The other parts do without:
//! the layer and the HTTP client record to the global meter provider and to the layer of
//! `tracing-opentelemetry` in the application's subscriber. That must be version 0.34, the one this
//! crate uses. With another one there is no error, but spans have no attributes and traces end at this
//! service. What health checks do stays out of the traces only with a parent-based sampler.
//!
//! # Versions
//!
//! Types of `axum`, `reqwest`, `reqwest-middleware` and `url` are part of this API, so a breaking
//! release of one of them is a breaking release of this crate. With the feature `reqwest` the crate
//! exports the two clients it was built with as `reqwest` and `reqwest_middleware`.
//!
//! [reqwest]: https://docs.rs/reqwest

#[cfg(feature = "axum")]
pub mod axum;
mod defaults;
pub mod discovery;
pub mod health;
#[cfg(feature = "reqwest")]
pub mod http_client;
mod shutdown;
pub mod telemetry;
mod tls;

pub use defaults::ServiceDefaults;
#[cfg(feature = "reqwest")]
pub use reqwest;
#[cfg(feature = "reqwest")]
pub use reqwest_middleware;
pub use shutdown::shutdown_signal;

/// Compiles the code in the README.
#[cfg(all(doctest, feature = "axum", feature = "reqwest"))]
#[doc = include_str!("../README.md")]
struct Readme;
