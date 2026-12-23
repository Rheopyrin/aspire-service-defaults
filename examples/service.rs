//! A service with all defaults. Under Aspire, `PORT` and the address of `catalog` come from the
//! `AppHost`:
//!
//! ```sh
//! PORT=5001 cargo run --example service
//! PORT=5002 services__catalog__http__0=http://localhost:5001 cargo run --example service
//! curl http://localhost:5002/orders/7
//! ```

use aspire_service_defaults::health::{CheckKind, CheckResult, HealthChecks};
use aspire_service_defaults::http_client::ClientWithMiddleware;
use aspire_service_defaults::{ServiceDefaults, shutdown_signal};
use axum::Router;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::get;
use tokio::net::TcpListener;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let defaults = ServiceDefaults::init(env!("CARGO_PKG_NAME"))?;
    let app = Router::new()
        .route("/items/{id}", get(item))
        .route("/orders/{id}", get(order));
    let checks = HealthChecks::new().with_check("stock", CheckKind::Readiness, || async {
        CheckResult::degraded().with_description("stock is low")
    });
    let app = defaults
        .apply(app, checks)
        .with_state(defaults.http_client()?);

    let port = std::env::var("PORT")?.parse()?;
    // In a container this has to be `0.0.0.0`.
    let listener = TcpListener::bind(("127.0.0.1", port)).await?;
    tracing::info!("listening on {}", listener.local_addr()?);
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;

    tracing::info!("stopped");
    if let Err(error) = defaults.shutdown() {
        eprintln!("{error}");
    }
    Ok(())
}

async fn item(Path(id): Path<u32>) -> String {
    tracing::info!(id, "looking up an item");
    price(id).await
}

#[tracing::instrument]
async fn price(id: u32) -> String {
    format!("item {id} costs {} EUR", id * 10)
}

async fn order(
    State(client): State<ClientWithMiddleware>,
    Path(id): Path<u32>,
) -> Result<String, StatusCode> {
    tracing::info!(id, "asking the catalog");
    let url = format!("https+http://catalog/items/{id}");
    let response = client.get(url).send().await.map_err(|error| {
        tracing::error!(%error, "the catalog did not answer");
        StatusCode::BAD_GATEWAY
    })?;
    let status = response.status();
    let item = response.text().await.map_err(|_| StatusCode::BAD_GATEWAY)?;
    Ok(format!("order {id}: {status}, {item}"))
}
