//! Local-only test credentials and deterministic admission inputs. No cloud fallback.
use boxlite_rest::{BoxCommand, BoxOptions, BoxliteRestOptions, BoxliteRuntime};
use cp_api::{
    ApiError, Backend, Create, Exec, HttpServer, Identity,
    backend::{Dispatch, admission},
};
use cp_contracts::{
    redis::{Fields, HashRecord, Key},
    rpc::*,
    samples::{State, host, unit},
};
use cp_database::Database;
use cp_rpc::{Pool, Server};
use cp_runner::{Runner, Settings};
use cp_valkey::{Effect, Valkey};
use serde_json::{Value, json};
use std::{
    io,
    net::SocketAddr,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::Mutex;
use uuid::Uuid;
type Test<T = ()> = Result<T, Box<dyn std::error::Error>>;
const LOCAL: SocketAddr = SocketAddr::V4(std::net::SocketAddrV4::new(
    std::net::Ipv4Addr::LOCALHOST,
    0,
));

#[derive(Clone)]
struct Local {
    dispatch: Dispatch,
    failed: Arc<Mutex<Option<Item>>>,
    org: String,
}
fn id() -> String {
    Uuid::new_v4().to_string()
}
fn response(box_id: &str, status: &str) -> Value {
    json!({"box_id":box_id,"status":status,"created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-01T00:00:00Z","image":"alpine","cpus":1,"memory_mib":512,"labels":{}})
}
impl Local {
    fn order(&self, op: String, hash: String) -> Item {
        let r = ReservationRef {
            org_id: self.org.clone(),
            operation_id: op,
            attempt_no: 1,
            box_id: Uuid::new_v4().simple().to_string()[..12].into(),
            hold_id: id(),
            region_id: "us-east5".into(),
            runner_id: self.dispatch.host.runner_id.clone(),
            host_epoch: 1,
            stream_epoch: 1,
            ledger_epoch: 1,
            policy_version: 1,
            requested: Some(unit()),
            startup_estimate: Some(unit()),
        };
        Item {
            reservation: Some(r),
            control_rev: 1,
            request_hash: hash,
            required_caps: vec!["isolation".into()],
            ..Default::default()
        }
    }
}
impl Backend for Local {
    async fn authenticate(&self, token: String) -> Result<Identity, ApiError> {
        if token != "local-test" {
            return Err(ApiError::new(401, "unauthorized"));
        }
        Ok(Identity {
            org_id: self.org.clone(),
            caller_id: "example".into(),
        })
    }
    async fn create(&self, _: Identity, req: Create) -> Result<Value, ApiError> {
        let mut item = self.order(req.operation_id, req.request_hash);
        item.traceparent = req.traceparent;
        item.payload = if req.body["image"] == "fail" {
            b"fail".to_vec()
        } else {
            req.body.to_string().into_bytes()
        };
        let body = response(&item.reservation.as_ref().unwrap().box_id, "running");
        if item.payload == b"fail" {
            *self.failed.lock().await = Some(item.clone());
        }
        self.dispatch.create(&item, req.keyed, &body).await
    }
    async fn exec(&self, who: Identity, box_id: String, req: Exec) -> Result<Value, ApiError> {
        let output = self
            .dispatch
            .operate(
                &who.org_id,
                &box_id,
                Method::Exec,
                Some(id()),
                req.body["command"].as_str().unwrap().as_bytes().to_vec(),
                req.traceparent,
            )
            .await?;
        Ok(
            json!({"stdout":String::from_utf8_lossy(&output.payload),"stderr":"","exit_code":0,"stdout_truncated":false,"stderr_truncated":false}),
        )
    }
    async fn stop(&self, who: Identity, box_id: String) -> Result<Value, ApiError> {
        self.dispatch
            .operate(
                &who.org_id,
                &box_id,
                Method::Stop,
                None,
                vec![],
                String::new(),
            )
            .await?;
        Ok(response(&box_id, "stopped"))
    }
}

fn endpoint(name: &str, scheme: &str) -> Test<String> {
    let raw = std::env::var(name)?;
    let url = url::Url::parse(&raw)?;
    assert_eq!(url.scheme(), scheme);
    assert_eq!(url.host_str(), Some("127.0.0.1"));
    assert!(url.port().is_some() && url.query().is_none());
    Ok(raw)
}
async fn put(v: &Valkey, k: Key<'_>, fields: Fields) -> Test {
    let values = v
        .pipeline(
            vec![redis::cmd("HSET").arg(k.name("local")?).arg(fields).clone()],
            Effect::Write,
        )
        .await?;
    values.into_iter().next().unwrap().extract_error()?;
    Ok(())
}
async fn number(v: &Valkey, k: Key<'_>, field: &str) -> Test<u64> {
    let values = v
        .pipeline(
            vec![redis::cmd("HGET").arg(k.name("local")?).arg(field).clone()],
            Effect::Read,
        )
        .await?;
    Ok(redis::from_redis_value(&values[0])?)
}
#[tokio::test]
#[ignore = "needs cp-local-up"]
async fn sdk_to_durable_runner_and_primary() -> Test {
    let db = Database::connect(
        &endpoint("CP_DATABASE_URL", "postgres")?,
        &Default::default(),
    )
    .await?;
    let cache =
        Arc::new(Valkey::connect(&endpoint("CP_VALKEY_URL", "redis")?, &Default::default()).await?);
    let org = id();
    let runner_id = id();
    let tmp = tempfile::tempdir()?;
    let (mut info, mut snapshot, mut ledger) =
        host(chrono::Utc::now().timestamp_millis() as u64, State::Ready);
    info.runner_id = runner_id.clone();
    snapshot.runner_id = runner_id.clone();
    ledger.runner_id = runner_id.clone();
    let receiver = cache.clone();
    let expected = runner_id.clone();
    let sink = Server::bind(LOCAL, Default::default(), move |call| {
        let v = receiver.clone();
        let expected = expected.clone();
        async move {
            let b = call
                .capacity_batch
                .filter(|b| b.runner_id == expected)
                .ok_or(io::ErrorKind::InvalidInput)?;
            let ack = admission::apply(&v, &b).await.map_err(io::Error::other)?;
            Ok(Reply {
                capacity_ack: Some(ack),
                ..Default::default()
            })
        }
    })
    .await?;
    let runner = Runner::open(
        tmp.path().join("orders.sqlite"),
        Settings {
            runner_id: runner_id.clone(),
            report_to: Some(sink.addr()),
            ..Default::default()
        },
    )
    .await?;
    let rpc = runner.serve(LOCAL).await?;
    info.rpc_addr = rpc.addr().to_string();
    put(&cache, Key::Registration(&runner_id), info.fields()?).await?;
    put(&cache, Key::Snapshot(&runner_id), snapshot.fields()?).await?;
    put(&cache, Key::Ledger(&runner_id), ledger.fields()?).await?;
    let quota = Key::Quota("07", &org);
    put(
        &cache,
        quota,
        [
            ("quota_version", "1"),
            ("granted", "8"),
            ("used", "0"),
            ("held", "0"),
        ]
        .map(|(k, v)| (k.into(), v.into()))
        .into(),
    )
    .await?;
    let local = Local {
        org: org.clone(),
        failed: Default::default(),
        dispatch: Dispatch {
            cache: cache.clone(),
            host: info,
            pool: Arc::new(Pool::new(Default::default())?),
            db: db.clone(),
            capacity: Arc::new(Mutex::new(None)),
        },
    };
    let http = HttpServer::bind(LOCAL, Default::default(), local.clone()).await?;
    let root = format!("http://{}", http.addr());
    let rt =
        BoxliteRuntime::rest(BoxliteRestOptions::new(root.clone()).with_api_key("local-test"))?;
    let start = Instant::now();
    let b = rt.create(BoxOptions::default(), None).await?;
    assert!(start.elapsed() >= Duration::from_millis(300));
    assert_eq!(
        b.exec_sync(BoxCommand::new("example")).await?.stdout,
        "example"
    );
    b.stop().await?;
    let c = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()?;
    let post = |key: &str, image: &str| {
        c.post(format!("{root}/v1/boxes"))
            .bearer_auth("local-test")
            .header("idempotency-key", key)
            .json(&json!({"image":image}))
    };
    let key = id();
    let first = post(&key, "alpine").send().await?;
    assert_eq!(first.status(), 201);
    let created = first.json::<Value>().await?;
    assert_eq!(
        post(&key, "alpine").send().await?.json::<Value>().await?,
        created
    );
    assert_eq!(post(&key, "changed").send().await?.status(), 409);
    assert_eq!(number(&cache, quota, "used").await?, 2);
    assert_eq!(
        number(&cache, Key::Ledger(&runner_id), "allocated_cpu_milli").await?,
        1000
    );
    assert_eq!(post(&id(), "fail").send().await?.status(), 503);
    // Lose the original API after the Runner persisted a terminal event but before the INSERT.
    let lost = local.order(id(), "recovery-hash".into());
    let body = response(&lost.reservation.as_ref().unwrap().box_id, "running");
    assert!(admission::reserve(&cache, &lost, true).await?.is_none());
    let conn = local.dispatch.pool.connection(rpc.addr()).await?;
    let events = conn.create(vec![lost.clone()], None).await?;
    assert_eq!(
        events[0]
            .iter()
            .map(|e| e.status.as_str())
            .collect::<Vec<_>>(),
        ["ACK", "STARTED"]
    );
    http.shutdown().await?;
    local.dispatch.pool.close().await;
    let replacement = Dispatch {
        pool: Arc::new(Pool::new(Default::default())?),
        capacity: Default::default(),
        ..local.dispatch.clone()
    };
    assert_eq!(replacement.recover(&lost, &body).await?, body);
    // Treat the prior commit response as lost. Recovery must use the primary without another submit.
    assert_eq!(replacement.recover(&lost, &body).await?, body);
    let counts:(i64,i64)=sqlx::query_as("SELECT count(*),count(*) FILTER (WHERE state='FAILED') FROM box_lifecycle WHERE org_id=$1::text::uuid").bind(&org).fetch_one(db.pool()).await?;
    assert_eq!(counts, (4, 1));
    assert_eq!(number(&cache, quota, "used").await?, 3);
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let p = runner.progress().await.unwrap();
            if p.event_seq == p.acked_seq {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    assert_eq!(runner.progress().await?.event_seq, 6);
    // The release report may arrive after FAILED. Retry settlement using the original proof.
    let failed = local.failed.lock().await.take().unwrap();
    let err = replacement
        .recover(&failed, &Value::Null)
        .await
        .unwrap_err();
    assert_eq!(err.code, "startup_failed");
    assert_eq!(number(&cache, quota, "held").await?, 0);
    assert_eq!(number(&cache, quota, "used").await?, 3);
    assert_eq!(
        number(&cache, Key::Ledger(&runner_id), "allocated_cpu_milli").await?,
        2000
    );
    println!(
        "SDK → Hyper → Envoy/Valkey → tarpc → SQLite → PG verified: 3 creations, 1 failed startup, 1 stop, 6 events applied once"
    );
    replacement.pool.close().await;
    rpc.shutdown().await?;
    runner.shutdown().await;
    sink.shutdown().await?;
    cache.close().await?;
    db.close().await?;
    Ok(())
}
