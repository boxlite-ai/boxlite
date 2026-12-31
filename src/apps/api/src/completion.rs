//! Native Create milestones. Only the request that confirmed its own Box can time a 201.
use cp_common::telemetry::Latency;
use opentelemetry::metrics::{Counter, Histogram, Meter};
use std::{
    cell::Cell,
    sync::{Arc, OnceLock},
    time::Instant,
};

pub(crate) struct Metrics {
    capacity: Counter<u64>,
    wait: Histogram<f64>,
    inserted: Counter<u64>,
    persist: Histogram<f64>,
    after_commit: Histogram<f64>,
    after_match: Histogram<f64>,
}

#[derive(Default)]
pub(crate) struct RequestTimes {
    matched: Cell<Option<Instant>>,
    confirmed: Cell<Option<(Arc<Metrics>, Instant)>>,
}

tokio::task_local! {
    pub(crate) static TIMES: RequestTimes;
}

pub(crate) fn matched(at: Option<Instant>) {
    let _ = TIMES.try_with(|times| times.matched.set(at));
}

fn duration(metric: &Histogram<f64>, start: Instant, end: Instant) {
    if let Some(elapsed) = end.checked_duration_since(start) {
        metric.record(elapsed.as_secs_f64() * 1000., &[]);
    }
}

impl Metrics {
    pub(crate) fn new(meter: &Meter) -> Self {
        Self {
            capacity: meter.u64_counter("create.capacity.confirmed").build(),
            wait: Latency::Rpc.histogram(meter, "create.capacity.wait_duration"),
            inserted: meter.u64_counter("create.persist.inserted").build(),
            persist: Latency::Database.histogram(meter, "create.persist.duration"),
            after_commit: Latency::Http.histogram(meter, "create.response.after_commit"),
            after_match: Latency::Http.histogram(meter, "create.response.after_start_match"),
        }
    }

    pub(crate) fn occupied(&self) {
        let at = Instant::now();
        self.capacity.add(1, &[]);
        let _ = TIMES.try_with(|times| {
            if let Some(start) = times.matched.get() {
                duration(&self.wait, start, at);
            }
        });
    }
}

// The writer can outlive the HTTP task. Keep its confirmation across the oneshot handoff.
pub(crate) struct Persistence {
    metrics: Arc<Metrics>,
    entered: Instant,
    confirmed: OnceLock<Instant>,
}

impl Persistence {
    pub(crate) fn start(metrics: &Arc<Metrics>) -> Arc<Self> {
        Arc::new(Self {
            metrics: metrics.clone(),
            entered: Instant::now(),
            confirmed: OnceLock::new(),
        })
    }

    pub(crate) fn inserted(&self, at: Instant) {
        self.metrics.inserted.add(1, &[]);
        self.confirm(at);
    }

    fn confirm(&self, at: Instant) -> Instant {
        *self.confirmed.get_or_init(|| {
            duration(&self.metrics.persist, self.entered, at);
            at
        })
    }

    pub(crate) fn verified(&self) {
        let at = self.confirm(Instant::now());
        let _ = TIMES.try_with(|times| times.confirmed.set(Some((self.metrics.clone(), at))));
    }
}

pub(crate) fn response(status: u16, at: Instant) {
    if status != 201 {
        return;
    }
    let _ = TIMES.try_with(|times| {
        if let Some((metrics, confirmed)) = times.confirmed.take() {
            duration(&metrics.after_commit, confirmed, at);
            if let Some(start) = times.matched.get() {
                duration(&metrics.after_match, start, at);
            }
        }
    });
}
