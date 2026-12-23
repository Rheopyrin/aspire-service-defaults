//! Collects the telemetry of one test in memory.

use std::collections::BTreeMap;
use std::sync::Once;

use opentelemetry::metrics::{Meter, MeterProvider};
use opentelemetry::propagation::TextMapCompositePropagator;
use opentelemetry::trace::{SpanId, TracerProvider};
use opentelemetry::{KeyValue, global};
use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData};
use opentelemetry_sdk::metrics::{InMemoryMetricExporter, SdkMeterProvider};
use opentelemetry_sdk::propagation::{BaggagePropagator, TraceContextPropagator};
use opentelemetry_sdk::trace::{InMemorySpanExporter, Sampler, SdkTracerProvider, SpanData};
use tracing::subscriber::DefaultGuard;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

pub(crate) type Attributes = BTreeMap<String, String>;

/// Records the spans of this thread, so a test needs a current-thread runtime.
pub(crate) struct Recorder {
    spans: InMemorySpanExporter,
    metrics: InMemoryMetricExporter,
    meters: SdkMeterProvider,
    _subscriber: DefaultGuard,
}

impl Recorder {
    /// With the default sampler of the SDK.
    pub(crate) fn start() -> Self {
        Self::with_sampler(Sampler::ParentBased(Box::new(Sampler::AlwaysOn)))
    }

    pub(crate) fn with_sampler(sampler: Sampler) -> Self {
        static PROPAGATOR: Once = Once::new();
        PROPAGATOR.call_once(|| {
            global::set_text_map_propagator(TextMapCompositePropagator::new(vec![
                Box::new(TraceContextPropagator::new()),
                Box::new(BaggagePropagator::new()),
            ]));
        });
        #[cfg(feature = "axum")]
        let sampler = super::sampler::Sampler(Box::new(sampler));
        let spans = InMemorySpanExporter::default();
        let tracers = SdkTracerProvider::builder()
            .with_simple_exporter(spans.clone())
            .with_sampler(sampler)
            .build();
        let metrics = InMemoryMetricExporter::default();
        let meters = SdkMeterProvider::builder()
            .with_periodic_exporter(metrics.clone())
            .build();
        let subscriber = tracing_subscriber::registry()
            .with(super::subscriber::spans(tracers.tracer("test")))
            .set_default();
        Self {
            spans,
            metrics,
            meters,
            _subscriber: subscriber,
        }
    }

    pub(crate) fn meter(&self) -> Meter {
        self.meters.meter("test")
    }

    /// In the order they ended.
    pub(crate) fn spans(&self) -> Vec<SpanData> {
        self.spans.get_finished_spans().unwrap()
    }

    /// Attributes with the count of a histogram or the value of a sum, for each combination.
    pub(crate) fn metric(&self, name: &str) -> Vec<(Attributes, i64)> {
        self.metrics.reset();
        self.meters.force_flush().unwrap();
        let mut points = Vec::new();
        for resource in self.metrics.get_finished_metrics().unwrap() {
            for metric in resource.scope_metrics().flat_map(|scope| scope.metrics()) {
                if metric.name() != name {
                    continue;
                }
                match metric.data() {
                    AggregatedMetrics::F64(MetricData::Histogram(data)) => {
                        points.extend(data.data_points().map(|point| {
                            let count = i64::try_from(point.count()).unwrap();
                            (attributes(point.attributes()), count)
                        }));
                    }
                    AggregatedMetrics::I64(MetricData::Sum(data)) => {
                        let points_of_sum = data.data_points();
                        points.extend(
                            points_of_sum
                                .map(|point| (attributes(point.attributes()), point.value())),
                        );
                    }
                    other => panic!("unexpected data {other:?}"),
                }
            }
        }
        points
    }
}

pub(crate) fn attributes<'a>(attributes: impl IntoIterator<Item = &'a KeyValue>) -> Attributes {
    attributes
        .into_iter()
        .map(|attribute| (attribute.key.to_string(), attribute.value.to_string()))
        .collect()
}

pub(crate) fn expected(attributes: &[(&str, &str)]) -> Attributes {
    attributes
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect()
}

pub(crate) fn is_root(span: &SpanData) -> bool {
    span.parent_span_id == SpanId::INVALID
}
