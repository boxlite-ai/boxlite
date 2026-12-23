//! API request audit is separate from sampled operational telemetry.
use serde_json::json;
use std::{
    io::{self, Write},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
};
use tokio::sync::oneshot;
use uuid::Uuid;

/// Only categorical actions and identifiers can enter the audit stream.
/// Never pass headers, paths, command arguments or response bodies.
pub(crate) struct RequestAudit {
    pub id: Uuid,
    pub action: &'static str,
    pub org_id: Option<String>,
    pub operation_id: Option<String>,
    pub box_id: Option<String>,
}

impl RequestAudit {
    pub fn new() -> Self {
        Self {
            id: Uuid::new_v4(),
            action: "admission",
            org_id: None,
            operation_id: None,
            box_id: None,
        }
    }

    fn line(&self, status: u16) -> String {
        // A timeout cannot establish what happened on the Runner.
        let outcome = match status {
            401 | 403 => "denied",
            408 | 500..=599 => "unknown",
            400..=499 => "rejected",
            _ => "accepted",
        };
        let mut record = json!({
            "kind":"request_audit", "event_id":self.id.to_string(),
            "occurred_at_ms":chrono::Utc::now().timestamp_millis(),
            "action":self.action, "http_status":status, "outcome":outcome,
            "org_id":self.org_id, "operation_id":self.operation_id, "box_id":self.box_id,
        })
        .to_string();
        record.push('\n');
        record
    }
}

#[derive(Default, Debug)]
pub struct AuditStats {
    pub dropped: AtomicU64,
    pub write_errors: AtomicU64,
}

#[derive(Clone)]
pub(crate) struct Audit {
    tx: mpsc::SyncSender<String>,
    pub stats: Arc<AuditStats>,
}

impl Audit {
    pub fn start(
        mut output: impl Write + Send + 'static,
    ) -> io::Result<(Self, oneshot::Receiver<()>)> {
        let (tx, rx) = mpsc::sync_channel::<String>(1024);
        let (done, drained) = oneshot::channel();
        let stats = Arc::new(AuditStats::default());
        let worker = stats.clone();
        std::thread::Builder::new()
            .name("api-audit".into())
            .spawn(move || {
                for line in rx {
                    if output
                        .write_all(line.as_bytes())
                        .and_then(|_| output.flush())
                        .is_err()
                    {
                        worker.write_errors.fetch_add(1, Ordering::Relaxed);
                    }
                }
                let _ = done.send(());
            })?;
        Ok((Self { tx, stats }, drained))
    }

    pub fn record(&self, request: RequestAudit, status: u16) {
        if self.tx.try_send(request.line(status)).is_err() {
            self.stats.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_queue_never_blocks_requests() {
        let (tx, _rx) = mpsc::sync_channel(1);
        let audit = Audit {
            tx,
            stats: Arc::default(),
        };
        audit.record(RequestAudit::new(), 403);
        audit.record(RequestAudit::new(), 504);
        assert_eq!(audit.stats.dropped.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn write_failure_is_counted_and_shutdown_drains_the_queue() {
        let (audit, drained) = Audit::start(&mut [] as &'static mut [u8]).unwrap();
        let stats = audit.stats.clone();
        audit.record(RequestAudit::new(), 201);
        drop(audit);
        drained.await.unwrap();
        assert_eq!(stats.write_errors.load(Ordering::Relaxed), 1);
    }
}
