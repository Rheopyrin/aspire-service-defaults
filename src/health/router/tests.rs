use std::time::Duration;

use axum::extract::State;
use tokio::net::TcpListener;
use tokio::sync::Barrier;

use super::*;
use crate::health::{CheckKind, CheckResult};

/// Serves the checks on a free local port and returns the base URL.
async fn serve(checks: HealthChecks) -> String {
    serve_app(router(checks)).await
}

async fn serve_app(app: Router) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await });
    format!("http://{address}")
}

async fn get(url: String) -> reqwest::Response {
    // A proxy configured on the machine must not see requests to the local server.
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    client.get(url).send().await.unwrap()
}

async fn assert_response(url: String, code: u16, body: &str) {
    let response = get(url).await;
    assert_eq!(response.status().as_u16(), code);
    assert_eq!(response.text().await.unwrap(), body);
}

#[tokio::test]
async fn no_checks_are_healthy() {
    let base = serve(HealthChecks::new()).await;
    assert_response(format!("{base}/health"), 200, "Healthy").await;
    assert_response(format!("{base}/alive"), 200, "Healthy").await;
}

#[tokio::test]
async fn merges_into_a_router_that_waits_for_its_state() {
    let hello = axum::routing::get(|State(name): State<&'static str>| async move { name });
    let app: Router<&'static str> = Router::new()
        .route("/", hello)
        .merge(router(HealthChecks::new()));
    let base = serve_app(app.with_state("shop")).await;
    assert_response(format!("{base}/"), 200, "shop").await;
    assert_response(format!("{base}/health"), 200, "Healthy").await;
}

#[tokio::test]
async fn a_failed_readiness_check_leaves_the_application_alive() {
    let checks = HealthChecks::new()
        .with_check("self", CheckKind::Liveness, || async {
            CheckResult::degraded()
        })
        .with_check("database", CheckKind::Readiness, || async {
            CheckResult::unhealthy()
        });
    let base = serve(checks).await;
    assert_response(format!("{base}/health"), 503, "Unhealthy").await;
    assert_response(format!("{base}/alive"), 200, "Degraded").await;
}

#[tokio::test]
async fn a_failed_liveness_check_fails_both() {
    let checks = HealthChecks::new().with_check("deadlock", CheckKind::Liveness, || async {
        panic!("stuck")
    });
    let base = serve(checks).await;
    assert_response(format!("{base}/health"), 503, "Unhealthy").await;
    assert_response(format!("{base}/alive"), 503, "Unhealthy").await;
}

#[tokio::test]
async fn headers_match_asp_net_core() {
    let base = serve(HealthChecks::new()).await;
    let response = get(format!("{base}/health")).await;
    for (name, value) in [
        ("content-type", "text/plain"),
        ("cache-control", "no-store, no-cache"),
        ("pragma", "no-cache"),
        ("expires", "Thu, 01 Jan 1970 00:00:00 GMT"),
    ] {
        assert_eq!(response.headers()[name], value);
    }
}

#[tokio::test]
async fn head_has_the_status_without_the_body() {
    let checks = HealthChecks::new().with_check("database", CheckKind::Readiness, || async {
        CheckResult::unhealthy()
    });
    let base = serve(checks).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    for (path, code) in [("/health", 503), ("/alive", 200)] {
        let response = client.head(format!("{base}{path}")).send().await.unwrap();
        assert_eq!(response.status().as_u16(), code);
        assert_eq!(response.headers()["cache-control"], "no-store, no-cache");
        assert_eq!(response.text().await.unwrap(), "");
    }
}

#[tokio::test]
async fn checks_run_concurrently() {
    // Each check waits for the other: run one after the other, they would never finish.
    let barrier = Arc::new(Barrier::new(2));
    let check = move || {
        let barrier = Arc::clone(&barrier);
        async move {
            barrier.wait().await;
            CheckResult::healthy()
        }
    };
    let checks = HealthChecks::new()
        .with_check("a", CheckKind::Readiness, check.clone())
        .with_check("b", CheckKind::Liveness, check);
    let base = serve(checks).await;
    let request = assert_response(format!("{base}/health"), 200, "Healthy");
    tokio::time::timeout(Duration::from_secs(10), request)
        .await
        .unwrap();
}
