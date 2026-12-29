//! API request audit is separate from sampled operational telemetry.
use serde_json::{Value, json};
use std::time::Duration;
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
pub struct RequestAudit {
    pub id: Uuid,
    pub action: &'static str,
    pub org_id: Option<String>,
    pub operation_id: Option<String>,
    pub box_id: Option<String>,
    pub execution: Option<ExecutionAudit>,
}

#[derive(Default)]
pub struct ExecutionAudit {
    pub(crate) stage: &'static str,
    pub(crate) elapsed_ms: u64,
    pub(crate) bytes: usize,
    pub(crate) trace_id: Option<String>,
    pub(crate) error_code: Option<&'static str>,
    pub(crate) response_write: Option<&'static str>,
}

impl RequestAudit {
    pub(crate) fn new() -> Self {
        Self {
            id: Uuid::new_v4(),
            action: "admission",
            org_id: None,
            operation_id: None,
            box_id: None,
            execution: None,
        }
    }

    fn fields(&self, status: u16, timestamp_ms: i64, trace_id: Option<&str>) -> Value {
        // A timeout cannot establish what happened on the Runner.
        let outcome = match status {
            401 | 403 => "denied",
            408 | 500..=599 => "unknown",
            400..=499 => "rejected",
            _ => "accepted",
        };
        let mut fields = json!({
            "kind":"request_audit", "event_id":self.id.to_string(),
            "occurred_at_ms":timestamp_ms,
            "action":self.action, "http_status":status, "outcome":outcome,
            "org_id":self.org_id, "operation_id":self.operation_id, "box_id":self.box_id,
        });
        if let Some(id) = trace_id {
            fields["trace_id"] = id.into();
        }
        if let Some(exec) = &self.execution {
            fields["exec_stage"] = exec.stage.into();
            fields["elapsed_ms"] = exec.elapsed_ms.into();
            fields["output_bytes"] = exec.bytes.into();
            if let Some(id) = &exec.trace_id {
                fields["trace_id"] = id.as_str().into();
            }
            if let Some(code) = exec.error_code {
                fields["error_code"] = code.into();
            }
            if let Some(write) = exec.response_write {
                fields["response_write"] = write.into();
            }
        }
        fields
    }

    fn line(&self, status: u16, trace_id: Option<&str>) -> String {
        format!(
            "{}\n",
            self.fields(status, chrono::Utc::now().timestamp_millis(), trace_id)
        )
    }

    fn log(&self, status: u16, timestamp_ms: i64, trace_id: Option<&str>) -> Value {
        let fields = self.fields(status, timestamp_ms, trace_id);
        let attributes: Vec<_> = fields
            .as_object()
            .unwrap()
            .iter()
            .filter(|(_, v)| !v.is_null())
            .map(|(key, v)| {
                let value = if let Some(s) = v.as_str() {
                    json!({"stringValue":s})
                } else {
                    json!({"intValue":v.to_string()})
                };
                json!({"key":key, "value":value})
            })
            .collect();
        let mut log = json!({"timeUnixNano":format!("{}000000",fields["occurred_at_ms"]),
            "severityNumber":9, "body":{"stringValue":"cp.audit.request"}, "attributes":attributes});
        if let Some(id) = trace_id {
            log["traceId"] = id.into();
        }
        log
    }
}

#[derive(Default, Debug)]
pub struct AuditStats {
    pub dropped: AtomicU64,
    pub write_errors: AtomicU64,
}

#[derive(Clone)]
pub struct Audit {
    tx: Destination,
    pub stats: Arc<AuditStats>,
}

#[derive(Clone)]
enum Destination {
    Capture(mpsc::SyncSender<String>),
    Otlp(tokio::sync::mpsc::Sender<AuditRecord>),
}

struct AuditRecord {
    request: RequestAudit,
    status: u16,
    timestamp_ms: i64,
    trace_id: Option<String>,
}

impl Audit {
    /// Queue audit independently of span sampling. There is one OTLP logs pipeline.
    pub fn otlp(endpoint: &str) -> io::Result<(Self, oneshot::Receiver<()>)> {
        let (mut url, http) =
            cp_common::telemetry::otlp_client(endpoint).map_err(io::Error::other)?;
        url.path_segments_mut()
            .map_err(|_| io::ErrorKind::InvalidInput)?
            .pop_if_empty()
            .extend(["v1", "logs"]);
        let (tx, mut rx) = tokio::sync::mpsc::channel::<AuditRecord>(8192);
        let stats = Arc::new(AuditStats::default());
        let worker = stats.clone();
        let (done, drained) = oneshot::channel();
        tokio::spawn(async move {
            let mut batch = Vec::with_capacity(256);
            while rx.recv_many(&mut batch, 256).await != 0 {
                let deadline = tokio::time::Instant::now() + Duration::from_millis(5);
                while batch.len() < 256 {
                    let remaining = 256 - batch.len();
                    if !matches!(
                        tokio::time::timeout_at(deadline, rx.recv_many(&mut batch, remaining))
                            .await,
                        Ok(1..)
                    ) {
                        break;
                    }
                }
                let records: Vec<_> = batch
                    .drain(..)
                    .map(|r| {
                        r.request
                            .log(r.status, r.timestamp_ms, r.trace_id.as_deref())
                    })
                    .collect();
                let body = json!({"resourceLogs":[{
                    "resource":{"attributes":[{"key":"service.name","value":{"stringValue":"cp-api"}}]},
                    "scopeLogs":[{"scope":{"name":"cp.audit"},"logRecords":records}]
                }]});
                if !send(&http, &url, &body).await {
                    worker
                        .write_errors
                        .fetch_add(records.len() as u64, Ordering::Relaxed);
                }
            }
            let _ = done.send(());
        });
        Ok((
            Self {
                tx: Destination::Otlp(tx),
                stats,
            },
            drained,
        ))
    }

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
        Ok((
            Self {
                tx: Destination::Capture(tx),
                stats,
            },
            drained,
        ))
    }

    pub fn record(&self, request: RequestAudit, status: u16) {
        self.record_with_trace(request, status, None);
    }

    pub(crate) fn record_with_trace(
        &self,
        request: RequestAudit,
        status: u16,
        trace_id: Option<String>,
    ) {
        let dropped = match &self.tx {
            Destination::Capture(tx) => tx
                .try_send(request.line(status, trace_id.as_deref()))
                .is_err(),
            Destination::Otlp(tx) => tx
                .try_send(AuditRecord {
                    request,
                    status,
                    timestamp_ms: chrono::Utc::now().timestamp_millis(),
                    trace_id,
                })
                .is_err(),
        };
        if dropped {
            self.stats.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

// Preserve the same event IDs and timestamps on ambiguous network failures.
// Never resend a partially accepted OTLP batch.
async fn send(http: &reqwest::Client, url: &reqwest::Url, body: &Value) -> bool {
    for attempt in 0..3 {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_millis(50 * attempt)).await;
        }
        match http.post(url.clone()).json(body).send().await {
            Ok(response) if response.status().is_success() => {
                let Ok(value) = response.json::<Value>().await else {
                    return false;
                };
                return value.is_object()
                    && value
                        .pointer("/partialSuccess/rejectedLogRecords")
                        .is_none_or(|n| n == "0" || n == 0);
            }
            Ok(response) if !matches!(response.status().as_u16(), 429 | 502 | 503 | 504) => {
                return false;
            }
            _ => {}
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_queue_never_blocks_requests() {
        let (tx, _rx) = mpsc::sync_channel(1);
        let audit = Audit {
            tx: Destination::Capture(tx),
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
