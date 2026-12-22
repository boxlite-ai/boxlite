//! object_load <storage|audit> [items=1000000] [seconds=60] [in_flight=64]
//! Each arrival is one HTTP operation. Only the local recorder is reachable.
//! CP_OFFER_MS sets the arrival schedule length within the observation window.
//! The scheduler runs on the runtime's calling thread, separate from its workers.
#![recursion_limit = "512"]

use bytes::Bytes;
use cp_common::error::{Error, Kind};
use cp_contracts::events::{BusinessEvent, Fact};
use cp_http::{Client as Http, Config};
use cp_pubsub::Message;
use cp_storage::Version;
use http_body_util::{BodyExt, Full};
use hyper::{Method, Request, Response, body::Incoming, server::conn::http1, service::service_fn};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use std::{
    convert::Infallible,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};
use tokio::{net::TcpListener, task::JoinSet};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const OBJECT: &str = "small.bin";
const PROJECT: &str = "cp-local";
const BUCKET: &str = "cp-local-probe";
// Synthetic object contains b"123456789".
const VERSION: Version = Version {
    generation: 7,
    crc32c: 0xe3069283,
};
const META: &[u8] = br#"{"generation":"7","crc32c":"4waSgw=="}"#;

#[derive(Default)]
struct Recorder {
    connections: AtomicUsize,
    requests: AtomicUsize,
    reused: AtomicUsize,
    valid: AtomicUsize,
    seen: Vec<AtomicBool>,
}

impl Recorder {
    fn check(&self, parts: &hyper::http::request::Parts, bytes: &[u8]) -> Option<&'static [u8]> {
        if parts.headers.get("authorization")? != "Bearer synthetic" {
            return None;
        }
        if self.seen.is_empty() {
            let valid = parts.method == Method::GET
                && parts.uri.path() == "/storage/v1/b/cp-local-probe/o/small.bin"
                && parts.uri.query() == Some("fields=generation%2Ccrc32c")
                && bytes.is_empty();
            return valid.then_some(META);
        }
        if parts.method != Method::POST || parts.uri.path() != "/v2/entries:write" {
            return None;
        }
        let doc: Value = serde_json::from_slice(bytes).ok()?;
        let entries = doc["entries"].as_array()?;
        if entries.len() != 1
            || doc["partialSuccess"] != false
            || doc["dryRun"] != false
            || doc["logName"] != "projects/cp-local/logs/boxlite-audit"
        {
            return None;
        }
        let entry = &entries[0];
        let data = &entry["jsonPayload"];
        if data["kind"] != "audit"
            || data["action"] != "admission"
            || data["outcome"] != "accepted"
            || data["operation_sha256"].as_str()?.len() != 64
            || data["org_sha256"].as_str()?.len() != 64
        {
            return None;
        }
        let index = entry["insertId"]
            .as_str()?
            .strip_prefix("event-")?
            .parse::<usize>()
            .ok()?
            .checked_sub(1)?;
        if self.seen.get(index)?.swap(true, Relaxed) {
            return None;
        }
        Some(b"{}")
    }

    async fn serve(self: Arc<Self>, socket: TcpListener) {
        while let Ok((stream, _)) = socket.accept().await {
            self.connections.fetch_add(1, Relaxed);
            let _ = stream.set_nodelay(true);
            let recorder = self.clone();
            let reused = AtomicBool::new(false);
            tokio::spawn(async move {
                let service = service_fn(move |request: Request<Incoming>| {
                    recorder.requests.fetch_add(1, Relaxed);
                    if reused.swap(true, Relaxed) {
                        recorder.reused.fetch_add(1, Relaxed);
                    }
                    let recorder = recorder.clone();
                    async move {
                        let (parts, body) = request.into_parts();
                        let checked = body
                            .collect()
                            .await
                            .ok()
                            .and_then(|b| recorder.check(&parts, &b.to_bytes()));
                        let status = if checked.is_some() {
                            recorder.valid.fetch_add(1, Relaxed);
                            200
                        } else {
                            400
                        };
                        Ok::<_, Infallible>(
                            Response::builder()
                                .status(status)
                                .body(Full::new(Bytes::from_static(checked.unwrap_or(b"invalid"))))
                                .unwrap(),
                        )
                    }
                });
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
        }
    }
}

enum Client {
    Storage(cp_storage::Client),
    Audit(cp_audit::Client),
}

impl Client {
    async fn send(&self, index: usize) -> std::result::Result<(), Error> {
        match self {
            Self::Storage(client) => {
                if client.head(OBJECT).await? != VERSION {
                    return Err(Error::new(Kind::Permanent, "object metadata mismatch"));
                }
                Ok(())
            }
            Self::Audit(client) => {
                let event = BusinessEvent {
                    version: 1,
                    event_id: format!("event-{}", index + 1),
                    org_id: format!("org-{}", index % 1000),
                    operation_id: format!("op-{}", index + 1),
                    occurred_at_ms: 1_785_542_400_000 + index as u64,
                    fact: Fact::Audit {
                        action: "admission".into(),
                        outcome: "accepted".into(),
                    },
                };
                let data = serde_json::to_vec(&event)
                    .map_err(|_| Error::new(Kind::Permanent, "audit encoding"))?;
                client
                    .write(&Message {
                        event_id: event.event_id,
                        data,
                    })
                    .await
            }
        }
    }
    async fn close(&self) -> std::result::Result<(), Error> {
        match self {
            Self::Storage(client) => client.close().await,
            Self::Audit(client) => client.close().await,
        }
    }
}

struct Finished {
    scheduled: Instant,
    finished: Instant,
    result: std::result::Result<(), Error>,
}

#[derive(Default)]
struct Counts {
    completed: usize,
    failed: usize,
    rejected: usize,
}

impl Counts {
    fn total(&self) -> usize {
        self.completed + self.failed + self.rejected
    }
}

fn offer_length(window: Duration, value: Option<&str>) -> Result<Duration> {
    let Some(ms) = value else {
        return Ok(window);
    };
    let offer = Duration::from_millis(ms.parse()?);
    if offer.is_zero() || offer > window {
        return Err("CP_OFFER_MS must be positive and fit in the observation window".into());
    }
    Ok(offer)
}

fn record(
    item: Finished,
    end: Instant,
    window: &mut Counts,
    after: &mut Counts,
    latency: &mut Vec<u64>,
) {
    let counts = if item.finished <= end { window } else { after };
    match item.result {
        Ok(()) => {
            counts.completed += 1;
            latency.push((item.finished - item.scheduled).as_micros() as u64);
        }
        Err(error) if error.kind() == Kind::Rejected => counts.rejected += 1,
        Err(_) => counts.failed += 1,
    }
}

fn percentiles(mut values: Vec<u64>) -> Value {
    values.sort_unstable();
    let p = |q: usize| {
        values
            .get((values.len() * q).div_ceil(100).saturating_sub(1))
            .copied()
    };
    json!({"p50":p(50),"p95":p(95),"p99":p(99)})
}

fn wait_until(due: Instant) {
    // Linux timers can wake late. Preserve sub-millisecond arrival spacing
    // without sleeping on or blocking any Tokio worker thread.
    let remaining = due.saturating_duration_since(Instant::now());
    if remaining > Duration::from_micros(100) {
        std::thread::sleep(remaining - Duration::from_micros(80));
    }
    while Instant::now() < due {
        std::hint::spin_loop();
    }
}

#[tokio::main(flavor = "multi_thread")]
async fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let mode = args.next().ok_or("expected storage or audit")?;
    let items: usize = args.next().unwrap_or_else(|| "1000000".into()).parse()?;
    let seconds: u64 = args.next().unwrap_or_else(|| "60".into()).parse()?;
    let limit: usize = args.next().unwrap_or_else(|| "64".into()).parse()?;
    if !(1..=10_000_000).contains(&items)
        || !(1..=3600).contains(&seconds)
        || !(1..=4096).contains(&limit)
        || args.next().is_some()
    {
        return Err("expected 1..10M items, 1..3600 seconds, 1..4096 in flight".into());
    }
    let period = Duration::from_secs(seconds);
    let configured = match std::env::var("CP_OFFER_MS") {
        Ok(ms) => Some(ms),
        Err(std::env::VarError::NotPresent) => None,
        Err(error) => return Err(error.into()),
    };
    let offer = offer_length(period, configured.as_deref())?;
    let socket = TcpListener::bind("127.0.0.1:0").await?;
    let http = Http::authenticated(
        &format!("http://{}", socket.local_addr()?),
        Config {
            max_in_flight: limit,
            ..Default::default()
        },
        Arc::new(|| Ok("synthetic".into())),
    )?;
    let client = Arc::new(match mode.as_str() {
        "storage" => Client::Storage(cp_storage::Client::new(http, BUCKET)?),
        "audit" => Client::Audit(cp_audit::Client::new(http, PROJECT)?),
        _ => return Err("expected storage or audit".into()),
    });
    let recorder = Arc::new(Recorder {
        seen: if mode == "audit" {
            (0..items).map(|_| AtomicBool::new(false)).collect()
        } else {
            vec![]
        },
        ..Default::default()
    });
    let server = tokio::spawn(recorder.clone().serve(socket));
    let mut tasks = JoinSet::<Finished>::new();
    let mut window = Counts::default();
    let mut after = Counts::default();
    let mut latency = Vec::with_capacity(items);
    let mut lag = Vec::with_capacity(items);
    let (mut saturated, mut missed, mut peak) = (0usize, 0usize, 0usize);
    let start = Instant::now();
    let end = start + period;
    for i in 0..items {
        let scheduled =
            start + Duration::from_nanos((offer.as_nanos() * i as u128 / items as u128) as u64);
        wait_until(scheduled);
        // A full driver rejects immediately. Completions never set the next due time.
        while let Some(done) = tasks.try_join_next() {
            record(done?, end, &mut window, &mut after, &mut latency);
        }
        let now = Instant::now();
        if now >= end {
            missed = items - i;
            break;
        }
        if tasks.len() >= limit {
            saturated += 1;
            continue;
        }
        lag.push((now - scheduled).as_micros() as u64);
        let client = client.clone();
        tasks.spawn(async move {
            let result = client.send(i).await;
            Finished {
                scheduled,
                finished: Instant::now(),
                result,
            }
        });
        peak = peak.max(tasks.len());
    }
    while let Some(done) = tasks.join_next().await {
        record(done?, end, &mut window, &mut after, &mut latency);
    }
    let closed = client.close().await.is_ok();
    let drain = Instant::now().saturating_duration_since(end);
    tokio::time::sleep_until(end.into()).await;
    server.abort();
    let issued = lag.len();
    let completed = window.completed + after.completed;
    let failed = window.failed + after.failed;
    let rejected = window.rejected + after.rejected;
    let requests = recorder.requests.load(Relaxed);
    let valid = recorder.valid.load(Relaxed);
    let conserved = issued + saturated + missed == items
        && issued == window.total() + after.total()
        && completed == latency.len();
    let passed = conserved && completed == items && valid == items && requests == items && closed;
    let met_window = passed && window.completed == items;
    let report = json!({
        "scope":"loopback","mode":mode,"planned":items,"window_seconds":seconds,"batch":1,
        "offer_ms":offer.as_millis(),"counts_conserved":conserved,
        "concurrency":limit,"peak_outstanding":peak,"issued":issued,
        "unsent":saturated+missed,"scheduler_rejected":saturated,"missed_deadline":missed,
        "client_rejected":rejected,"rejected_total":saturated+rejected,"failed":failed,
        "completed":completed,"completed_in_window":window.completed,
        "failed_in_window":window.failed,"client_rejected_in_window":window.rejected,
        "backlog_at_deadline":after.total(),
        "completed_after_deadline":after.completed,"failed_after_deadline":after.failed,
        "client_rejected_after_deadline":after.rejected,"drain_s":drain.as_secs_f64(),
        "window_items_per_second":window.completed as f64/seconds as f64,
        "scheduled_to_completion_us":percentiles(latency),"launch_lag_us":percentiles(lag),
        "accepted_connections":recorder.connections.load(Relaxed),"wire_http_requests":requests,
        "valid_requests":valid,"reused_http_requests":recorder.reused.load(Relaxed),
        "closed":closed,"all_confirmed_after_drain":passed,"met_window":met_window
    });
    println!("{report}");
    if !met_window {
        return Err("synthetic requests failed validation or missed the deadline".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offering_faster_keeps_the_original_deadline() {
        let window = Duration::from_secs(60);
        assert_eq!(offer_length(window, None).unwrap(), window);
        assert_eq!(
            offer_length(window, Some("59000")).unwrap(),
            Duration::from_secs(59)
        );
        for bad in ["0", "60001", "n/a"] {
            assert!(offer_length(window, Some(bad)).is_err());
        }
    }

    #[test]
    fn window_and_drain_count_every_attempt_once() {
        let start = Instant::now();
        let end = start + Duration::from_secs(1);
        let mut window = Counts::default();
        let mut after = Counts::default();
        let mut latency = Vec::new();
        for (finished, result) in [
            (end, Ok(())),
            (end, Err(Error::new(Kind::Rejected, "busy"))),
            (end + Duration::from_micros(1), Ok(())),
            (
                end + Duration::from_secs(1),
                Err(Error::new(Kind::UnknownWrite, "late")),
            ),
        ] {
            let item = Finished {
                scheduled: start,
                finished,
                result,
            };
            record(item, end, &mut window, &mut after, &mut latency);
        }
        assert_eq!((window.completed, window.rejected), (1, 1));
        assert_eq!((after.completed, after.failed), (1, 1));
        assert_eq!(window.total() + after.total(), 4);
        assert_eq!(
            percentiles(latency),
            json!({"p50":1000000,"p95":1000001,"p99":1000001})
        );
    }

    #[test]
    fn audit_recorder_rejects_duplicate_insert_ids() {
        let recorder = Recorder {
            seen: vec![AtomicBool::new(false)],
            ..Default::default()
        };
        let (parts, _) = Request::post("/v2/entries:write")
            .header("authorization", "Bearer synthetic")
            .body(())
            .unwrap()
            .into_parts();
        let body = json!({
            "logName":"projects/cp-local/logs/boxlite-audit", "partialSuccess":false,"dryRun":false,
            "entries":[{"insertId":"event-1","jsonPayload":{
                "kind":"audit","action":"admission","outcome":"accepted",
                "operation_sha256":"a".repeat(64),"org_sha256":"b".repeat(64)
            }}]
        })
        .to_string();
        assert!(recorder.check(&parts, body.as_bytes()).is_some());
        assert!(recorder.check(&parts, body.as_bytes()).is_none());
    }
}
