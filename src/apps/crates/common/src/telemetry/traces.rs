//! One process reporter routes finished records. Only instance workers perform I/O.
use super::*;
use fastrace::collector::{Config, Reporter, SpanContext, SpanId, SpanRecord, TraceId};
use fastrace_opentelemetry::OpenTelemetryReporter;
use opentelemetry::trace::{SpanContext as Context, TraceFlags};
use opentelemetry_otlp::{WithExportConfig, WithHttpConfig};
use opentelemetry_sdk::{
    Resource,
    error::OTelSdkResult,
    trace::{SpanData, SpanExporter},
};
use std::{
    borrow::Cow,
    collections::HashMap,
    sync::{LazyLock, Mutex, Once},
};

struct Sink {
    tx: mpsc::Sender<SpanRecord>,
    counters: Arc<Counters>,
}
static SINKS: LazyLock<Mutex<HashMap<String, Sink>>> = LazyLock::new(Default::default);
const ROUTE: &str = "cp.local.route";

struct Router;
impl Reporter for Router {
    fn report(&mut self, records: Vec<SpanRecord>) {
        let sinks = SINKS.lock().unwrap();
        for mut record in records {
            let Some(index) = record.properties.iter().position(|(k, _)| k == ROUTE) else {
                continue;
            };
            let (_, key) = record.properties.swap_remove(index);
            if let Some(sink) = sinks.get(key.as_ref())
                && sink.tx.try_send(record).is_err()
            {
                sink.counters.dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

#[derive(Debug)]
struct Sampled(opentelemetry_otlp::SpanExporter);
impl SpanExporter for Sampled {
    fn set_resource(&mut self, resource: &Resource) {
        self.0.set_resource(resource);
    }

    async fn export(&self, mut spans: Vec<SpanData>) -> OTelSdkResult {
        // The adapter defaults flags to zero. Only sampled records reach this worker.
        for span in &mut spans {
            let c = &span.span_context;
            span.span_context = Context::new(
                c.trace_id(),
                c.span_id(),
                TraceFlags::SAMPLED,
                false,
                c.trace_state().clone(),
            );
        }
        self.0.export(spans).await
    }
}

pub(super) fn start(
    service: Service,
    url: reqwest::Url,
    http: reqwest::Client,
    counters: Arc<Counters>,
) -> Result<(String, SdkShutdown), Error> {
    let transport = transport::Transport::new(url, http, "traces", Some(counters.clone()));
    let exporter = opentelemetry_otlp::SpanExporter::builder()
        .with_http()
        .with_protocol(opentelemetry_otlp::Protocol::HttpJson)
        .with_endpoint(transport.endpoint())
        .with_http_client(transport)
        .build()
        .map_err(|_| Error::new(Kind::Permanent, "build trace exporter"))?;
    let resource = Resource::builder_empty()
        .with_service_name(format!("cp-{service:?}").to_lowercase())
        .build();
    let mut reporter = OpenTelemetryReporter::new(
        Sampled(exporter),
        Cow::Owned(resource),
        opentelemetry::InstrumentationScope::builder("cp").build(),
    );
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| fastrace::set_reporter(Router, Config::default()));
    let (tx, mut rx) = mpsc::channel(1024);
    let worker = std::thread::Builder::new()
        .name("cp-traces".into())
        .spawn(move || {
            let mut batch = Vec::with_capacity(128);
            while rx.blocking_recv_many(&mut batch, 128) != 0 {
                reporter.report(std::mem::take(&mut batch));
            }
        })
        .map_err(|e| Error::new(Kind::Permanent, "start trace exporter").with_source(e))?;
    SdkShutdown::start(move || {
        let key = Uuid::new_v4().to_string();
        SINKS
            .lock()
            .unwrap()
            .insert(key.clone(), Sink { tx, counters });
        (key.clone(), move || {
            fastrace::flush();
            SINKS.lock().unwrap().remove(&key);
            worker.join().is_ok()
        })
    })
    .map_err(|e| Error::new(Kind::Permanent, "start trace shutdown").with_source(e))
}

#[derive(Debug)]
pub struct RecordedSpan {
    span: fastrace::Span,
    pub context: Context,
}

impl RecordedSpan {
    pub fn start(t: &Telemetry, name: &'static str, parent: Option<&str>) -> Self {
        Self::new(t, name, &Trace::incoming(parent, t.sample_per_mille))
    }

    pub(super) fn new(t: &Telemetry, name: &'static str, trace: &Trace) -> Self {
        let parent = SpanContext::new(
            TraceId(u128::from_str_radix(&trace.id, 16).unwrap()),
            SpanId(
                trace
                    .parent
                    .as_ref()
                    .map_or(0, |p| u64::from_str_radix(p, 16).unwrap()),
            ),
        )
        .sampled(trace.sampled);
        Self::wrap(t, fastrace::Span::root(name, parent))
    }

    pub fn child(&self, t: &Telemetry, name: &'static str) -> Self {
        Self::wrap(t, fastrace::Span::enter_with_parent(name, &self.span))
    }

    fn wrap(t: &Telemetry, span: fastrace::Span) -> Self {
        span.add_property(|| (ROUTE, t.route.clone()));
        let c = SpanContext::from_span(&span).expect("installed trace reporter");
        let context = Context::new(
            c.trace_id.0.into(),
            c.span_id.0.into(),
            TraceFlags::default().with_sampled(c.sampled),
            false,
            Default::default(),
        );
        Self { span, context }
    }

    pub fn property(&self, key: &'static str, value: String) {
        self.span.add_property(|| (key, value));
    }
}
