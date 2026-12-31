//! Item counts follow durable decisions and successful poll responses.
use super::*;
use cp_common::telemetry::{Latency, Telemetry};
use opentelemetry::{
    KeyValue,
    metrics::{Counter, Histogram},
};
use std::time::Instant;

pub(super) struct Metrics {
    batch: Histogram<u64>,
    admission: Counter<u64>,
    accepted: Histogram<f64>,
    boot: Counter<u64>,
    boot_duration: Histogram<f64>,
    saved: Counter<u64>,
    handed: Counter<u64>,
}

impl Metrics {
    pub fn new(t: &Telemetry) -> Arc<Self> {
        let m = t.meter();
        Arc::new(Self {
            batch: m
                .u64_histogram("create.submit.batch_size")
                .with_boundaries(vec![1., 2., 4., 8., 16., 32., 64., 128.])
                .build(),
            admission: m.u64_counter("create.admission.result").build(),
            accepted: Latency::Rpc.histogram(m, "create.admission.duration"),
            boot: m.u64_counter("create.boot.started").build(),
            boot_duration: Latency::Rpc.histogram(m, "create.boot.duration"),
            saved: m.u64_counter("create.result.saved").build(),
            handed: m.u64_counter("create.report.handed").build(),
        })
    }

    pub fn batch(&self, items: &[OperationSubmission]) {
        let n = items.iter().filter(|i| i.kind() == Kind::Create).count();
        if n > 0 {
            self.batch.record(n as u64, &[]);
        }
    }

    pub fn accepted(&self, arrival: Instant) {
        self.admission
            .add(1, &[KeyValue::new("outcome", "accepted")]);
        self.accepted
            .record(arrival.elapsed().as_secs_f64() * 1000., &[]);
    }

    pub fn reply(&self, outcome: AdmissionOutcome) {
        let value = match outcome {
            AdmissionOutcome::Rejected => "rejected",
            AdmissionOutcome::Duplicate => "duplicate",
            _ => return,
        };
        self.admission.add(1, &[KeyValue::new("outcome", value)]);
    }

    pub fn start_boot(&self) -> Instant {
        self.boot.add(1, &[]);
        Instant::now()
    }

    pub fn finish_boot(&self, start: Instant, ok: bool) {
        self.boot_duration.record(
            start.elapsed().as_secs_f64() * 1000.,
            &[KeyValue::new("outcome", if ok { "ok" } else { "error" })],
        );
    }

    pub fn saved(&self, result: &ExecutionResult) {
        let outcome = if result.outcome() == ExecutionOutcome::Succeeded {
            "succeeded"
        } else {
            "failed"
        };
        self.saved.add(1, &[KeyValue::new("outcome", outcome)]);
    }

    pub fn handed(&self, receipts: u64, results: u64) {
        for (report, count) in [("receipt", receipts), ("result", results)] {
            if count > 0 {
                self.handed.add(count, &[KeyValue::new("report", report)]);
            }
        }
    }
}
