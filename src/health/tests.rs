use std::io;
use std::sync::{Arc, Mutex};

use super::*;

fn fixed(result: CheckResult) -> impl Fn() -> std::future::Ready<CheckResult> {
    move || std::future::ready(result.clone())
}

fn entry(name: &str, result: CheckResult) -> HealthReportEntry {
    let name = name.to_owned();
    HealthReportEntry { name, result }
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
        report.entries,
        [
            entry("a", CheckResult::degraded()),
            entry("b", CheckResult::healthy()),
            entry("c", broken),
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
    assert_eq!(report.entries, [entry("live", CheckResult::healthy())]);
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
    let entries = checks.run_all().await.entries;
    let unhealthy = |message: &str| CheckResult::unhealthy().with_description(message);
    assert_eq!(entries[0].result, unhealthy("the check panicked: early"));
    assert_eq!(entries[1].result, unhealthy("the check panicked: late 1"));
    assert_eq!(entries[2].result, CheckResult::healthy());
}

/// Console output of this thread.
#[derive(Clone, Default)]
struct Output(Arc<Mutex<Vec<u8>>>);

impl io::Write for Output {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn checks_that_are_not_healthy_are_logged() {
    let output = Output::default();
    let writer = output.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || writer.clone())
        .with_ansi(false)
        .with_target(false)
        .without_time();
    let _guard = tracing::subscriber::set_default(subscriber.finish());

    let slow = CheckResult::degraded().with_description("slow");
    let gone = CheckResult::unhealthy().with_description("no connection");
    HealthChecks::new()
        .with_check("fine", CheckKind::Readiness, fixed(CheckResult::healthy()))
        .with_check("cache", CheckKind::Readiness, fixed(slow))
        .with_check("database", CheckKind::Readiness, fixed(gone))
        .with_check("broken", CheckKind::Readiness, || async { panic!("oops") })
        .run_all()
        .await;

    let output = String::from_utf8(output.0.lock().unwrap().clone()).unwrap();
    let lines: Vec<_> = output.lines().map(str::trim).collect();
    assert_eq!(
        lines,
        [
            r#"WARN health check is degraded check="cache" description="slow""#,
            r#"ERROR health check is unhealthy check="database" description="no connection""#,
            r#"ERROR health check is unhealthy check="broken" description="the check panicked: oops""#,
        ]
    );
}
