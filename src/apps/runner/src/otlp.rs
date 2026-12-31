//! Mirror fixed native diagnostics without exporting error details or tenant fields.
use cp_common::telemetry::{self, Exporter, Service, Telemetry};
use opentelemetry::trace::{SpanContext, TraceContextExt};
use serde_json::json;
use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinHandle,
};
use tracing::{Event, Level, Subscriber, field};
use tracing_subscriber::layer::{Context, Layer};

struct Line {
    time: SystemTime,
    level: Level,
    text: String,
    attributes: Vec<serde_json::Value>,
    context: SpanContext,
}

#[derive(Clone)]
pub struct Logs {
    tx: mpsc::Sender<Line>,
    lost: Arc<AtomicU64>,
}

pub struct Export {
    pub logs: Logs,
    pub rpc: Telemetry,
    worker: JoinHandle<()>,
    stop: oneshot::Sender<()>,
    exporter: Exporter,
}

impl Export {
    pub fn start(endpoint: &str) -> io::Result<Self> {
        let (mut url, client) = telemetry::otlp_client(endpoint).map_err(io::Error::other)?;
        url.path_segments_mut()
            .expect("validated OTLP URL")
            .pop_if_empty()
            .extend(["v1", "logs"]);
        let (rpc, exporter) =
            Telemetry::init(Service::Runner, endpoint, 10, 1024).map_err(io::Error::other)?;
        let (tx, mut rx) = mpsc::channel::<Line>(1024);
        let (stop, mut close) = oneshot::channel();
        let lost = Arc::new(AtomicU64::new(0));
        let logs = Logs {
            tx,
            lost: lost.clone(),
        };
        let worker = tokio::spawn(async move {
            let mut batch = Vec::with_capacity(128);
            let mut closing = false;
            loop {
                tokio::select! {
                    biased;
                    _ = &mut close, if !closing => { closing = true; rx.close(); continue; }
                    n = rx.recv_many(&mut batch, 128) => if n == 0 {break;}
                }
                let records: Vec<_> = batch
                    .drain(..)
                    .map(|line| {
                        let severity = match line.level {
                            Level::ERROR => 17,
                            Level::WARN => 13,
                            _ => 9,
                        };
                        let at = line
                            .time
                            .duration_since(UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_nanos();
                        let mut record = json!({"timeUnixNano": at.to_string(), "severityNumber": severity,
                        "severityText": line.level.as_str(), "body": {"stringValue": line.text}});
                        if !line.attributes.is_empty() {
                            record["attributes"] = serde_json::Value::Array(line.attributes);
                        }
                        if line.context.is_valid() {
                            record["traceId"] = json!(line.context.trace_id().to_string());
                            record["spanId"] = json!(line.context.span_id().to_string());
                            record["flags"] = json!(u8::from(line.context.is_sampled()));
                        }
                        record
                    })
                    .collect();
                let count = records.len();
                let payload = json!({"resourceLogs":[{
                    "resource":{"attributes":[{"key":"service.name","value":{"stringValue":"cp-runner"}}]},
                    "scopeLogs":[{"scope":{"name":"cp.runner"},"logRecords":records}]
                }]});
                if !client
                    .post(url.clone())
                    .json(&payload)
                    .send()
                    .await
                    .is_ok_and(|r| r.status().is_success())
                {
                    lost.fetch_add(count as u64, Ordering::Relaxed);
                }
            }
        });
        Ok(Self {
            logs,
            rpc,
            worker,
            stop,
            exporter,
        })
    }

    pub async fn shutdown(mut self) {
        let _ = self.stop.send(());
        let deadline = Duration::from_secs(3);
        let (logs, rpc) = tokio::join!(
            tokio::time::timeout(deadline, &mut self.worker),
            self.exporter.shutdown(deadline)
        );
        if logs.is_err() {
            self.worker.abort();
        }
        let lost = self.logs.lost.load(Ordering::Relaxed);
        let stats = self.rpc.stats();
        if lost != 0
            || stats.dropped != 0
            || stats.failed_exports != 0
            || !matches!(logs, Ok(Ok(())))
            || rpc.is_err()
        {
            eprintln!("Runner telemetry incomplete: {lost} lost log records, {stats:?}");
        }
    }
}

#[derive(Default)]
struct Message {
    text: Option<String>,
    attributes: Vec<serde_json::Value>,
}

impl field::Visit for Message {
    fn record_u64(&mut self, field: &field::Field, value: u64) {
        if matches!(
            field.name(),
            "first"
                | "last"
                | "pending"
                | "ledger_epoch"
                | "stream_epoch"
                | "ack_before"
                | "ack_after"
                | "elapsed_us"
                | "wait_ms"
                | "retry_ms"
        ) {
            self.attributes
                .push(json!({"key":field.name(),"value":{"intValue":value.to_string()}}));
        }
    }

    fn record_str(&mut self, field: &field::Field, value: &str) {
        if field.name() == "reason"
            && matches!(
                value,
                "advanced" | "stationary" | "empty" | "stale" | "invalid" | "transport" | "journal"
            )
        {
            self.attributes
                .push(json!({"key":"reason","value":{"stringValue":value}}));
        }
    }

    fn record_debug(&mut self, field: &field::Field, value: &dyn std::fmt::Debug) {
        if field.name() != "message" {
            return;
        }
        let text = format!("{value:?}");
        if matches!(
            text.as_str(),
            "runner control or health changed"
                | "runner journal batch rolled back"
                | "executor recovery panicked; leaving operation for reconciliation"
                | "executor panicked"
                | "cannot read interrupted operation"
                | "runner registration failed; retrying"
                | "deferred orphan sweep failed"
                | "runner drain expired; unfinished work remains in the journal"
                | "runner heartbeat failed"
                | "runner maintenance failed"
                | "runner capacity report"
        ) {
            self.text = Some(text);
        }
    }
}

impl<S: Subscriber> Layer<S> for Logs {
    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        let mut message = Message::default();
        event.record(&mut message);
        if let Some(text) = message.text {
            if text != "runner capacity report" {
                message.attributes.clear();
            }
            let line = Line {
                time: SystemTime::now(),
                level: *event.metadata().level(),
                text,
                attributes: message.attributes,
                // A subscriber cannot re-enter tracing's dispatcher here.
                context: opentelemetry::Context::current()
                    .span()
                    .span_context()
                    .clone(),
            };
            if self.tx.try_send(line).is_err() {
                self.lost.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracing_subscriber::prelude::*;

    #[test]
    fn only_capacity_diagnostics_export_allowlisted_attributes() {
        let (tx, mut rx) = mpsc::channel(3);
        let logs = Logs {
            tx,
            lost: Arc::default(),
        };
        tracing::subscriber::with_default(tracing_subscriber::registry().with(logs), || {
            tracing::info!(
                first = 11u64,
                reason = "stationary",
                retry_ms = 5u64,
                token = "private",
                "runner capacity report"
            );
            tracing::warn!(
                first = "private",
                reason = "private",
                tenant = 9u64,
                "runner capacity report"
            );
            tracing::warn!(
                first = 11u64,
                reason = "stationary",
                "runner heartbeat failed"
            );
        });
        assert_eq!(
            rx.try_recv().unwrap().attributes,
            vec![
                json!({"key":"first","value":{"intValue":"11"}}),
                json!({"key":"reason","value":{"stringValue":"stationary"}}),
                json!({"key":"retry_ms","value":{"intValue":"5"}}),
            ]
        );
        assert!(rx.try_recv().unwrap().attributes.is_empty());
        assert!(rx.try_recv().unwrap().attributes.is_empty());
    }

    #[test]
    fn full_log_queue_drops_without_blocking() {
        let (tx, mut rx) = mpsc::channel(1);
        let lost = Arc::new(AtomicU64::new(0));
        let logs = Logs {
            tx,
            lost: lost.clone(),
        };
        tracing::subscriber::with_default(tracing_subscriber::registry().with(logs), || {
            for _ in 0..10 {
                tracing::warn!("runner heartbeat failed");
            }
        });
        assert_eq!(lost.load(Ordering::Relaxed), 9);
        assert_eq!(rx.try_recv().unwrap().text, "runner heartbeat failed");
    }
}
