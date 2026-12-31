//! W3C trace context and OTLP/HTTP JSON export. The queue accepts typed
//! measurements and fixed span names. Audit payloads never enter this path.
mod export;
mod metrics;
#[cfg(test)]
mod recovery;
#[cfg(feature = "create-traces")]
mod traces;
mod transport;
use crate::error::{Error, Kind};
pub use metrics::Latency;
use opentelemetry::metrics::Meter;
use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinHandle,
};
#[cfg(feature = "create-traces")]
pub use traces::RecordedSpan;
pub use transport::{SdkShutdown, trace_transport};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Stage {
    Http,
    Rpc,
    PoolWait,
    Queue,
    Reserve,
    Accept,
    Start,
    Commit,
    Replay,
    Upload,
    Download,
    Backlog,
    CpuMilli,
    MemoryMib,
    DiskBytes,
    Scale,
}

impl Stage {
    pub fn metric(self) -> (&'static str, &'static str) {
        match self {
            Self::Http => ("cp.http.duration", "ms"),
            Self::Rpc => ("cp.rpc.duration", "ms"),
            Self::PoolWait => ("cp.pool.wait", "ms"),
            Self::Queue => ("cp.queue.wait", "ms"),
            Self::Reserve => ("cp.reserve.duration", "ms"),
            Self::Accept => ("cp.accept.duration", "ms"),
            Self::Start => ("cp.start.duration", "ms"),
            Self::Commit => ("cp.commit.duration", "ms"),
            Self::Replay => ("cp.replay.duration", "ms"),
            Self::Upload => ("cp.upload.duration", "ms"),
            Self::Download => ("cp.download.duration", "ms"),
            Self::Backlog => ("cp.message.backlog", "{message}"),
            Self::CpuMilli => ("cp.cpu.used", "m{cpu}"),
            Self::MemoryMib => ("cp.memory.used", "MiBy"),
            Self::DiskBytes => ("cp.disk.used", "By"),
            Self::Scale => ("cp.scale.deficit", "{host}"),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub enum Outcome {
    Ok,
    Timeout,
    Retry,
    Error,
    Rejected,
    Cancelled,
}

#[derive(Debug, Clone, Copy)]
pub enum Service {
    Api,
    Runner,
    Autoscaler,
}

#[derive(Debug)]
struct Trace {
    id: String,
    parent: Option<String>,
    sampled: bool,
}

impl Trace {
    fn incoming(header: Option<&str>, sample_per_mille: u16) -> Self {
        header.and_then(Self::extract).unwrap_or_else(|| {
            let id = Uuid::new_v4();
            Self {
                id: id.simple().to_string(),
                parent: None,
                sampled: id.as_u128() % 1000 < u128::from(sample_per_mille),
            }
        })
    }

    fn extract(header: &str) -> Option<Self> {
        let mut parts = header.split('-');
        let (version, id, parent, flags) =
            (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
        let valid =
            |s: &str, len| s.len() == len && s.bytes().all(|c| matches!(c,b'0'..=b'9'|b'a'..=b'f'));
        if version != "00"
            || parts.next().is_some()
            || !valid(id, 32)
            || !valid(parent, 16)
            || !valid(flags, 2)
            || id.bytes().all(|b| b == b'0')
            || parent.bytes().all(|b| b == b'0')
        {
            return None;
        }
        Some(Self {
            id: id.to_owned(),
            parent: Some(parent.to_owned()),
            sampled: u8::from_str_radix(flags, 16).ok()? & 1 != 0,
        })
    }
}

/// Only a validated W3C header can contribute an identifier to audit logs.
pub fn trace_id(traceparent: &str) -> Option<String> {
    Trace::extract(traceparent).map(|trace| trace.id)
}

#[derive(Debug)]
enum Signal {
    Measurement(Stage),
    Span(&'static str),
}

#[derive(Debug)]
struct Point {
    trace: Trace,
    id: String,
    signal: Signal,
    start: u128,
    elapsed: Duration,
    outcome: Outcome,
    value: f64,
}

#[derive(Default, Debug)]
struct Counters {
    dropped: AtomicU64,
    failed_exports: AtomicU64,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Stats {
    pub dropped: u64,
    pub failed_exports: u64,
}

#[derive(Debug, Clone)]
pub struct Telemetry {
    #[cfg(feature = "create-traces")]
    route: String,
    meter: Meter,
    tx: mpsc::Sender<Point>,
    sample_per_mille: u16,
    counters: Arc<Counters>,
}

#[derive(Debug)]
pub struct Exporter {
    #[cfg(feature = "create-traces")]
    traces: SdkShutdown,
    metrics: SdkShutdown,
    close: oneshot::Sender<()>,
    task: JoinHandle<()>,
}

impl Exporter {
    /// After business work drains, flush all signals under one deadline.
    pub async fn shutdown(mut self, timeout: Duration) -> Result<(), Error> {
        let deadline = tokio::time::Instant::now() + timeout.min(Duration::from_secs(3));
        let _ = self.close.send(());
        let metrics = self.metrics.shutdown();
        let traces = async {
            #[cfg(feature = "create-traces")]
            if !matches!(self.traces.shutdown().await, Ok(true)) {
                return Err(Error::new(Kind::Permanent, "trace export incomplete"));
            }
            Ok::<(), Error>(())
        };
        let flush = async { tokio::join!(metrics, traces, &mut self.task) };
        match tokio::time::timeout_at(deadline, flush).await {
            Ok((result, traced, joined)) => {
                joined.map_err(|e| Error::new(Kind::Permanent, "join exporter").with_source(e))?;
                traced?;
                if !matches!(result, Ok(true)) {
                    return Err(Error::new(Kind::Permanent, "metrics export incomplete"));
                }
                Ok(())
            }
            Err(_) => {
                self.task.abort();
                Err(Error::new(Kind::Permanent, "export shutdown timed out"))
            }
        }
    }
}

/// The service and audit exporters use the same OTLP/HTTP origin and transport policy.
pub fn otlp_client(endpoint: &str) -> Result<(reqwest::Url, reqwest::Client), Error> {
    let mut url = reqwest::Url::parse(endpoint)
        .map_err(|_| Error::new(Kind::Permanent, "invalid OTLP URL"))?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(Error::new(Kind::Permanent, "invalid OTLP settings"));
    }
    url.path_segments_mut()
        .map_err(|_| Error::new(Kind::Permanent, "invalid OTLP path"))?
        .pop_if_empty();
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(2))
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| Error::new(Kind::Permanent, "create OTLP pool").with_source(e))?;
    Ok((url, http))
}

impl Telemetry {
    /// Initialize once inside the service runtime, before constructing clients.
    pub fn init(
        service: Service,
        endpoint: &str,
        sample_per_mille: u16,
        capacity: usize,
    ) -> Result<(Self, Exporter), Error> {
        Self::init_with_interval(
            service,
            endpoint,
            sample_per_mille,
            capacity,
            metrics::interval()?,
        )
    }

    /// Explicit interval for embedded services and isolated tests.
    pub fn init_with_interval(
        service: Service,
        endpoint: &str,
        sample_per_mille: u16,
        capacity: usize,
        interval: Duration,
    ) -> Result<(Self, Exporter), Error> {
        if sample_per_mille > 1000
            || !(1..=tokio::sync::Semaphore::MAX_PERMITS).contains(&capacity)
            || interval.as_millis() == 0
            || Instant::now().checked_add(interval).is_none()
        {
            return Err(Error::new(Kind::Permanent, "invalid OTLP settings"));
        }
        let (url, http) = otlp_client(endpoint)?;
        let (tx, rx) = mpsc::channel(capacity);
        let (close, stop) = oneshot::channel();
        let counters = Arc::new(Counters::default());
        let (meter, metrics) = metrics::start(
            service,
            url.clone(),
            http.clone(),
            interval,
            counters.clone(),
        )?;
        #[cfg(feature = "create-traces")]
        let (route, traces) = traces::start(service, url.clone(), http.clone(), counters.clone())?;
        let task = tokio::spawn(export::run(service, url, http, rx, stop, counters.clone()));
        Ok((
            Self {
                #[cfg(feature = "create-traces")]
                route,
                meter,
                tx,
                counters,
                sample_per_mille,
            },
            Exporter {
                #[cfg(feature = "create-traces")]
                traces,
                metrics,
                close,
                task,
            },
        ))
    }

    /// Build instruments once and reuse them across requests and reconnects.
    pub fn meter(&self) -> &Meter {
        &self.meter
    }

    pub fn stats(&self) -> Stats {
        Stats {
            dropped: self.counters.dropped.load(Ordering::Relaxed),
            failed_exports: self.counters.failed_exports.load(Ordering::Relaxed),
        }
    }

    pub fn start(&self, stage: Stage, traceparent: Option<&str>) -> Span {
        Span::new(
            Some(self),
            Signal::Measurement(stage),
            Trace::incoming(traceparent, self.sample_per_mille),
            None,
        )
    }
}

#[derive(Debug)]
#[must_use]
pub struct Span {
    telemetry: Option<Telemetry>,
    #[cfg(feature = "create-traces")]
    recorded: Option<Box<RecordedSpan>>,
    point: Option<Point>,
    clock: Instant,
}

impl Span {
    /// Trace-only spans never add a log or metric. Keep propagation working
    /// even for an in-process listener without an exporter.
    pub fn trace(telemetry: Option<&Telemetry>, name: &'static str, parent: Option<&str>) -> Self {
        let rate = telemetry.map_or(0, |t| t.sample_per_mille);
        Self::new(
            telemetry,
            Signal::Span(name),
            Trace::incoming(parent, rate),
            None,
        )
    }

    pub fn trace_id(&self) -> &str {
        &self.point.as_ref().expect("active span").trace.id
    }

    pub fn child(&self, name: &'static str) -> Option<Self> {
        let parent = self.point.as_ref()?;
        let telemetry = self.telemetry.as_ref()?;
        parent.trace.sampled.then(|| {
            Self::new(
                Some(telemetry),
                Signal::Span(name),
                Trace {
                    id: parent.trace.id.clone(),
                    parent: Some(parent.id.clone()),
                    sampled: true,
                },
                Some(self),
            )
        })
    }

    fn new(
        telemetry: Option<&Telemetry>,
        signal: Signal,
        trace: Trace,
        _parent: Option<&Self>,
    ) -> Self {
        let start = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        #[cfg(feature = "create-traces")]
        let recorded = match (&signal, telemetry) {
            (Signal::Span(name), Some(t)) if trace.sampled => {
                Some(Box::new(match _parent.and_then(|p| p.recorded.as_ref()) {
                    Some(p) => p.child(t, name),
                    None => RecordedSpan::new(t, name, &trace),
                }))
            }
            _ => None,
        };
        let fresh_id = || Uuid::new_v4().simple().to_string()[..16].to_owned();
        #[cfg(not(feature = "create-traces"))]
        let id = fresh_id();
        #[cfg(feature = "create-traces")]
        let id = recorded
            .as_ref()
            .map_or_else(fresh_id, |s| s.context.span_id().to_string());
        let point = Point {
            trace,
            id,
            signal,
            start,
            elapsed: Duration::ZERO,
            outcome: Outcome::Cancelled,
            value: 0.0,
        };
        Span {
            telemetry: telemetry.cloned(),
            #[cfg(feature = "create-traces")]
            recorded,
            point: Some(point),
            clock: Instant::now(),
        }
    }

    pub fn traceparent(&self) -> String {
        let p = self.point.as_ref().expect("active span");
        format!("00-{}-{}-0{}", p.trace.id, p.id, u8::from(p.trace.sampled))
    }

    pub fn finish(mut self, outcome: Outcome) {
        self.record(outcome, None);
    }

    pub fn gauge(mut self, value: u64) {
        self.record(Outcome::Ok, Some(value as f64));
    }

    fn record(&mut self, outcome: Outcome, value: Option<f64>) {
        if let Some(mut point) = self.point.take()
            && let Some(telemetry) = &self.telemetry
            && (point.trace.sampled || matches!(point.signal, Signal::Measurement(_)))
        {
            #[cfg(feature = "create-traces")]
            if let Some(span) = self.recorded.take() {
                span.property("outcome", format!("{outcome:?}"));
                span.property(
                    "span.status_code",
                    if matches!(outcome, Outcome::Ok) {
                        "ok"
                    } else {
                        "error"
                    }
                    .into(),
                );
                return;
            }
            point.elapsed = self.clock.elapsed();
            point.outcome = outcome;
            point.value = value.unwrap_or(point.elapsed.as_secs_f64() * 1000.0);
            if telemetry.tx.try_send(point).is_err() {
                telemetry.counters.dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

impl Drop for Span {
    fn drop(&mut self) {
        self.record(Outcome::Cancelled, None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn per_item_context_and_offline_queue() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        drop(listener);
        let (tel, exporter) = Telemetry::init(Service::Api, &url, 0, 2).unwrap();
        let first = tel.start(
            Stage::Rpc,
            Some("00-00000000000000000000000000000000-1234123412341234-01"),
        );
        assert!(first.traceparent().ends_with("-00"));
        let incoming = "00-12345678123456781234567812345678-1234123412341234-01";
        let second = tel.start(Stage::Rpc, Some(incoming));
        let child = second.traceparent();
        assert!(child.ends_with("-01"));
        assert_eq!(child[3..35], incoming[3..35]);
        assert_ne!(child[36..52], incoming[36..52]);
        first.finish(Outcome::Ok);
        second.finish(Outcome::Timeout);
        // This current-thread test cannot run the consumer until the next await.
        for _ in 0..32 {
            tel.start(Stage::Queue, None).finish(Outcome::Retry);
        }
        assert_eq!(tel.stats().dropped, 32);
        exporter.shutdown(Duration::from_secs(5)).await.unwrap();
        assert_eq!(tel.stats().failed_exports, 3);
    }
}
