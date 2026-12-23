use std::sync::Arc;

use axum::Router;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;

use super::{HealthChecks, HealthStatus};

/// Serves the checks: `GET /health` runs all of them, `GET /alive` only the liveness checks.
///
/// Responses are those of ASP.NET Core: the status as plain text, with code 503 when unhealthy
/// and 200 otherwise. Merge the router into the application's, before or after `with_state`:
///
/// ```
/// use aspire_service_defaults::health::{self, HealthChecks};
///
/// let app: axum::Router = axum::Router::new().merge(health::router(HealthChecks::new()));
/// ```
///
/// The endpoints are there in every environment and need no authentication. The .NET template maps
/// them only in development, for security reasons: keep them from the public where that matters.
pub fn router<S>(checks: HealthChecks) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    let all = Arc::new(checks);
    let live = Arc::clone(&all);
    Router::new()
        .route(
            "/health",
            get(move || async move { response(all.run_all().await.status()) }),
        )
        .route(
            "/alive",
            get(move || async move { response(live.run_liveness().await.status()) }),
        )
}

fn response(status: HealthStatus) -> Response {
    let (code, body) = match status {
        HealthStatus::Healthy => (StatusCode::OK, "Healthy"),
        HealthStatus::Degraded => (StatusCode::OK, "Degraded"),
        HealthStatus::Unhealthy => (StatusCode::SERVICE_UNAVAILABLE, "Unhealthy"),
    };
    let headers = [
        (header::CONTENT_TYPE, "text/plain"),
        (header::CACHE_CONTROL, "no-store, no-cache"),
        (header::PRAGMA, "no-cache"),
        (header::EXPIRES, "Thu, 01 Jan 1970 00:00:00 GMT"),
    ];
    (code, headers, body).into_response()
}

#[cfg(test)]
mod tests;
