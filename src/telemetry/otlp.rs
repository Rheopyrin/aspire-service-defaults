//! The exporters. The SDK reads most `OTEL_EXPORTER_OTLP_*` variables itself; here is only what it
//! leaves out or gets wrong.

use std::cell::{LazyCell, RefCell};
use std::io;
use std::time::Duration;

use opentelemetry_otlp::tonic_types::transport::ClientTlsConfig;
use opentelemetry_otlp::{
    LogExporter, MetricExporter, Protocol, SpanExporter, WithExportConfig, WithHttpConfig,
    WithTonicConfig,
};
use reqwest::Certificate;
use rustls::RootCertStore;
use tokio::runtime::{self, Runtime};

use super::TelemetryError;
use crate::discovery::Environment;
use crate::tls;

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Transport {
    Grpc,
    Http,
}

#[derive(Debug, Clone, Copy)]
enum Signal {
    Traces,
    Metrics,
    Logs,
}

impl Signal {
    const ALL: [Self; 3] = [Self::Traces, Self::Metrics, Self::Logs];

    /// A setting of this signal, or else the one for all signals.
    fn setting<'a>(self, environment: &'a Environment, name: &str) -> Option<&'a str> {
        let signal = match self {
            Self::Traces => "TRACES",
            Self::Metrics => "METRICS",
            Self::Logs => "LOGS",
        };
        environment
            .get(&format!("OTEL_EXPORTER_OTLP_{signal}_{name}"))
            .or_else(|| environment.get(&format!("OTEL_EXPORTER_OTLP_{name}")))
    }

    fn transport(self, environment: &Environment) -> Transport {
        let Some(protocol) = self.setting(environment, "PROTOCOL") else {
            return Transport::Http;
        };
        match protocol.to_ascii_lowercase().as_str() {
            "grpc" => Transport::Grpc,
            "http/protobuf" => Transport::Http,
            _ => {
                tracing::warn!("OTLP protocol '{protocol}' is not supported, using http/protobuf");
                Transport::Http
            }
        }
    }

    /// Whether the connection may need TLS; gRPC endpoints without a scheme do by default.
    fn may_use_tls(self, environment: &Environment) -> bool {
        self.setting(environment, "ENDPOINT")
            .is_some_and(|endpoint| !endpoint.to_ascii_lowercase().starts_with("http://"))
    }

    /// The time limit of an export. The SDK applies the variable only to an HTTP client of its own.
    fn timeout(self, environment: &Environment) -> Duration {
        self.setting(environment, "TIMEOUT")
            .and_then(|value| value.parse().ok())
            .map_or(DEFAULT_TIMEOUT, Duration::from_millis)
    }
}

/// What the gRPC connections run on. With the runtime of the application a shutdown inside a
/// current-thread one would wait for itself, and without any runtime they could not start.
#[derive(Debug)]
pub(super) struct GrpcRuntime(Option<Runtime>);

impl GrpcRuntime {
    fn start() -> io::Result<Self> {
        runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("otlp-grpc")
            .enable_all()
            .build()
            .map(|runtime| Self(Some(runtime)))
    }
}

/// Dropping a `Runtime` itself inside asynchronous code panics.
impl Drop for GrpcRuntime {
    fn drop(&mut self) {
        if let Some(runtime) = self.0.take() {
            runtime.shutdown_background();
        }
    }
}

pub(super) struct Exporters {
    pub(super) traces: SpanExporter,
    pub(super) metrics: MetricExporter,
    pub(super) logs: LogExporter,
    pub(super) runtime: Option<GrpcRuntime>,
}

macro_rules! exporter {
    ($exporter:ident, $signal:expr, $environment:expr, $tls:expr, $roots:expr) => {
        match $signal.transport($environment) {
            Transport::Grpc => {
                let builder = $exporter::builder().with_tonic();
                if $signal.may_use_tls($environment) {
                    builder.with_tls_config(ClientTlsConfig::clone($tls))
                } else {
                    builder
                }
                .build()
            }
            // The protocol is set because a feature another crate turns on makes JSON the default.
            Transport::Http => $exporter::builder()
                .with_http()
                .with_protocol(Protocol::HttpBinary)
                .with_http_client(http_client($environment, $signal, $roots)?)
                .build(),
        }
        .map_err(TelemetryError::exporter)?
    };
}

impl Exporters {
    /// Builds nothing when `OTEL_EXPORTER_OTLP_ENDPOINT` is not set.
    pub(super) fn build(environment: &Environment) -> Result<Option<Self>, TelemetryError> {
        if environment.get("OTEL_EXPORTER_OTLP_ENDPOINT").is_none() {
            return Ok(None);
        }
        let runtime = Signal::ALL
            .iter()
            .any(|signal| signal.transport(environment) == Transport::Grpc)
            .then(GrpcRuntime::start)
            .transpose()?;
        // Loaded once for all signals: it takes seconds from a macOS keychain, and warns of what is
        // wrong with a certificate.
        let tls = LazyCell::new(grpc_tls);
        let roots = LazyCell::new(|| RefCell::new(tls::extra_roots(environment)));
        let (traces, metrics, logs) = {
            let runtime = runtime.as_ref().and_then(|runtime| runtime.0.as_ref());
            let _entered = runtime.map(Runtime::enter);
            (
                exporter!(SpanExporter, Signal::Traces, environment, &tls, &roots),
                exporter!(MetricExporter, Signal::Metrics, environment, &tls, &roots),
                exporter!(LogExporter, Signal::Logs, environment, &tls, &roots),
            )
        };
        Ok(Some(Self {
            traces,
            metrics,
            logs,
            runtime,
        }))
    }
}

/// Trusts the built-in public roots and those of the operating system, or of `SSL_CERT_DIR` when it
/// is set. Without this configuration tonic trusts nothing. Its own `with_native_roots` would load
/// them for each signal, and fails when there are none.
fn grpc_tls() -> ClientTlsConfig {
    let mut roots = RootCertStore::empty();
    roots.add_parsable_certificates(tls::native_roots());
    ClientTlsConfig::new()
        .trust_anchors(roots.roots)
        .with_webpki_roots()
}

/// The client is built here and not by the SDK: that one ignores `SSL_CERT_DIR` on macOS, and
/// becomes an asynchronous one, which panics on the export threads, when another crate turns on the
/// feature for it. What it finds wrong with `roots` is gone for the next signal.
fn http_client(
    environment: &Environment,
    signal: Signal,
    roots: &RefCell<Vec<Certificate>>,
) -> Result<reqwest::blocking::Client, TelemetryError> {
    let timeout = signal.timeout(environment);
    tls::build_client(&mut roots.borrow_mut(), |roots| {
        let builder = reqwest::blocking::Client::builder()
            .timeout(timeout)
            .tls_certs_merge(roots);
        // Building a blocking client on a thread of a runtime panics.
        std::thread::Builder::new()
            .spawn(move || builder.build())?
            .join()
            .map_err(|_| io::Error::other("the thread building the HTTP client panicked"))?
            .map_err(TelemetryError::exporter)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn environment(variables: &[(&str, &str)]) -> Environment {
        variables.iter().copied().collect()
    }

    #[test]
    fn nothing_is_built_without_an_endpoint() {
        for variables in [
            &[][..],
            &[("OTEL_EXPORTER_OTLP_ENDPOINT", " ")],
            &[("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT", "http://localhost:1")],
        ] {
            assert!(Exporters::build(&environment(variables)).unwrap().is_none());
        }
    }

    #[test]
    fn the_protocol_picks_the_transport() {
        for (protocol, expected) in [
            ("grpc", Transport::Grpc),
            ("GRPC", Transport::Grpc),
            ("http/protobuf", Transport::Http),
            ("http/json", Transport::Http),
            ("nonsense", Transport::Http),
            ("", Transport::Http),
        ] {
            let environment = environment(&[("OTEL_EXPORTER_OTLP_PROTOCOL", protocol)]);
            assert_eq!(Signal::Logs.transport(&environment), expected);
        }
    }

    #[test]
    fn a_setting_of_the_signal_goes_first() {
        let environment = environment(&[
            ("OTEL_EXPORTER_OTLP_PROTOCOL", "grpc"),
            ("OTEL_EXPORTER_OTLP_TRACES_PROTOCOL", "http/protobuf"),
            ("OTEL_EXPORTER_OTLP_TIMEOUT", "1500"),
            ("OTEL_EXPORTER_OTLP_METRICS_TIMEOUT", "soon"),
        ]);
        assert_eq!(Signal::Traces.transport(&environment), Transport::Http);
        assert_eq!(Signal::Metrics.transport(&environment), Transport::Grpc);
        assert_eq!(
            Signal::Traces.timeout(&environment),
            Duration::from_millis(1500)
        );
        assert_eq!(Signal::Metrics.timeout(&environment), DEFAULT_TIMEOUT);
    }

    #[test]
    fn only_an_http_endpoint_goes_without_tls() {
        for (endpoint, expected) in [
            ("http://localhost:18889", false),
            ("HTTP://localhost:18889", false),
            ("https://localhost:18889", true),
            ("localhost:18889", true),
        ] {
            let environment = environment(&[("OTEL_EXPORTER_OTLP_ENDPOINT", endpoint)]);
            assert_eq!(Signal::Traces.may_use_tls(&environment), expected);
        }
    }
}
