//! Unofficial Rust analogue of the .NET Aspire `ServiceDefaults` project.
//!
//! - [`discovery`] reads the service URLs and connection strings an Aspire `AppHost` passes in
//!   environment variables and resolves addresses such as `https+http://basket`.
//! - [`health`] holds health checks and, with the feature `axum` (on by default), serves them at
//!   `/health` and `/alive`.
//! - [`telemetry`] sends the spans and events of `tracing`, and metrics, over OTLP.
//! - `http_client`, with the feature `reqwest` (on by default), is a [reqwest] client that resolves
//!   such addresses itself, limits the time of a request and retries it.
//!
//! [reqwest]: https://docs.rs/reqwest
//!
//! ```
//! use aspire_service_defaults::discovery::{Environment, ServiceDiscovery};
//!
//! // `Environment::from_env()` in an application.
//! let environment = Environment::from_iter([
//!     ("services__basket__http__0", "http://localhost:5001"),
//!     ("ConnectionStrings__orders-db", "Host=localhost;Database=orders"),
//! ]);
//! let discovery = ServiceDiscovery::new(&environment);
//!
//! let url = discovery.resolve("https+http://basket/items?page=2")?;
//! assert_eq!(url.as_str(), "http://localhost:5001/items?page=2");
//! assert!(discovery.connection_string("orders-db").is_some());
//! # Ok::<(), aspire_service_defaults::discovery::DiscoveryError>(())
//! ```
//!
//! The same address in a request:
//!
#![cfg_attr(feature = "reqwest", doc = "```no_run")]
#![cfg_attr(not(feature = "reqwest"), doc = "```ignore")]
//! use aspire_service_defaults::discovery::{Environment, ServiceDiscovery};
//! use aspire_service_defaults::http_client::HttpClientBuilder;
//!
//! # async fn run() -> Result<(), Box<dyn std::error::Error>> {
//! let discovery = ServiceDiscovery::new(&Environment::from_env());
//! let client = HttpClientBuilder::new(discovery).build(reqwest::Client::new());
//!
//! let items = client.get("https+http://basket/items?page=2").send().await?;
//! println!("{}", items.error_for_status()?.text().await?);
//! # Ok(())
//! # }
//! ```

#[cfg(feature = "axum")]
pub mod axum;
pub mod discovery;
pub mod health;
#[cfg(feature = "reqwest")]
pub mod http_client;
pub mod telemetry;
mod tls;
