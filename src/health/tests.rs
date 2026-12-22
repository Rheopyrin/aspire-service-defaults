use super::*;

fn fixed(result: CheckResult) -> impl Fn() -> std::future::Ready<CheckResult> {
    move || std::future::ready(result.clone())
}

#[tokio::test]
async fn no_checks_are_healthy() {
    let checks = HealthChecks::new();
    assert_eq!(checks.run_all().await.status(), HealthStatus::Healthy);
    assert_eq!(checks.run_liveness().await.status(), HealthStatus::Healthy);
}

#[tokio::test]
async fn the_worst_result_wins() {
    let checks = HealthChecks::new()
        .with_check("a", CheckKind::Liveness, fixed(CheckResult::degraded()))
        .with_check("b", CheckKind::Liveness, fixed(CheckResult::healthy()));
    assert_eq!(checks.run_all().await.status(), HealthStatus::Degraded);

    let broken = CheckResult::unhealthy().with_description("no connection");
    let checks = checks.with_check("c", CheckKind::Readiness, fixed(broken.clone()));
    let report = checks.run_all().await;
    assert_eq!(report.status(), HealthStatus::Unhealthy);
    assert_eq!(
        report.results,
        [
            ("a".to_owned(), CheckResult::degraded()),
            ("b".to_owned(), CheckResult::healthy()),
            ("c".to_owned(), broken),
        ]
    );
}

#[tokio::test]
async fn liveness_runs_only_liveness_checks() {
    let checks = HealthChecks::new()
        .with_check("live", CheckKind::Liveness, fixed(CheckResult::healthy()))
        .with_check("ready", CheckKind::Readiness, || async {
            panic!("must not run")
        });
    let report = checks.run_liveness().await;
    assert_eq!(
        report.results,
        [("live".to_owned(), CheckResult::healthy())]
    );
}

#[tokio::test]
async fn a_panic_is_unhealthy_and_leaves_the_other_checks_alone() {
    fn panics_before_the_future() -> std::future::Ready<CheckResult> {
        panic!("early")
    }
    let checks = HealthChecks::new()
        .with_check("early", CheckKind::Readiness, panics_before_the_future)
        .with_check("late", CheckKind::Readiness, || async {
            panic!("late {}", 1)
        })
        .with_check("fine", CheckKind::Readiness, fixed(CheckResult::healthy()));
    let results = checks.run_all().await.results;
    let unhealthy = |message: &str| CheckResult::unhealthy().with_description(message);
    assert_eq!(results[0].1, unhealthy("the check panicked: early"));
    assert_eq!(results[1].1, unhealthy("the check panicked: late 1"));
    assert_eq!(results[2].1, CheckResult::healthy());
}
