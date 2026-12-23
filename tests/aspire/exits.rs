//! How a service ends, and what happens to its last telemetry.

use std::net::TcpListener;
use std::time::{Duration, Instant};

use crate::dashboard::{Dashboard, Protocol, wait_for};
use crate::service::{Service, exporting, unique};

/// The time limit of the shutdown and what a busy machine may add.
const LIMIT: Duration = Duration::from_secs(9);

#[test]
fn a_service_works_without_a_dashboard_and_ends_at_once() {
    for signal in ["-TERM", "-INT"] {
        let service = Service::start(&[]);
        assert_eq!(service.get("/items/1").0, 200);
        let exit = service.stop_with(signal);
        assert!(exit.status.success(), "{signal}: {}", exit.output);
        assert!(exit.took < Duration::from_secs(3), "{:?}", exit.took);
        assert!(exit.output.contains("looking up an item"));
        assert!(!exit.output.contains("ERROR"), "{}", exit.output);
    }
}

#[test]
fn the_last_telemetry_is_sent_at_the_end() {
    let dashboard = Dashboard::plain();
    for protocol in Protocol::BOTH {
        let name = unique("last");
        let never = "3600000";
        let attributes = format!("service.name=other,service.instance.id={name}-1");
        let more = [
            ("OTEL_BSP_SCHEDULE_DELAY", never),
            ("OTEL_BLRP_SCHEDULE_DELAY", never),
            ("OTEL_METRIC_EXPORT_INTERVAL", never),
            // `OTEL_SERVICE_NAME` goes before this one, as the specification says.
            ("OTEL_RESOURCE_ATTRIBUTES", attributes.as_str()),
        ];
        let service = Service::exporting_to(&dashboard, protocol, &name, &more);
        service.get("/items/1");
        let path = format!("spans?resource={name}");
        assert!(dashboard.query(&path).is_none());
        assert!(service.stop().status.success());

        assert_eq!(dashboard.spans(&name).len(), 2);
        let mut logs = dashboard.logs(&name).into_iter();
        assert!(logs.any(|(_, log)| log["body"]["stringValue"] == "stopped"));
        assert!(dashboard.resource(&name).is_some());
    }
}

#[test]
fn an_endpoint_that_hangs_delays_the_end_only_so_long() {
    for protocol in Protocol::BOTH {
        // Connections are accepted by the system, and nobody ever answers.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let service = Service::start(&exporting("hanging", &endpoint, protocol));
        assert_eq!(service.get("/items/1").0, 200);
        let exit = service.stop();
        assert!(exit.status.success(), "{}", exit.output);
        assert!(exit.took < LIMIT, "{protocol:?}: {:?}", exit.took);
        assert!(exit.output.contains("telemetry"), "{}", exit.output);
    }
}

#[test]
fn the_time_limit_of_an_export_can_be_set() {
    for protocol in Protocol::BOTH {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let mut variables = exporting("impatient", &endpoint, protocol);
        let limit = "200".to_owned();
        variables.push(("OTEL_EXPORTER_OTLP_TIMEOUT".to_owned(), limit));
        let start = Instant::now();
        let service = Service::start(&variables);
        service.get("/items/1");
        wait_for("failed export", || {
            service.output().contains("ExportError").then_some(())
        });
        // The default is ten seconds.
        assert!(start.elapsed() < Duration::from_secs(9), "{protocol:?}");
    }
}

/// As in a container image without any.
#[test]
fn a_service_starts_without_certificates() {
    for protocol in Protocol::BOTH {
        let mut variables = exporting("bare", "https://127.0.0.1:1", protocol);
        let directory = "/nonexistent".to_owned();
        variables.push(("SSL_CERT_DIR".to_owned(), directory));
        let service = Service::start(&variables);
        assert_eq!(service.get("/items/1").0, 200);
        let exit = service.stop();
        assert!(exit.status.success(), "{}", exit.output);
        assert!(exit.took < LIMIT, "{protocol:?}: {:?}", exit.took);
        let warning = "could not be loaded";
        assert!(exit.output.contains(warning), "{}", exit.output);
    }
}

#[test]
fn an_unknown_sampler_is_warned_about_once() {
    let sampler = ("OTEL_TRACES_SAMPLER".to_owned(), "nonsense".to_owned());
    let exit = Service::start(&[sampler]).stop();
    assert!(exit.status.success(), "{}", exit.output);
    let warnings = exit.output.matches("Unrecognized sampler type").count();
    assert_eq!(warnings, 1, "{}", exit.output);
}

#[test]
fn a_malformed_endpoint_is_an_error_and_no_panic() {
    for protocol in Protocol::BOTH {
        let (status, output) = Service::fail(&exporting("bad", "http://[", protocol));
        assert_eq!(status.code(), Some(1), "{output}");
        assert!(output.contains("Exporter("), "{output}");
    }
}
