//! Durations cover the caller, the serialized writer and the handoff back to Tokio.
//! A shared transaction's commit time is observed by each waiter, not added per job.
use std::time::Instant;
use tracing_opentelemetry::OpenTelemetrySpanExt;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::next) enum KindOfJob {
    Lookup(usize),
    Create(usize),
    Accept,
    Complete,
    Confirm(usize),
    Capacity,
    Other,
}
impl KindOfJob {
    pub(super) fn items(self) -> usize {
        match self {
            Self::Lookup(n) | Self::Confirm(n) | Self::Create(n) => n,
            _ => 1,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Lookup(_) => "lookup",
            Self::Create(_) => "create",
            Self::Accept => "accept",
            Self::Complete => "complete",
            Self::Confirm(_) => "confirm",
            Self::Capacity => "capacity",
            Self::Other => "other",
        }
    }
}

#[derive(Clone, Copy)]
pub(in crate::next) struct Timing {
    pub(super) kind: KindOfJob,
    pub(super) slots_used: usize,
    pub(super) queued: Instant,
    pub(super) started: Instant,
    pub(super) finished: Instant,
    pub(super) batch: Batch,
    pub(super) sent: Instant,
}

#[derive(Clone, Copy)]
pub(super) struct Batch {
    pub jobs: usize,
    pub items: usize,
    pub committing: Instant,
    pub committed: Instant,
}

impl Timing {
    pub(in crate::next) fn record(
        self,
        requested: Instant,
        spans: &[tracing::Span],
        store: &super::Store,
    ) {
        let resumed = Instant::now();
        let us =
            |later: Instant, earlier: Instant| later.duration_since(earlier).as_micros() as i64;
        let m = [
            ("enqueue_us", us(self.queued, requested)),
            ("queue_us", us(self.started, self.queued)),
            ("execute_us", us(self.finished, self.started)),
            ("wait_commit_us", us(self.batch.committing, self.finished)),
            ("commit_us", us(self.batch.committed, self.batch.committing)),
            ("publish_us", us(self.sent, self.batch.committed)),
            ("resume_us", us(resumed, self.sent)),
            ("batch_jobs", self.batch.jobs as i64),
            ("batch_items", self.batch.items as i64),
            ("slots_used", self.slots_used as i64),
        ];
        for span in spans {
            if !span.is_disabled() {
                for (key, value) in m {
                    span.set_attribute(key, value);
                }
            }
        }
        tracing::debug!(target: "cp.journal", kind=self.kind.label(), fields=?m, "journal job committed");
        #[cfg(test)]
        if let Some(values) = store.timings.get() {
            values
                .lock()
                .unwrap()
                .entry(self.kind.label())
                .or_default()
                .push(m);
        }
        #[cfg(not(test))]
        let _ = store;
    }
}

#[cfg(test)]
pub(super) type Samples = std::sync::OnceLock<
    std::sync::Mutex<std::collections::BTreeMap<&'static str, Vec<[(&'static str, i64); 10]>>>,
>;

#[cfg(test)]
impl super::Store {
    pub(in crate::next) fn start_timing(&self) {
        self.timings
            .get_or_init(Default::default)
            .lock()
            .unwrap()
            .clear();
    }
    pub(in crate::next) fn timing_report(&self) -> serde_json::Value {
        let mut report = serde_json::json!({});
        let mut guard = self
            .timings
            .get()
            .expect("call start_timing first")
            .lock()
            .unwrap();
        for (name, samples) in std::mem::take(&mut *guard) {
            for (i, (key, _)) in samples[0].iter().enumerate() {
                let mut v: Vec<_> = samples.iter().map(|s| s[i].1).collect();
                v.sort_unstable();
                let q = |p: usize| v[(v.len() - 1) * p / 100];
                report[name][*key] = serde_json::json!({"mean":v.iter().sum::<i64>() as f64 / v.len() as f64, "p50":q(50),"p95":q(95),"p99":q(99),"max":v.last(),"n": v.len()});
            }
        }
        report
    }
}
