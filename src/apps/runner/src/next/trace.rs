//! Per-operation traces for native dispatch. A batch has no single parent.
use super::OperationSubmission;
use cp_common::telemetry::{Exporter, RecordedSpan, Service, Telemetry, trace_id};
use opentelemetry::{Context, ContextGuard, trace::TraceContextExt};
use std::{cell::RefCell, io, time::Duration};
use tracing::{
    Span, Subscriber,
    field::{Field, Visit},
    span::{Attributes, Id, Record},
};
use tracing_subscriber::{
    Layer, filter::filter_fn, layer::Context as Registry, registry::LookupSpan,
};

pub struct Traces(Telemetry, Exporter);
impl Traces {
    /// Standalone receiver for embedded runners.
    pub fn start(endpoint: &str) -> io::Result<Self> {
        let (telemetry, worker) =
            Telemetry::init(Service::Runner, endpoint, 10, 1024).map_err(io::Error::other)?;
        Ok(Self(telemetry, worker))
    }
    pub fn layer<S>(&self) -> impl Layer<S> + use<S>
    where
        S: Subscriber + for<'a> LookupSpan<'a>,
    {
        layer(&self.0)
    }
    pub async fn shutdown(self) {
        if self.1.shutdown(Duration::from_secs(3)).await.is_err() {
            eprintln!("Runner trace export incomplete");
        }
    }
}

pub fn layer<S>(telemetry: &Telemetry) -> impl Layer<S> + use<S>
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    Operations(telemetry.clone()).with_filter(filter_fn(|m| {
        m.is_span() && matches!(m.target(), "cp.operation" | "boxlite.boot")
    }))
}

struct Operations(Telemetry);
thread_local! {
    // Instrument enters and exits on each poll, including after worker migration.
    static ACTIVE: RefCell<Vec<Option<ContextGuard>>> = const { RefCell::new(Vec::new()) };
}

#[derive(Default)]
struct Fields {
    parent: Option<String>,
    properties: Vec<(&'static str, String)>,
}
impl Visit for Fields {
    fn record_str(&mut self, field: &Field, value: &str) {
        match field.name() {
            "traceparent" => self.parent = Some(value.into()),
            key @ ("operation_id" | "outcome" | "operation" | "attempt") => {
                self.properties.push((key, value.into()))
            }
            _ => {}
        }
    }
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.record_str(field, &format!("{value:?}"));
    }
}
impl Fields {
    fn apply(self, span: &RecordedSpan) {
        for (key, value) in self.properties {
            span.property(key, value);
        }
    }
}

impl<S: Subscriber + for<'a> LookupSpan<'a>> Layer<S> for Operations {
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Registry<'_, S>) {
        let Some(current) = ctx.span(id) else { return };
        let mut fields = Fields::default();
        attrs.record(&mut fields);
        let name = attrs.metadata().name();
        let span = if let Some(parent) = current.parent() {
            let extensions = parent.extensions();
            let Some(parent) = extensions.get::<RecordedSpan>() else {
                return;
            };
            parent.child(&self.0, name)
        } else if attrs.metadata().target() == "cp.operation" {
            RecordedSpan::start(&self.0, name, fields.parent.as_deref())
        } else {
            return;
        };
        fields.apply(&span);
        current.extensions_mut().insert(span);
    }
    fn on_record(&self, id: &Id, values: &Record<'_>, ctx: Registry<'_, S>) {
        if let Some(s) = ctx.span(id)
            && let Some(span) = s.extensions().get::<RecordedSpan>()
        {
            let mut fields = Fields::default();
            values.record(&mut fields);
            fields.apply(span);
        }
    }
    fn on_enter(&self, id: &Id, ctx: Registry<'_, S>) {
        let guard = ctx.span(id).and_then(|s| {
            s.extensions().get::<RecordedSpan>().map(|span| {
                Context::new()
                    .with_remote_span_context(span.context.clone())
                    .attach()
            })
        });
        ACTIVE.with_borrow_mut(|active| active.push(guard));
    }
    fn on_exit(&self, _: &Id, _: Registry<'_, S>) {
        ACTIVE.with_borrow_mut(|active| active.pop());
    }
}

pub(super) fn operation(item: &OperationSubmission, stage: &'static str) -> Span {
    let parent = trace_id(&item.traceparent).map(|_| item.traceparent.as_str());
    macro_rules! operation_span {
        ($name:literal) => {tracing::info_span!(target:"cp.operation",parent:None,$name,
            traceparent=parent, operation=?item.kind(),attempt=item.attempt_no,
            operation_id=tracing::field::Empty,outcome=tracing::field::Empty)};
    }
    let span = match stage {
        "runner.op_permission" => operation_span!("runner.op_permission"),
        "runner.recovery" => operation_span!("runner.recovery"),
        _ => operation_span!("runner.operation"),
    };
    let id = &item.operation_id;
    if (id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()))
        || (id.len() == 36 && uuid::Uuid::parse_str(id).is_ok())
    {
        span.record("operation_id", id);
    }
    span
}
