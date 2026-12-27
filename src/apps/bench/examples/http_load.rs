//! Open-loop HTTP creates against the in-memory API backend.
#[path = "support/create_load.rs"]
pub mod create_load;
use cp_api::{ApiError, Backend, Create, Exec, HttpServer, Identity, Limits};
use cp_common::{error::Kind, telemetry::Stage};
use cp_contracts::samples;
use cp_http::Client;
use create_load::{LOCAL, Mode, Outcome, Plan, Probe, established, measure};
use serde_json::{Value, json};
use std::{
    error::Error as _,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::Relaxed},
    },
    time::Duration,
};

const HTTP_LIMIT: usize = 256;

#[derive(Clone, Default)]
struct Echo(Arc<AtomicUsize>);

impl Backend for Echo {
    const SYNC_EXEC: bool = true;
    async fn authenticate(&self, token: String) -> Result<Identity, ApiError> {
        if token != "loopback-probe" {
            return Err(ApiError::new(401, "unauthorized"));
        }
        Ok(Identity {
            permissions: Default::default(),
            org_id: samples::ORG.into(),
            caller_id: "probe".into(),
        })
    }
    async fn create(&self, who: Identity, request: Create) -> Result<Value, ApiError> {
        if who.org_id != samples::ORG
            || request.operation_id.is_empty()
            || request.request_hash.is_empty()
            || request.body["image"] != "alpine"
        {
            return Err(ApiError::new(400, "unexpected_request"));
        }
        self.0.fetch_add(1, Relaxed);
        Ok(json!({
            "box_id": request.body["labels"]["probe"],
            "status": "running",
            "created_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-01T00:00:00Z",
            "image": "alpine",
            "cpus": 1,
            "memory_mib": 512,
            "labels": request.body["labels"]
        }))
    }
    async fn exec(&self, _: Identity, _: String, _: Exec) -> Result<Value, ApiError> {
        Err(ApiError::new(404, "unsupported"))
    }
    async fn lifecycle(
        &self,
        _: Identity,
        _: String,
        _: cp_api::Lifecycle,
    ) -> Result<Value, ApiError> {
        Err(ApiError::new(404, "unsupported"))
    }
}

async fn post(client: Client, n: usize) -> Outcome {
    let id = format!("{n:012x}");
    let payload = json!({"image":"alpine","cpus":1,"memory_mib":512,"labels":{"probe":id}});
    let response = client
        .send(
            reqwest::Method::POST,
            &["v1", "boxes"],
            &[],
            Some((payload.to_string().into(), "application/json")),
            Stage::Http,
        )
        .await;
    let response = match response {
        Ok(r) => r,
        Err(e)
            if e.kind() == Kind::Rejected
                || e.source()
                    .and_then(|s| s.downcast_ref::<reqwest::Error>())
                    .and_then(reqwest::Error::status)
                    == Some(reqwest::StatusCode::TOO_MANY_REQUESTS) =>
        {
            return Outcome::Rejected;
        }
        Err(_) => return Outcome::Failed,
    };
    if response.status() != 201
        || response
            .header("x-request-id")
            .and_then(|s| uuid::Uuid::parse_str(s).ok())
            .is_none()
    {
        return Outcome::Failed;
    }
    match response.json::<Value>().await {
        Ok(v)
            if v["box_id"] == id
                && v["labels"]["probe"] == id
                && v["status"] == "running"
                && v["image"] == "alpine"
                && v["cpus"] == 1
                && v["memory_mib"] == 512 =>
        {
            Outcome::Success
        }
        _ => Outcome::Failed,
    }
}

async fn http(plan: Plan) -> Probe<Value> {
    let backend = Echo::default();
    let server = HttpServer::bind_with_audit(
        LOCAL.into(),
        Limits::default(),
        backend.clone(),
        std::io::sink(),
    )
    .await?;
    let client = Client::authenticated(
        &format!("http://{}", server.addr()),
        cp_http::Config {
            max_in_flight: HTTP_LIMIT,
            request: Duration::from_secs(5),
            ..Default::default()
        },
        Arc::new(|| Ok("loopback-probe".into())),
    )?;
    let mut report = measure(plan, HTTP_LIMIT, |n| post(client.clone(), n)).await;
    report["scope"] = json!(
        "cp_http to cp_api HTTP/1.1 loopback, synthetic auth and in-memory create, no PG, cache or Runner"
    );
    report["backend_creates"] = json!(backend.0.load(Relaxed));
    report["established_http_sockets_after_drain"] = json!(established(server.addr()));
    client.close().await?;
    drop(client);
    server.shutdown().await?;
    Ok(report)
}

#[tokio::main]
async fn main() -> Probe<()> {
    let plan = Plan::from_env(Mode::Http)?;
    let report = http(plan).await?;
    println!("{report}");
    if report["window_target_met"] != true || report["backend_creates"] != plan.total {
        return Err("missed the completion or reconciliation target".into());
    }
    Ok(())
}
