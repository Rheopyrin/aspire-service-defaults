//! Telemetry in a process with each kind of runtime, or none. The process is this test binary,
//! started again to run only `child`.

use std::process::Command;

use aspire_service_defaults::telemetry::{TelemetryError, init};

use crate::dashboard::{Dashboard, Protocol};
use crate::service::{exporting, unique};

const CASE_VARIABLE: &str = "TEST_CASE";

#[test]
fn telemetry_needs_no_particular_runtime() {
    let dashboard = Dashboard::plain();
    for protocol in Protocol::BOTH {
        for case in [
            "multi-thread",
            "current-thread",
            "none",
            "before",
            "dropped",
            "logger",
        ] {
            let name = unique("runtime");
            let output = Command::new(std::env::current_exe().unwrap())
                .args(["runtimes::child", "--exact", "--ignored", "--nocapture"])
                .envs(exporting(&name, &dashboard.endpoint(protocol), protocol))
                .env(CASE_VARIABLE, case)
                .output()
                .unwrap();
            let text = String::from_utf8_lossy(&output.stdout);
            let errors = String::from_utf8_lossy(&output.stderr);
            assert!(output.status.success(), "{case}: {text}{errors}");
            assert_eq!(dashboard.spans(&name).len(), 1, "{case}: {text}{errors}");
            let resource = dashboard.resource(&name);
            assert!(resource.is_some(), "{protocol:?} {case}: {text}{errors}");
        }
    }
}

#[test]
#[ignore = "started by the test above"]
fn child() {
    use tokio::runtime::Builder;

    let multi_thread = || Builder::new_multi_thread().enable_all().build().unwrap();
    let current_thread = || Builder::new_current_thread().enable_all().build().unwrap();
    match std::env::var(CASE_VARIABLE).unwrap().as_str() {
        "multi-thread" => multi_thread().block_on(async { run() }),
        "current-thread" => current_thread().block_on(async { run() }),
        "none" => run(),
        "before" => {
            let telemetry = init("runtime").unwrap();
            current_thread().block_on(async {
                work();
                telemetry.shutdown().unwrap();
            });
        }
        "dropped" => current_thread().block_on(async {
            let _telemetry = init("runtime").unwrap();
            work();
        }),
        // The application keeps its own `log` logger; all the rest works.
        "logger" => {
            tracing_log::LogTracer::init().unwrap();
            run();
        }
        other => panic!("{other}"),
    }
}

fn run() {
    let telemetry = init("runtime").unwrap();
    let second = init("runtime").unwrap_err();
    assert!(matches!(second, TelemetryError::AlreadyInstalled(_)));
    work();
    telemetry.shutdown().unwrap();
}

fn work() {
    let _span = tracing::info_span!("work").entered();
    tracing::info!("working");
    let meter = opentelemetry::global::meter("test");
    meter.u64_counter("jobs").build().add(1, &[]);
}
