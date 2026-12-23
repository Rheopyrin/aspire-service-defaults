//! The example service against the real Aspire dashboard. Needs Docker.

mod app_host;
mod dashboard;
mod exits;
mod runtimes;
mod service;

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::sync::mpsc;
use std::time::Duration;

use dashboard::{API_KEY, Dashboard, Protocol, Span, attribute, wait_for};
use mock_collector::{MockCollector, MockServer};
use service::{Service, exporting, unique};

/// An order goes from one service to the other: one trace, with logs, in both resources.
fn one_trace_across_two_services(dashboard: &Dashboard, protocol: Protocol) {
    let (shop, catalog) = (unique("shop"), unique("catalog"));
    let second = Service::exporting_to(dashboard, protocol, &catalog, &[]);
    let address = [("services__catalog__http__0", second.url.as_str())];
    let first = Service::exporting_to(dashboard, protocol, &shop, &address);

    for service in [&first, &second] {
        assert_eq!(service.get("/health"), (200, "Degraded".to_owned()));
        assert_eq!(service.get("/alive"), (200, "Healthy".to_owned()));
    }
    let answer = "order 7: 200 OK, item 7 costs 70 EUR".to_owned();
    assert_eq!(first.get("/orders/7"), (200, answer));

    let spans = |service: &str, count: usize| {
        wait_for("spans", || {
            let spans = dashboard.spans(service);
            (spans.len() >= count).then_some(spans)
        })
    };
    let shop_spans = spans(&shop, 2);
    let catalog_spans = spans(&catalog, 2);
    // Exactly these: the health checks came first and would be here too.
    let find = |spans: &[Span], name: &str| {
        assert_eq!(spans.len(), 2);
        let position = spans.iter().position(|span| span.name() == name);
        position.unwrap_or_else(|| panic!("no span {name}"))
    };
    let order = &shop_spans[find(&shop_spans, "GET /orders/{id}")];
    let call = &shop_spans[find(&shop_spans, "GET")];
    let item = &catalog_spans[find(&catalog_spans, "GET /items/{id}")];
    let price = &catalog_spans[find(&catalog_spans, "price")];
    assert_eq!(order.parent(), None);
    for (child, parent) in [(call, order), (item, call), (price, item)] {
        assert_eq!(child.parent(), Some(parent.id()), "{}", child.name());
        assert_eq!(child.trace(), order.trace());
    }
    assert_eq!(order.attribute("http.route"), Some("/orders/{id}"));
    assert_eq!(item.attribute("http.response.status_code"), Some("200"));
    let url = format!("{}/items/7", second.url);
    assert_eq!(call.attribute("url.full"), Some(url.as_str()));

    for (service, body, span) in [
        (&shop, "asking the catalog", order),
        (&catalog, "looking up an item", item),
    ] {
        let log = wait_for("log", || {
            let logs = dashboard.logs(service);
            logs.into_iter()
                .map(|(_, log)| log)
                .find(|log| log["body"]["stringValue"] == body)
        });
        assert_eq!(log["traceId"], span.trace());
        assert_eq!(log["spanId"], span.id());
        assert_eq!(attribute(&log, "id"), Some("7"));
    }
    wait_for("log of the degraded check", || {
        let mut logs = dashboard.logs(&catalog).into_iter();
        logs.find(|(_, log)| {
            log["severityText"] == "Warning"
                && attribute(log, "check") == Some("stock")
                && attribute(log, "description") == Some("stock is low")
        })
    });
    for service in [shop, catalog] {
        let resource = wait_for("all signals", || dashboard.resource(&service));
        assert_eq!(resource["instanceId"], format!("{service}-1"));
    }
}

#[test]
fn grpc() {
    one_trace_across_two_services(&Dashboard::plain(), Protocol::Grpc);
}

#[test]
fn http() {
    one_trace_across_two_services(&Dashboard::plain(), Protocol::Http);
}

#[test]
fn grpc_with_tls() {
    one_trace_across_two_services(&Dashboard::with_tls(), Protocol::Grpc);
}

#[test]
fn http_with_tls() {
    one_trace_across_two_services(&Dashboard::with_tls(), Protocol::Http);
}

/// The dashboard stands in for a service with the development certificate.
#[test]
fn the_http_client_trusts_the_development_certificate() {
    let dashboard = Dashboard::with_tls();
    let url = dashboard.endpoint(Protocol::Http);
    let address = [("services__catalog__https__0", url.as_str())];
    let name = unique("secure");
    let service = Service::exporting_to(&dashboard, Protocol::Http, &name, &address);
    let (status, body) = service.get("/orders/7");
    assert_eq!(status, 200, "{body}\n{}", service.output());
    assert!(body.starts_with("order 7: 403 Forbidden"), "{body}");
}

#[test]
fn the_api_key_opens_the_dashboard() {
    let dashboard = Dashboard::with_api_key();
    for protocol in Protocol::BOTH {
        let headers = format!("x-otlp-api-key={API_KEY}");
        let headers = [("OTEL_EXPORTER_OTLP_HEADERS", headers.as_str())];
        let name = unique("key");
        let service = Service::exporting_to(&dashboard, protocol, &name, &headers);
        service.get("/items/1");
        wait_for("all signals", || dashboard.resource(&name));
    }
}

#[test]
fn a_wrong_api_key_only_loses_telemetry() {
    let dashboard = Dashboard::with_api_key();
    for protocol in Protocol::BOTH {
        let headers = [("OTEL_EXPORTER_OTLP_HEADERS", "x-otlp-api-key=wrong")];
        let name = unique("wrong");
        let service = Service::exporting_to(&dashboard, protocol, &name, &headers);
        service.get("/items/1");
        wait_for("export error on the console", || {
            let output = service.output();
            output.contains("ERROR opentelemetry_sdk").then_some(())
        });
        assert_eq!(service.get("/items/1").0, 200);
        assert!(service.stop().status.success());
        assert!(dashboard.query(&format!("spans?resource={name}")).is_none());
    }
}

/// With all logs on, the export of a log must not be logged and exported in turn.
#[test]
fn an_export_does_not_cause_the_next() {
    let dashboard = Dashboard::plain();
    for protocol in Protocol::BOTH {
        let name = unique("trace");
        let more = [
            ("RUST_LOG", "trace"),
            ("OTEL_BSP_SCHEDULE_DELAY", "100"),
            ("OTEL_BLRP_SCHEDULE_DELAY", "100"),
            ("OTEL_METRIC_EXPORT_INTERVAL", "100"),
        ];
        let service = Service::exporting_to(&dashboard, protocol, &name, &more);
        service.get("/items/1");
        // The console does show the exports, so this waits for a good number of them.
        wait_for("several exports", || {
            let exports = service.output().matches("PeriodicReader").count();
            (exports > 30).then_some(())
        });
        service.stop();

        let logs = dashboard.logs(&name);
        assert!(!logs.is_empty());
        for (scope, log) in logs {
            let own = ["service", "aspire_service_defaults", "axum"];
            let own = own.iter().any(|target| scope.starts_with(target));
            assert!(own, "{scope}: {log}");
        }
        assert_eq!(dashboard.spans(&name).len(), 2);
    }
}

/// What is not sampled is not sent, and the next service is told.
#[test]
fn the_sampler_can_be_set() {
    let dashboard = Dashboard::plain();
    let catalog = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", catalog.local_addr().unwrap());
    let (sender, received) = mpsc::channel();
    std::thread::spawn(move || {
        let (mut connection, _) = catalog.accept().unwrap();
        let lines = BufReader::new(connection.try_clone().unwrap()).lines();
        let head: Vec<_> = lines
            .map(Result::unwrap)
            .take_while(|line| !line.is_empty())
            .collect();
        let answer = b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n";
        connection.write_all(answer).unwrap();
        sender.send(head).unwrap();
    });

    let name = unique("unsampled");
    let more = [
        ("OTEL_TRACES_SAMPLER", "always_off"),
        ("services__catalog__http__0", url.as_str()),
    ];
    let service = Service::exporting_to(&dashboard, Protocol::Grpc, &name, &more);
    assert_eq!(service.get("/orders/7").0, 200);
    assert!(service.stop().status.success());

    let head = received.recv_timeout(Duration::from_secs(60)).unwrap();
    let mut headers = head.iter().filter_map(|line| line.split_once(": "));
    let (_, parent) = headers.find(|(name, _)| *name == "traceparent").unwrap();
    assert!(parent.ends_with("-00"), "{parent}");
    assert!(!dashboard.logs(&name).is_empty());
    assert!(dashboard.spans(&name).is_empty());
}

#[test]
fn metrics_have_the_attributes_of_the_conventions() {
    for (protocol, receiver) in [
        (Protocol::Grpc, mock_collector::Protocol::Grpc),
        (Protocol::Http, mock_collector::Protocol::HttpBinary),
    ] {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let server = MockServer::builder().protocol(receiver).port(0).start();
        let server = runtime.block_on(server).unwrap();
        let endpoint = format!("http://{}", server.addr());

        let catalog = Service::start(&[]);
        let mut variables = exporting("shop", &endpoint, protocol);
        let address = ("services__catalog__http__0".to_owned(), catalog.url.clone());
        variables.push(address);
        let shop = Service::start(&variables);
        shop.get("/orders/7");
        shop.get("/health");

        let port: i64 = catalog.url.rsplit(':').next().unwrap().parse().unwrap();
        let received = |collector: &MockCollector| {
            let duration = |name: &str| {
                collector
                    .expect_histogram(name)
                    .with_attribute("http.request.method", "GET")
                    .with_attribute("http.response.status_code", 200)
                    .with_attribute("network.protocol.version", "1.1")
                    .with_attribute("url.scheme", "http")
            };
            let served = |route: &str| {
                let duration = duration("http.server.request.duration");
                duration.with_attribute("http.route", route).count() > 0
            };
            let called = duration("http.client.request.duration")
                .with_attribute("server.address", "127.0.0.1")
                .with_attribute("server.port", port);
            let exists = |name: &str| collector.expect_metric_with_name(name).count() > 0;
            served("/orders/{id}")
                && served("/health")
                && called.count() > 0
                && exists("http.server.active_requests")
                && exists("tokio.workers")
        };
        let received = server.wait_until(received, Duration::from_secs(60));
        runtime.block_on(received).unwrap();
        drop(shop);
        let end = async { tokio::time::timeout(Duration::from_secs(60), server.shutdown()).await };
        runtime.block_on(end).unwrap().unwrap();
    }
}
