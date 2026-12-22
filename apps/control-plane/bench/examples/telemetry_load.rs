//! Verify the three OTLP signals against a local recorder without a Collector.
#![recursion_limit = "512"]
#[path = "support/batch.rs"]
mod batch;
use batch::{BATCH, Schedule, Shared, Workload};
use bytes::Bytes;
use cp_common::telemetry::{Exporter, Outcome, Service, Stage, Stats as ExportStats, Telemetry};
use serde_json::Value;
use std::time::{Duration, Instant};
use tokio::task::JoinSet;

struct Signals {
    telemetry: Telemetry,
    exporter: Exporter,
}

impl Workload for Signals {
    const TELEMETRY: bool = true;
    fn response(
        path: &str,
        _query: &str,
        bytes: &[u8],
        stats: &Shared,
        plan: Schedule,
    ) -> Option<Bytes> {
        let body: Value = serde_json::from_slice(bytes).ok()?;
        let (pointer, index) = match path {
            "/v1/logs" => ("/resourceLogs/0/scopeLogs/0/logRecords", 0),
            "/v1/metrics" => ("/resourceMetrics/0/scopeMetrics/0/metrics", 1),
            "/v1/traces" => ("/resourceSpans/0/scopeSpans/0/spans", 2),
            _ => return None,
        };
        let rows = body.pointer(pointer)?.as_array()?;
        let n = rows.len();

        if n == 0 || n > 128 {
            return None;
        }
        let mut state = stats.lock().unwrap();
        state.wire_items += n;
        state.signal_items[index] += n;
        state.signal_batches[index] += 1;
        if index == 2 {
            let at = Instant::now();
            for row in rows {
                let id = usize::from_str_radix(row["traceId"].as_str()?, 16)
                    .ok()?
                    .checked_sub(1)?;
                if std::mem::replace(state.seen.get_mut(id)?, true) {
                    return None;
                }
                state.complete(1, at, plan.due(id / BATCH), plan.end);
            }
        }
        Some(Bytes::from_static(b"{}"))
    }

    fn submit(&self, index: usize, plan: Schedule, stats: &Shared, _: &mut JoinSet<()>) {
        let tel = &self.telemetry;
        let end = plan.end;
        let before = tel.stats().dropped;
        for i in index * BATCH..(index + 1) * BATCH {
            let parent = format!("00-{:032x}-0000000000000001-01", i + 1);
            tel.start(Stage::Start, Some(&parent)).finish(Outcome::Ok);
        }
        let drops = (tel.stats().dropped - before) as usize;
        let mut s = stats.lock().unwrap();
        s.rejected += drops;
        if Instant::now() <= end {
            s.window_rejected += drops;
        }
    }
    async fn close(self) -> (bool, ExportStats) {
        let closed = self
            .exporter
            .shutdown(Duration::from_secs(30))
            .await
            .is_ok();
        (closed, self.telemetry.stats())
    }
}

#[tokio::main]
async fn main() -> batch::Result {
    batch::run("telemetry", std::env::args().skip(1), |endpoint, limit| {
        let (telemetry, exporter) = Telemetry::init(Service::Api, endpoint, 1000, limit * BATCH)?;
        Ok(Signals {
            telemetry,
            exporter,
        })
    })
    .await
}
#[cfg(test)]
mod tests {
    use super::*;
    use batch::Stats;
    use std::sync::{Arc, Mutex};

    fn schedule() -> Schedule {
        let start = Instant::now();
        Schedule {
            start,
            end: start + Duration::from_secs(60),
            batches: 10_000,
        }
    }

    #[test]
    fn fixed_schedule_does_not_depend_on_completion_times() {
        let plan = schedule();
        assert_eq!(plan.due(0), plan.start);
        assert_eq!(plan.due(1) - plan.start, Duration::from_millis(6));
        assert_eq!(plan.due(plan.batches), plan.end);
    }

    #[test]
    fn a_late_completion_is_backlog_even_if_all_outcomes_are_known() {
        let plan = schedule();
        let mut stats = Stats {
            issued: BATCH,
            lag: vec![0],
            rejected: 1,
            window_rejected: 1,
            failed: 1,
            ..Default::default()
        };
        stats.complete(BATCH - 3, plan.end, plan.start, plan.end);
        stats.complete(1, plan.end + Duration::from_millis(1), plan.start, plan.end);
        assert!(stats.conserved(2 * BATCH, BATCH));
        assert_eq!(stats.backlog(), 2);
        assert_eq!(stats.pending(), 0);
        stats.failed += 1;
        assert!(!stats.conserved(2 * BATCH, BATCH));
    }

    #[test]
    fn receiver_counts_actual_batches_and_rejects_duplicate_spans() {
        let stats = Arc::new(Mutex::new(Stats {
            seen: vec![false; BATCH],
            ..Default::default()
        }));
        let plan = schedule();
        let data = br#"{"resourceSpans":[{"scopeSpans":[{"spans":[{"traceId":"1"}]}]}]}"#;
        assert!(Signals::response("/v1/traces", "", data, &stats, plan).is_some());
        assert!(Signals::response("/v1/traces", "", data, &stats, plan).is_none());
        let s = stats.lock().unwrap();
        assert_eq!(s.done, 1);
        assert_eq!(s.signal_batches, [0, 0, 2]);
    }
}
