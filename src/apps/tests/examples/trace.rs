//! Trace two HTTP requests batched on one tarpc connection to a child Runner.
//! Deliberately omit the PG commit and verify that neither request returns 201.
#[path = "../../crates/common/examples/support/mod.rs"]
mod support;
use cp_api::{ApiError, Backend, Create, Exec, HttpServer, Identity, Limits};
use cp_common::telemetry::{Outcome, Service, Stage, Stats, Telemetry};
use cp_contracts::rpc::{Call, Item, Method, ReservationRef, Resources};
use cp_rpc::{Config, Pool};
use cp_runner::{Runner, Settings};
use serde_json::{Value, json};
use std::{env, io::Write, net::SocketAddr, process::Stdio, time::Duration};
use support::{gather, local_endpoint, sink};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, BufReader},
    process::Command,
    sync::{mpsc, oneshot},
    time::timeout,
};
use uuid::Uuid;

const LOCAL: ([u8; 4], u16) = ([127, 0, 0, 1], 0);
const BUDGET: Duration = Duration::from_secs(15);

async fn child(endpoint: &str) -> support::Result<()> {
    local_endpoint(endpoint)?;
    let (telemetry, export) = Telemetry::init(Service::Runner, endpoint, 0, 32)?;
    let temp = tempfile::tempdir()?;
    let runner = Runner::open(
        temp.path().join("journal.db"),
        Settings {
            telemetry: Some(telemetry.clone()),
            ..Settings::default()
        },
    )
    .await?;
    let server = runner.serve(LOCAL.into()).await?;
    println!("{}", server.addr());
    std::io::stdout().flush()?;
    // The parent closes the pipe only after both terminal results arrive.
    let _ = tokio::io::stdin().read(&mut [0]).await?;
    server.shutdown().await?;
    runner.shutdown().await;
    export.shutdown(BUDGET).await?;
    assert_eq!(telemetry.stats(), Stats::default());
    drop(runner);
    temp.close()?;
    Ok(())
}

#[derive(Clone)]
struct Probe {
    telemetry: Telemetry,
    submit: mpsc::Sender<(Item, oneshot::Sender<()>)>,
    bearer: String,
}

const UNAVAILABLE: ApiError = ApiError::new(503, "unavailable");

impl Backend for Probe {
    const SYNC_EXEC: bool = true;
    async fn authenticate(&self, token: String) -> Result<Identity, ApiError> {
        if token != self.bearer {
            return Err(ApiError::new(401, "unauthorized"));
        }
        Ok(Identity {
            permissions: Default::default(),
            org_id: "org".into(),
            caller_id: "probe".into(),
        })
    }
    async fn create(&self, who: Identity, req: Create) -> Result<Value, ApiError> {
        let http = self.telemetry.start(Stage::Http, Some(&req.traceparent));
        let rpc = self.telemetry.start(Stage::Rpc, Some(&http.traceparent()));
        let amount = Resources {
            cpu_milli: 1000,
            memory_mib: 128,
            disk_bytes: 1024,
        };
        let item = Item {
            reservation: Some(ReservationRef {
                org_id: who.org_id,
                box_id: format!("box-{}", req.operation_id),
                hold_id: format!("hold-{}", req.operation_id),
                operation_id: req.operation_id,
                attempt_no: 1,
                region_id: "us-east5".into(),
                runner_id: "r7".into(),
                host_epoch: 1,
                ledger_epoch: 1,
                stream_epoch: 1,
                policy_version: 1,
                requested: Some(amount),
                startup_estimate: Some(amount),
            }),
            control_rev: 1,
            required_caps: vec!["isolation".into()],
            request_hash: req.request_hash,
            traceparent: rpc.traceparent(),
            ..Default::default()
        };
        let (tx, rx) = oneshot::channel();
        self.submit.try_send((item, tx)).map_err(|_| UNAVAILABLE)?;
        rx.await.map_err(|_| UNAVAILABLE)?;
        rpc.finish(Outcome::Ok);
        // A simulated commit failure keeps this probe independent of the PG group.
        http.finish(Outcome::Error);
        Err(ApiError::new(422, "idempotency_outcome_unknown"))
    }
    async fn exec(&self, _: Identity, _: String, _: Exec) -> Result<Value, ApiError> {
        Err(UNAVAILABLE)
    }
    async fn lifecycle(
        &self,
        _: Identity,
        _: String,
        _: cp_api::Lifecycle,
    ) -> Result<Value, ApiError> {
        Err(UNAVAILABLE)
    }
}

async fn verify(mut rx: mpsc::Receiver<Value>, headers: &[String]) {
    let (mut logs, mut spans) = (vec![], vec![]);
    while let Some(payload) = rx.recv().await {
        assert!(!payload.to_string().contains("tenant-secret"));
        gather(&payload, "logRecords", &mut logs);
        gather(&payload, "spans", &mut spans);
        if headers.iter().all(|header| {
            let trace = &header[3..35];
            let mut parent = &header[36..52];
            // Admission, startup and read-only reconciliation are sibling
            // operations on this item's RPC context, even inside a shared batch.
            for name in [
                "cp.http.duration",
                "cp.rpc.duration",
                "cp.accept.duration",
                "cp.start.duration",
                "cp.replay.duration",
            ] {
                let Some(span) = spans.iter().find(|s| {
                    s["traceId"] == trace && s["name"] == name && s["parentSpanId"] == parent
                }) else {
                    return false;
                };
                let id = span["spanId"].as_str().unwrap();
                if !logs
                    .iter()
                    .any(|l| l["spanId"] == id && l["traceId"] == trace)
                {
                    return false;
                }
                if matches!(name, "cp.http.duration" | "cp.rpc.duration") {
                    parent = id;
                } else {
                    assert_eq!(span["status"]["code"], 1);
                }
            }
            true
        }) {
            println!("verified 2 independent HTTP → tarpc → SQLite Runner traces in one batch");
            return;
        }
    }
    panic!("missing OTLP evidence")
}

async fn run() -> support::Result<()> {
    let (endpoint, rx, receiver) = sink().await?;
    let mut process = Command::new(env::current_exe()?)
        .kill_on_drop(true)
        .arg(&endpoint)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut line = String::new();
    BufReader::new(process.stdout.take().unwrap())
        .read_line(&mut line)
        .await?;
    let addr: SocketAddr = line.trim().parse()?;
    assert!(addr.ip().is_loopback());
    let pool = Pool::new(Config::default())?;
    let link = pool.connection(addr).await?;
    let (telemetry, export) = Telemetry::init(Service::Api, &endpoint, 0, 32)?;
    let (submit, mut pending) = mpsc::channel(2);
    let bearer = Uuid::new_v4().to_string();
    let server = HttpServer::bind_with_otlp(
        LOCAL.into(),
        Limits::default(),
        Probe {
            telemetry: telemetry.clone(),
            submit,
            bearer: bearer.clone(),
        },
        &endpoint,
    )
    .await?;
    let client = reqwest::Client::builder().no_proxy().build()?;
    let mut headers = vec![];
    let mut requests = vec![];
    for _ in 0..2 {
        let header = format!("00-{}-0000000000001234-01", Uuid::new_v4().simple());
        let request = client
            .post(format!("http://{}/v1/boxes", server.addr()))
            .bearer_auth(&bearer)
            .header("traceparent", &header)
            .json(&json!({"image":"alpine","labels":{"account":"tenant-secret"}}));
        requests.push(tokio::spawn(request.send()));
        headers.push(header);
    }
    let (a, reply_a) = pending.recv().await.ok_or("missing request")?;
    let (b, reply_b) = pending.recv().await.ok_or("missing request")?;
    let contexts = [a.traceparent.clone(), b.traceparent.clone()];
    let items = vec![a, b];
    let batches = link.create(items.clone(), None).await?;
    assert_eq!(batches.len(), 2);
    for (events, context) in batches.iter().zip(contexts) {
        assert_eq!(
            events.iter().map(|e| e.status.as_str()).collect::<Vec<_>>(),
            ["ACK", "STARTED"]
        );
        assert!(events.iter().all(|e| e.traceparent == context));
    }
    let replay = link
        .call(Call {
            method: Method::GetResults as i32,
            items,
            ..Default::default()
        })
        .await?;
    assert_eq!(replay.events.len(), batches.len());
    for (result, original) in replay.events.iter().zip(&batches) {
        assert_eq!(result.result_bytes, original[1].result_bytes);
    }
    reply_a.send(()).unwrap();
    reply_b.send(()).unwrap();
    for response in requests {
        assert_eq!(response.await??.status(), 422);
    }
    server.shutdown().await?;
    pool.close().await;
    drop(process.stdin.take());
    assert!(process.wait().await?.success());
    export.shutdown(BUDGET).await?;
    assert_eq!(telemetry.stats(), Stats::default());
    verify(rx, &headers).await;
    receiver.abort();
    Ok(())
}

#[tokio::main]
async fn main() -> support::Result<()> {
    if let Some(endpoint) = env::args().nth(1) {
        return child(&endpoint).await;
    }
    timeout(BUDGET, run()).await?
}
