//! Unofficial Rust analogue of the .NET Aspire `ServiceDefaults` project.
//!
//! - [`discovery`] reads the service URLs and connection strings an Aspire `AppHost` passes in
//!   environment variables and resolves addresses such as `https+http://basket`.
//! - [`health`] holds health checks and, with the feature `axum` (on by default), serves them at
//!   `/health` and `/alive`.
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

pub mod discovery;
pub mod health;
