//! Traces, metrics and logs over OTLP, as the Aspire dashboard receives them.
//!
//! [`init`] sets up the process: a `tracing` subscriber that writes to the console and to
//! OpenTelemetry, the global tracer and meter providers, and the W3C `traceparent` and `baggage`
//! propagator. Spans and events of `tracing` become OpenTelemetry spans and logs; metrics are
//! recorded with the `opentelemetry` crate.
//!
//! ```no_run
//! let telemetry = aspire_service_defaults::telemetry::init(env!("CARGO_PKG_NAME"))?;
//! tracing::info!("started");
//! telemetry.shutdown()?;
//! # Ok::<(), aspire_service_defaults::telemetry::TelemetryError>(())
//! ```
//!
//! # Configuration
//!
//! It comes from the environment variables an Aspire `AppHost` sets:
//!
//! - `OTEL_EXPORTER_OTLP_ENDPOINT`: where to send telemetry. Without it only the console output
//!   remains; trace context is still passed on.
//! - `OTEL_EXPORTER_OTLP_PROTOCOL`: `grpc` or `http/protobuf`, the latter by default.
//! - `OTEL_EXPORTER_OTLP_HEADERS`, `OTEL_EXPORTER_OTLP_TIMEOUT`, `OTEL_SERVICE_NAME`,
//!   `OTEL_RESOURCE_ATTRIBUTES`, `OTEL_TRACES_SAMPLER`, `OTEL_BSP_*`, `OTEL_BLRP_*` and
//!   `OTEL_METRIC_EXPORT_INTERVAL`, with their meaning in the OpenTelemetry specification.
//! - `SSL_CERT_DIR` and `SSL_CERT_FILE`: certificates to trust besides the public ones.
//! - `RUST_LOG`: which logs to write and to send, see [`EnvFilter`]; `info` by default. It does not
//!   affect traces, which take spans of the level `INFO` and above.
//!
//! [`EnvFilter`]: tracing_subscriber::EnvFilter

#[cfg(any(feature = "axum", feature = "reqwest"))]
pub(crate) mod http;
mod otlp;
mod resource;
#[cfg(feature = "axum")]
pub(crate) mod sampler;
mod subscriber;
#[cfg(all(test, any(feature = "axum", feature = "reqwest")))]
pub(crate) mod test_support;

use std::error::Error;
use std::io;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use opentelemetry::propagation::TextMapCompositePropagator;
use opentelemetry::{global, trace::TracerProvider as _};
use opentelemetry_sdk::error::{OTelSdkError, OTelSdkResult};
use opentelemetry_sdk::logs::SdkLoggerProvider;
use opentelemetry_sdk::metrics::SdkMeterProvider;
use opentelemetry_sdk::propagation::{BaggagePropagator, TraceContextPropagator};
use opentelemetry_sdk::trace::SdkTracerProvider;

use crate::discovery::Environment;

/// How long the last export may take when the application ends.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// Why telemetry could not be set up or shut down.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum TelemetryError {
    /// The process already has a global `tracing` subscriber.
    #[error("a global tracing subscriber is already installed")]
    AlreadyInstalled(#[source] Box<dyn Error + Send + Sync>),
    /// The exporter could not be built, for example because the endpoint is not a URL.
    #[error("the OTLP exporter could not be built")]
    Exporter(#[source] Box<dyn Error + Send + Sync>),
    /// A thread of the exporter could not be started.
    #[error("a thread for telemetry could not be started")]
    Thread(#[from] io::Error),
    /// The last telemetry could not be sent.
    #[error("the last telemetry could not be sent")]
    Shutdown(#[source] Box<dyn Error + Send + Sync>),
    /// The last telemetry was not sent in time.
    #[error("the last telemetry was not sent within {0:?}")]
    ShutdownTimeout(Duration),
}

impl TelemetryError {
    fn exporter(error: impl Error + Send + Sync + 'static) -> Self {
        Self::Exporter(Box::new(error))
    }
}

/// Keeps telemetry running. Exports happen in the background, so what is not sent yet when the
/// process ends is lost unless this value is shut down or dropped before.
#[derive(Debug)]
#[must_use = "telemetry stops when this value is dropped"]
pub struct Telemetry(Option<Providers>);

impl Telemetry {
    /// Sends what is left and stops. Blocks the thread, for five seconds at most.
    ///
    /// It can be called in asynchronous code, also on a current-thread runtime: the exporter does
    /// not need the runtime of the application.
    ///
    /// # Errors
    ///
    /// Fails when telemetry could not be sent. Success is no proof that everything arrived: the
    /// OpenTelemetry SDK only logs traces and logs that the server rejected.
    pub fn shutdown(mut self) -> Result<(), TelemetryError> {
        self.0
            .take()
            .map_or(Ok(()), |providers| providers.shut_down(SHUTDOWN_TIMEOUT))
    }
}

/// Does what [`shutdown`](Telemetry::shutdown) does, and logs the error.
impl Drop for Telemetry {
    fn drop(&mut self) {
        let providers = self.0.take();
        if let Some(Err(error)) = providers.map(|all| all.shut_down(SHUTDOWN_TIMEOUT)) {
            let source = error.source().map(ToString::to_string);
            tracing::warn!(source, "{error}");
        }
    }
}

/// Sets up telemetry for the process; to be called once, at the start.
///
/// `service_name` is used when neither `OTEL_SERVICE_NAME` nor `OTEL_RESOURCE_ATTRIBUTES` has a
/// name; `env!("CARGO_PKG_NAME")` is a good one. An asynchronous runtime is not needed, but only
/// when called inside one are its metrics reported.
///
/// # Errors
///
/// Fails when the process already has a `tracing` subscriber or when the configuration is not
/// valid; nothing is installed then. An endpoint that does not answer is no error: failed exports are
/// logged to the console. Neither is a `log` logger of the application, which stays: records of the
/// crate `log` then go only there.
pub fn init(service_name: &str) -> Result<Telemetry, TelemetryError> {
    let environment = Environment::from_env();
    let providers = {
        // Shows what the SDK says about its configuration: the real subscriber needs the result.
        let _console = subscriber::console_only(&environment);
        Providers::build(&environment, service_name)?
    };

    let tracer = providers.traces.tracer(env!("CARGO_PKG_NAME"));
    let logs = providers.exported.as_ref().map(|exported| &exported.logs);
    if let Err(error) = subscriber::install(&environment, tracer, logs) {
        // Nothing has been recorded, so there is nothing to lose.
        let _ = providers.shut_down(SHUTDOWN_TIMEOUT);
        return Err(TelemetryError::AlreadyInstalled(Box::new(error)));
    }
    global::set_tracer_provider(providers.traces.clone());
    global::set_text_map_propagator(TextMapCompositePropagator::new(vec![
        Box::new(TraceContextPropagator::new()),
        Box::new(BaggagePropagator::new()),
    ]));
    if let Some(exported) = &providers.exported {
        global::set_meter_provider(exported.metrics.clone());
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            opentelemetry_instrumentation_tokio::observe_runtime(&runtime);
        }
    }
    Ok(Telemetry(Some(providers)))
}

#[derive(Debug)]
struct Providers {
    /// There also without an exporter: trace context is passed on, and that needs spans.
    traces: SdkTracerProvider,
    exported: Option<Exported>,
}

/// What only makes sense with an exporter.
#[derive(Debug)]
struct Exported {
    metrics: SdkMeterProvider,
    logs: SdkLoggerProvider,
    /// Runs the gRPC connections.
    runtime: Option<otlp::GrpcRuntime>,
}

impl Providers {
    fn build(environment: &Environment, service_name: &str) -> Result<Self, TelemetryError> {
        let resource = resource::resource(environment, service_name);
        let traces = SdkTracerProvider::builder().with_resource(resource.clone());
        #[cfg(feature = "axum")]
        let traces = traces.with_sampler(sampler::Sampler::from_env());
        let Some(exporters) = otlp::Exporters::build(environment)? else {
            return Ok(Self {
                traces: traces.build(),
                exported: None,
            });
        };
        let metrics = SdkMeterProvider::builder().with_resource(resource.clone());
        let logs = SdkLoggerProvider::builder().with_resource(resource);
        Ok(Self {
            traces: traces.with_batch_exporter(exporters.traces).build(),
            exported: Some(Exported {
                metrics: metrics.with_periodic_exporter(exporters.metrics).build(),
                logs: logs.with_batch_exporter(exporters.logs).build(),
                runtime: exporters.runtime,
            }),
        })
    }

    /// Shuts the providers down at the same time, so that a dead endpoint costs one timeout and
    /// not three. The limit is kept here because the meter provider ignores its own.
    fn shut_down(self, limit: Duration) -> Result<(), TelemetryError> {
        let Some(exported) = self.exported else {
            return Ok(());
        };
        let deadline = Instant::now() + limit;
        let (traces, metrics, logs) = (self.traces, exported.metrics, exported.logs);
        let tasks: [Box<dyn FnOnce() -> OTelSdkResult + Send>; 3] = [
            Box::new(move || traces.shutdown_with_timeout(limit)),
            Box::new(move || metrics.shutdown_with_timeout(limit)),
            Box::new(move || logs.shutdown_with_timeout(limit)),
        ];

        let (sender, results) = mpsc::channel();
        let count = tasks.len();
        for task in tasks {
            let sender = sender.clone();
            std::thread::Builder::new()
                .name("telemetry-shutdown".to_owned())
                .spawn(move || sender.send(task()))?;
        }
        let mut outcome = Ok(());
        for _ in 0..count {
            let left = deadline.saturating_duration_since(Instant::now());
            match results.recv_timeout(left) {
                Ok(Ok(())) => {}
                // The tracer provider hides a timeout inside another error, so the clock decides.
                Ok(Err(error))
                    if !matches!(error, OTelSdkError::Timeout(_)) && Instant::now() < deadline =>
                {
                    outcome = outcome.and(Err(TelemetryError::Shutdown(Box::new(error))));
                }
                Ok(Err(_)) | Err(_) => outcome = Err(TelemetryError::ShutdownTimeout(limit)),
            }
        }
        // The exports needed it until now.
        drop(exported.runtime);
        outcome
    }
}

#[cfg(test)]
mod tests {
    use opentelemetry_sdk::trace::{Span, SpanData, SpanProcessor};

    use super::*;

    /// Uses up the time it gets, like the batch processor of a server that never answers.
    #[derive(Debug)]
    struct Hanging;

    impl SpanProcessor for Hanging {
        fn on_start(&self, _: &mut Span, _: &opentelemetry::Context) {}

        fn on_end(&self, _: SpanData) {}

        fn force_flush(&self) -> OTelSdkResult {
            Ok(())
        }

        fn shutdown_with_timeout(&self, timeout: Duration) -> OTelSdkResult {
            std::thread::sleep(timeout);
            Err(OTelSdkError::Timeout(timeout))
        }
    }

    #[test]
    fn a_timeout_is_always_reported_as_one() {
        let limit = Duration::from_millis(10);
        // Which of the two notices first is a matter of chance.
        for _ in 0..20 {
            let traces = SdkTracerProvider::builder().with_span_processor(Hanging);
            let providers = Providers {
                traces: traces.build(),
                exported: Some(Exported {
                    metrics: SdkMeterProvider::builder().build(),
                    logs: SdkLoggerProvider::builder().build(),
                    runtime: None,
                }),
            };
            let error = providers.shut_down(limit).unwrap_err();
            assert!(
                matches!(error, TelemetryError::ShutdownTimeout(_)),
                "{error:?}"
            );
        }
    }
}
