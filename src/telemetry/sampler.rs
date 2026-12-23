//! Leaves health checks out of the traces, with everything they call.

use opentelemetry::trace::{
    Link, SpanContext, SpanKind, TraceContextExt, TraceFlags, TraceId, TraceState,
};
use opentelemetry::{Context, KeyValue};
use opentelemetry_sdk::trace::{
    Config, IdGenerator, RandomIdGenerator, SamplingDecision, SamplingResult, ShouldSample,
};
use tracing::Dispatch;

/// Marks a context in which nothing is traced.
#[derive(Debug)]
struct Untraced;

/// A context for work that belongs in no trace: its spans, and those of the services it calls, have
/// a parent that is not sampled.
pub(crate) fn untraced() -> Context {
    let ids = RandomIdGenerator::default();
    let parent = SpanContext::new(
        ids.new_trace_id(),
        ids.new_span_id(),
        TraceFlags::NOT_SAMPLED,
        true,
        TraceState::NONE,
    );
    Context::new()
        .with_remote_span_context(parent)
        .with_value(Untraced)
}

/// The configured sampler, except in an [`untraced`] context. A sampler that ignores the parent,
/// such as the `always_on` Aspire sets, would trace that too.
#[derive(Debug, Clone)]
pub(super) struct Sampler(pub(super) Box<dyn ShouldSample>);

impl Sampler {
    /// The sampler the SDK reads from `OTEL_TRACES_SAMPLER`.
    pub(super) fn from_env() -> Self {
        // The provider's builder reads the variables too, and has warned of what is wrong with them.
        let config = tracing::dispatcher::with_default(&Dispatch::none(), Config::default);
        Self(config.sampler)
    }
}

impl ShouldSample for Sampler {
    fn should_sample(
        &self,
        parent: Option<&Context>,
        trace_id: TraceId,
        name: &str,
        kind: &SpanKind,
        attributes: &[KeyValue],
        links: &[Link],
    ) -> SamplingResult {
        if parent.is_some_and(|parent| parent.get::<Untraced>().is_some()) {
            return SamplingResult {
                decision: SamplingDecision::Drop,
                attributes: Vec::new(),
                trace_state: TraceState::NONE,
            };
        }
        self.0
            .should_sample(parent, trace_id, name, kind, attributes, links)
    }
}
