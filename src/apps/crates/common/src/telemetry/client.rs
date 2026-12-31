//! Caller-owned timers include permit waits. Dropping a pending future records cancellation.
use super::Latency;
use opentelemetry::{
    KeyValue,
    metrics::{Counter, Histogram, Meter, UpDownCounter},
};
use std::{sync::Arc, time::Instant};

#[derive(Clone, Debug, Default)]
pub struct ClientMetrics(Option<Arc<Instruments>>);

#[derive(Debug)]
struct Instruments {
    rpc: Counter<u64>,
    active: UpDownCounter<i64>,
    rpc_duration: Histogram<f64>,
    db: Counter<u64>,
    db_duration: Histogram<f64>,
    commands: Histogram<u64>,
    rows: Histogram<u64>,
    jobs: Histogram<u64>,
}

pub enum DatabaseCall {
    Begin,
    Transaction(usize),
    Pipeline(usize),
    Eval,
    Journal(usize),
}

#[derive(Clone, Copy)]
pub enum CallResult {
    Ok,
    Error,
    Timeout,
    Unknown,
    Cancelled,
}

#[must_use]
pub struct Call<'a>(Option<Running<'a>>);

struct Running<'a> {
    started: Instant,
    duration: &'a Histogram<f64>,
    active: Option<&'a UpDownCounter<i64>>,
    labels: Vec<KeyValue>,
    result: CallResult,
}

impl ClientMetrics {
    pub fn new(meter: &Meter) -> Self {
        let batch = |name, unit| {
            meter
                .u64_histogram(name)
                .with_unit(unit)
                .with_boundaries(vec![
                    1., 2., 4., 8., 16., 32., 64., 128., 256., 512., 1024., 2048., 4096.,
                ])
                .build()
        };
        Self(Some(Arc::new(Instruments {
            rpc: meter.u64_counter("cp.rpc.client.calls").build(),
            active: meter.i64_up_down_counter("cp.rpc.client.inflight").build(),
            rpc_duration: Latency::Rpc.histogram(meter, "cp.rpc.client.duration"),
            db: meter.u64_counter("cp.db.calls").build(),
            db_duration: Latency::Database.histogram(meter, "cp.db.duration"),
            commands: batch("cp.db.valkey.batch_size", "{command}"),
            rows: batch("cp.db.postgresql.batch_size", "{row}"),
            jobs: batch("cp.db.sqlite.batch_size", "{job}"),
        })))
    }

    pub fn rpc(&self, method: &'static str) -> Call<'_> {
        let Some(m) = self.0.as_ref() else {
            return Call(None);
        };
        let labels = vec![KeyValue::new("method", method)];
        m.rpc.add(1, &labels);
        m.active.add(1, &labels);
        Call(Some(Running {
            started: Instant::now(),
            duration: &m.rpc_duration,
            active: Some(&m.active),
            labels,
            result: CallResult::Cancelled,
        }))
    }

    pub fn database(&self, operation: DatabaseCall) -> Call<'_> {
        let Some(m) = self.0.as_ref() else {
            return Call(None);
        };
        let (system, op, batch) = match operation {
            DatabaseCall::Begin => ("postgresql", "begin", None),
            DatabaseCall::Transaction(n) => ("postgresql", "transaction", Some((&m.rows, n))),
            DatabaseCall::Pipeline(n) => ("valkey", "pipeline", Some((&m.commands, n))),
            DatabaseCall::Eval => ("valkey", "eval", Some((&m.commands, 1))),
            DatabaseCall::Journal(n) => ("sqlite", "transaction", Some((&m.jobs, n))),
        };
        let labels = vec![
            KeyValue::new("system", system),
            KeyValue::new("operation", op),
        ];
        m.db.add(1, &labels);
        if let Some((histogram, size)) = batch {
            histogram.record(size as u64, &labels);
        }
        Call(Some(Running {
            started: Instant::now(),
            duration: &m.db_duration,
            active: None,
            labels,
            result: CallResult::Cancelled,
        }))
    }
}

impl Call<'_> {
    pub fn finish(mut self, result: CallResult) {
        if let Some(call) = &mut self.0 {
            call.result = result;
        }
    }
}

impl Drop for Running<'_> {
    fn drop(&mut self) {
        let ms = self.started.elapsed().as_secs_f64() * 1000.;
        if let Some(active) = self.active {
            active.add(-1, &self.labels);
        }
        self.labels.push(KeyValue::new(
            "result",
            match self.result {
                CallResult::Ok => "ok",
                CallResult::Error => "error",
                CallResult::Timeout => "timeout",
                CallResult::Unknown => "unknown",
                CallResult::Cancelled => "cancelled",
            },
        ));
        self.duration.record(ms, &self.labels);
    }
}
