//! The `tracing` subscriber: console, OpenTelemetry logs and OpenTelemetry spans.

use opentelemetry_appender_tracing::layer::OpenTelemetryTracingBridge;
use opentelemetry_sdk::logs::SdkLoggerProvider;
use opentelemetry_sdk::trace::SdkTracer;
use tracing::level_filters::LevelFilter;
use tracing::subscriber::{DefaultGuard, SetGlobalDefaultError};
use tracing::{Metadata, Subscriber};
use tracing_log::{AsLog, LogTracer};
use tracing_subscriber::filter::{EnvFilter, FilterExt, FilterFn, filter_fn};
use tracing_subscriber::fmt;
use tracing_subscriber::layer::{Layer, SubscriberExt};
use tracing_subscriber::registry::LookupSpan;

use crate::discovery::Environment;

/// The crates that carry out an export. What they log about one export would be sent with the next,
/// which logs again. `tower_http` is not one: its logs are the application's requests.
const EXPORT_CRATES: [&str; 15] = [
    "opentelemetry",
    // Some use the name of the package as the target of their logs.
    "opentelemetry-http",
    "opentelemetry-otlp",
    "opentelemetry_http",
    "opentelemetry_otlp",
    "opentelemetry_sdk",
    "tonic",
    "tower",
    "hyper",
    "hyper_rustls",
    "hyper_util",
    "h2",
    "reqwest",
    "rustls",
    "rustls_platform_verifier",
];

/// The SDK reports each step of its start at the level `INFO`.
const DEFAULT_LOGS: &str = "info,opentelemetry=warn";

/// Writes to the console from this thread until the guard is dropped.
pub(super) fn console_only(environment: &Environment) -> DefaultGuard {
    let console = fmt::layer().with_filter(log_filter(environment));
    // Not `set_default` of `SubscriberInitExt`: that installs the global `log` bridge as well.
    tracing::subscriber::set_default(tracing_subscriber::registry().with(console))
}

/// Installs the subscriber or, when there is one already, nothing.
pub(super) fn install(
    environment: &Environment,
    tracer: SdkTracer,
    logs: Option<&SdkLoggerProvider>,
) -> Result<(), SetGlobalDefaultError> {
    let console = fmt::layer().with_filter(log_filter(environment));
    let logs = logs.map(|logs| {
        let filter = log_filter(environment).and(not_exporting(LevelFilter::TRACE));
        OpenTelemetryTracingBridge::new(logs).with_filter(filter)
    });
    let subscriber = tracing_subscriber::registry()
        .with(console)
        .with(logs)
        .with(spans(tracer));
    tracing::subscriber::set_global_default(subscriber)?;
    // Not `try_init` of `SubscriberInitExt`: it fails when the application has a `log` logger, and
    // leaves the subscriber installed.
    let bridge = LogTracer::builder().with_max_level(LevelFilter::current().as_log());
    if bridge.init().is_err() {
        tracing::warn!("another `log` logger is installed: its records are not in the telemetry");
    }
    Ok(())
}

/// Spans only: events are sent as logs, which refer to their span, and not a second time inside
/// it. So an event of the level `ERROR` does not make the span a failed one either.
pub(crate) fn spans<S>(tracer: SdkTracer) -> impl Layer<S>
where
    S: Subscriber + for<'span> LookupSpan<'span>,
{
    tracing_opentelemetry::layer()
        .with_tracer(tracer)
        .with_location(false)
        .with_threads(false)
        .with_tracked_inactivity(false)
        .with_filter(not_exporting(LevelFilter::INFO).and(filter_fn(|metadata| metadata.is_span())))
}

fn not_exporting(level: LevelFilter) -> FilterFn<impl Fn(&Metadata<'_>) -> bool> {
    filter_fn(move |metadata| *metadata.level() <= level && !is_exporting(metadata.target()))
        .with_max_level_hint(level)
}

/// Not the filter `Targets`, which knows only prefixes: `h2` would hide a crate `h2o` as well.
fn is_exporting(target: &str) -> bool {
    let name = target.split("::").next().unwrap_or(target);
    EXPORT_CRATES.contains(&name)
}

/// The level of logs, for the console and OpenTelemetry alike.
fn log_filter(environment: &Environment) -> EnvFilter {
    EnvFilter::new(environment.get("RUST_LOG").unwrap_or(DEFAULT_LOGS))
}

#[cfg(test)]
mod tests {
    use tracing_subscriber::layer::Filter;
    use tracing_subscriber::registry::Registry;

    use super::*;

    #[test]
    fn logs_are_of_level_info_unless_rust_log_says_otherwise() {
        for (value, expected) in [
            ("", LevelFilter::INFO),
            (" ", LevelFilter::INFO),
            ("warn", LevelFilter::WARN),
            ("info,basket=trace", LevelFilter::TRACE),
        ] {
            let filter = log_filter(&Environment::from_iter([("RUST_LOG", value)]));
            let hint = Filter::<Registry>::max_level_hint(&filter);
            assert_eq!(hint, Some(expected), "{value:?}");
        }
    }

    #[test]
    fn exporting_is_not_reported() {
        for target in [
            "h2::client",
            "hyper_util::client",
            "tower::buffer::worker",
            "opentelemetry_sdk",
            "opentelemetry-otlp",
        ] {
            assert!(is_exporting(target), "{target}");
        }
        for target in [
            "tower_http::trace",
            "basket",
            "aspire_service_defaults",
            // These only begin like one of the crates.
            "hyperloop_shop::api",
            "h2o_api",
            "tonic_health",
            "reqwest_middleware",
        ] {
            assert!(!is_exporting(target), "{target}");
        }
    }
}
