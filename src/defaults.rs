use crate::discovery::{Environment, ServiceDiscovery};
use crate::telemetry::{self, Telemetry, TelemetryError};

/// All defaults of a service in one value: telemetry, service discovery, and what builds on them.
///
/// See the [crate documentation](crate) for an example.
#[derive(Debug)]
#[must_use = "telemetry stops when this value is dropped"]
pub struct ServiceDefaults {
    telemetry: Telemetry,
    discovery: ServiceDiscovery,
}

impl ServiceDefaults {
    /// Sets up telemetry and reads the services from the environment; to be called once, at the
    /// start. See [`telemetry::init`].
    ///
    /// # Errors
    ///
    /// The same as [`telemetry::init`].
    pub fn init(service_name: &str) -> Result<Self, TelemetryError> {
        Ok(Self {
            telemetry: telemetry::init(service_name)?,
            discovery: ServiceDiscovery::new(&Environment::from_env()),
        })
    }

    /// The services and connection strings the `AppHost` passed.
    #[must_use]
    pub fn discovery(&self) -> &ServiceDiscovery {
        &self.discovery
    }

    /// An HTTP client with the default settings of [`HttpClientBuilder`], which resolves addresses
    /// such as `https+http://basket`. Create one and clone it.
    ///
    /// # Errors
    ///
    /// The same as [`reqwest_client`].
    ///
    /// [`HttpClientBuilder`]: crate::http_client::HttpClientBuilder
    /// [`reqwest_client`]: crate::http_client::reqwest_client
    #[cfg(feature = "reqwest")]
    pub fn http_client(&self) -> Result<crate::http_client::ClientWithMiddleware, reqwest::Error> {
        let client = crate::http_client::reqwest_client()?;
        Ok(crate::http_client::HttpClientBuilder::new(self.discovery.clone()).build(client))
    }

    /// Adds `/health` and `/alive` to the router, and telemetry to all its routes. Routes added
    /// afterwards have no telemetry. For who can reach the two, see [`health::router`].
    ///
    /// [`health::router`]: crate::health::router
    ///
    /// # Panics
    ///
    /// Panics, as `axum` does, when the router already has one of these routes.
    #[cfg(feature = "axum")]
    pub fn apply<S>(
        &self,
        router: ::axum::Router<S>,
        checks: crate::health::HealthChecks,
    ) -> ::axum::Router<S>
    where
        S: Clone + Send + Sync + 'static,
    {
        router
            .merge(crate::health::router(checks))
            .layer(crate::axum::TelemetryLayer::new())
    }

    /// Sends the last telemetry; see [`Telemetry::shutdown`]. Dropping the value does the same but
    /// only logs an error.
    ///
    /// # Errors
    ///
    /// The same as [`Telemetry::shutdown`].
    pub fn shutdown(self) -> Result<(), TelemetryError> {
        self.telemetry.shutdown()
    }
}
