//! Local-only test credentials and deterministic admission inputs. No cloud fallback.
#[path = "../../crates/clients/http/tests/support/mod.rs"]
mod support;
use boxlite_rest::{BoxCommand, BoxOptions, BoxliteRestOptions, BoxliteRuntime};
use cp_api::{
    ApiError, Backend, Create, Exec, HttpServer, Identity,
    backend::{Dispatch, admission, lifecycle::Writer, registration},
    commerce::Commerce,
};
use cp_common::telemetry::{Outcome, Service, Stage, Telemetry};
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
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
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
    trace: Arc<Mutex<Option<(String, String)>>>,
    commerce: Arc<Commerce>,
    revoked: Arc<AtomicBool>,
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
    const SYNC_EXEC: bool = true;
    async fn authenticate(&self, token: String) -> Result<Identity, ApiError> {
        if token != "local-test" {
            return Err(ApiError::new(401, "unauthorized"));
        }
        if self.revoked.load(Ordering::Acquire) {
            return Err(ApiError::new(403, "access_revoked"));
        }
        Ok(Identity {
            permissions: Default::default(),
            org_id: self.org.clone(),
            caller_id: "example".into(),
        })
    }
    async fn create(&self, _: Identity, req: Create) -> Result<Value, ApiError> {
        let mut item = self.order(req.operation_id, req.request_hash);
        let entitlement = self
            .commerce
            .entitlements(&self.org, 1, Default::default())
            .await
            .map_err(|_| ApiError::new(503, "entitlements_unavailable"))?;
        if entitlement.org_limit != Some(8) {
            return Err(ApiError::new(403, "unverified_plan"));
        }
        let http = self
            .dispatch
            .telemetry
            .as_ref()
            .unwrap()
            .start(Stage::Http, Some(&req.traceparent));
        item.traceparent = http.traceparent();
        self.trace.lock().await.get_or_insert_with(|| {
            (
                item.traceparent.clone(),
                item.reservation.as_ref().unwrap().operation_id.clone(),
            )
        });
        item.payload = if req.body["image"] == "fail" {
            b"fail".to_vec()
        } else {
            req.body.to_string().into_bytes()
        };
        let body = response(&item.reservation.as_ref().unwrap().box_id, "running");
        if item.payload == b"fail" {
            *self.failed.lock().await = Some(item.clone());
        }
        let result = self.dispatch.create(&item, req.keyed, &body).await;
        http.finish(if result.is_ok() {
            Outcome::Ok
        } else {
            Outcome::Error
        });
        result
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
    async fn lifecycle(
        &self,
        who: Identity,
        box_id: String,
        request: cp_api::Lifecycle,
    ) -> Result<Value, ApiError> {
        if request.action != cp_api::Action::Stop {
            return Err(ApiError::new(404, "unsupported"));
        }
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
    let collector = endpoint("CP_OTLP_CLICKHOUSE_URL", "http")?;
    let (api_tel, api_export) = Telemetry::init(Service::Api, &collector, 1000, 128)?;
    let (runner_tel, runner_export) = Telemetry::init(Service::Runner, &collector, 1000, 128)?;
    let plan_route = format!("/organization/{org}/plan");
    let mut billing = support::Server::start(move |req| match req.uri().path() {
        "/plan" => support::reply(
            200,
            r#"[{"id":"free","concurrencyLimit":0},{"id":"pro","concurrencyLimit":8}]"#,
        ),
        path if path == plan_route => {
            support::reply(200, r#"{"plan":{"planId":"pro","entitlements":"active"}}"#)
        }
        _ => support::reply(404, "{}"),
    })
    .await;
    let commerce = Commerce::new(
        &billing.url,
        &billing.url,
        Arc::new(|| Ok("commerce-local".into())),
        Default::default(),
    )?
    .with_shared_cache(cache.clone(), &format!("flow-{org}"))?;
    let plan = commerce.entitlements(&org, 1, Default::default()).await?;
    for _ in 0..2 {
        let req = billing.next().await.1;
        assert_eq!(req.headers()["authorization"], "Bearer commerce-local");
    }
    let granted = plan
        .org_limit
        .ok_or("expected a bounded fixture")?
        .to_string();
    let vm_id = id();
    let runner_id = registration::runner_id("local", "local", "us-east5-a", &vm_id);
    let tmp = tempfile::tempdir()?;
    let (mut info, mut snapshot, mut ledger) =
        host(chrono::Utc::now().timestamp_millis() as u64, State::Ready);
    info.runner_id = runner_id.clone();
    info.vm_instance_id = vm_id;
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
            telemetry: Some(runner_tel),
            ..Default::default()
        },
    )
    .await?;
    let rpc = runner.serve(LOCAL).await?;
    info.rpc_addr = rpc.addr().to_string();
    register_host(&cache, &info).await?;
    put(&cache, Key::Snapshot(&runner_id), snapshot.fields()?).await?;
    put(&cache, Key::Ledger(&runner_id), ledger.fields()?).await?;
    let quota = Key::Quota("07", &org);
    put(
        &cache,
        quota,
        [
            ("quota_version", "1"),
            ("granted", granted.as_str()),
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
        trace: Default::default(),
        commerce: Arc::new(commerce),
        revoked: Default::default(),
        dispatch: Dispatch {
            cache: cache.clone(),
            host: info,
            pool: Arc::new(Pool::new(Default::default())?),
            db: db.clone(),
            writer: Writer::new(db.clone(), Default::default(), 64)?,
            telemetry: Some(api_tel),
            capacity: Arc::new(Mutex::new(None)),
        },
    };
    let http =
        HttpServer::bind_with_otlp(LOCAL, Default::default(), local.clone(), &collector).await?;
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
    let audit_id = first.headers()["x-request-id"].to_str()?.to_owned();
    let created = first.json::<Value>().await?;
    // The slice now has exactly two committed Boxes and no open slots.
    put(
        &cache,
        quota,
        Fields::from([("granted".into(), "2".into())]),
    )
    .await?;
    assert_eq!(post(&id(), "alpine").send().await?.status(), 429);
    assert_eq!(
        post(&key, "alpine").send().await?.json::<Value>().await?,
        created
    );
    assert_eq!(post(&key, "changed").send().await?.status(), 409);
    local.revoked.store(true, Ordering::Release);
    assert_eq!(post(&key, "alpine").send().await?.status(), 403);
    local.revoked.store(false, Ordering::Release);
    assert_eq!(number(&cache, quota, "used").await?, 2);
    assert_eq!(number(&cache, quota, "held").await?, 0);
    put(&cache, quota, Fields::from([("granted".into(), granted)])).await?;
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
    local.dispatch.writer.close().await;
    let replacement = Dispatch {
        writer: Writer::new(db.clone(), Default::default(), 64)?,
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
    let inventory = replacement
        .pool
        .connection(rpc.addr())
        .await?
        .list_inventory(None, 8)
        .await?;
    assert_eq!(inventory.entries.len(), 3);
    assert_eq!(
        inventory
            .entries
            .iter()
            .filter(|e| e.state == "STOPPED")
            .count(),
        1
    );
    replacement.writer.close().await;
    replacement.pool.close().await;
    rpc.shutdown().await?;
    runner.shutdown().await;
    sink.shutdown().await?;
    local.commerce.close().await?;
    api_export.shutdown(Duration::from_secs(5)).await?;
    runner_export.shutdown(Duration::from_secs(5)).await?;
    let (root, sdk_op) = local.trace.lock().await.take().unwrap();
    let keyed_op = cp_contracts::scheduling::operation_id(&org, "example", Some(&key))?;
    assert_persisted(&root[3..35], &sdk_op, &audit_id, &keyed_op, &org).await?;
    cache.close().await?;
    db.close().await?;
    Ok(())
}

async fn register_host(cache: &Arc<Valkey>, info: &cp_contracts::runner::RunnerInfo) -> Test {
    let verified = info.clone();
    let v = cache.clone();
    let api = Server::bind(LOCAL, Default::default(), move |call| {
        let v = v.clone();
        let verified = verified.clone();
        async move {
            if call.method() != Method::Register {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            let request = call.register.ok_or(io::ErrorKind::InvalidInput)?;
            let result = registration::register(&v, "local", &request, |r| {
                if r.identity_proof != b"local-proof" {
                    return Err(ApiError::new(403, "invalid_identity"));
                }
                Ok(registration::Grant {
                    info: verified,
                    ledger_epoch: 1,
                    stream_epoch: 1,
                })
            })
            .await;
            match result {
                Ok(grant) => Ok(Reply {
                    register: Some(grant),
                    ..Default::default()
                }),
                Err(error) => Ok(Reply {
                    error: error.code.into(),
                    ..Default::default()
                }),
            }
        }
    })
    .await?;
    let pool = Pool::new(Default::default())?;
    let client = pool.connection(api.addr()).await?;
    let mut request = RegisterRunner {
        identity_proof: b"incorrect".to_vec(),
        process_id: info.process_id.clone(),
        rpc_addr: info.rpc_addr.clone(),
        physical: Some(info.physical),
        runtime_version: info.runtime_version.clone(),
        rpc_version: info.rpc_version.clone(),
        supported_wire_formats: info.supported_wire_formats.clone(),
        capabilities: info.capabilities.clone(),
        image_digest: info.image_digest.clone(),
        binary_digest: info.binary_digest.clone(),
        stream_epoch: 1,
        ..Default::default()
    };
    assert!(client.register(request.clone()).await.is_err());
    request.identity_proof = b"local-proof".to_vec();
    let mut mismatch = request.clone();
    mismatch.process_id = "another".into();
    assert!(client.register(mismatch).await.is_err());
    let mut missing = request.clone();
    missing.binary_digest.clear();
    assert!(client.register(missing).await.is_err());
    let registered = client.register(request.clone()).await?;
    assert_eq!(registered.runner_id, info.runner_id);
    assert!(registered.capacity_ack.is_none());
    let dir = Key::Directory(&info.region_id).name("local")?;
    let key = Key::Registration(&info.runner_id).name("local")?;
    let mut values = cache
        .pipeline(
            vec![
                redis::cmd("HGETALL").arg(&key).clone(),
                redis::cmd("SISMEMBER")
                    .arg(&dir)
                    .arg(&info.runner_id)
                    .clone(),
            ],
            Effect::Read,
        )
        .await?;
    assert!(redis::from_redis_value::<bool>(&values.pop().unwrap())?);
    let fields = redis::from_redis_value::<Fields>(&values.pop().unwrap())?;
    assert_eq!(fields, info.fields()?);
    // Directory and registration occupy separate slots. A retry repairs a lost index write.
    cache
        .pipeline(
            vec![redis::cmd("SREM").arg(&dir).arg(&info.runner_id).clone()],
            Effect::Write,
        )
        .await?
        .pop()
        .unwrap()
        .extract_error()?;
    assert_eq!(client.register(request.clone()).await?, registered);
    let members = cache
        .pipeline(
            vec![
                redis::cmd("SISMEMBER")
                    .arg(dir)
                    .arg(&info.runner_id)
                    .clone(),
            ],
            Effect::Read,
        )
        .await?;
    assert!(redis::from_redis_value::<bool>(&members[0])?);
    verify_registration_fences(cache, info, request).await?;
    pool.close().await;
    api.shutdown().await?;
    Ok(())
}

async fn verify_registration_fences(
    cache: &Valkey,
    template: &cp_contracts::runner::RunnerInfo,
    mut request: RegisterRunner,
) -> Test {
    let mut info = template.clone();
    info.vm_instance_id = id();
    info.runner_id =
        registration::runner_id("local", &info.project_id, &info.zone, &info.vm_instance_id);
    let grant = |info| {
        Ok(registration::Grant {
            info,
            ledger_epoch: 1,
            stream_epoch: 1,
        })
    };
    let mut drained = info.clone();
    drained.draining = true;
    drained.control_rev += 1;
    registration::register(cache, "local", &request, |_| grant(drained.clone())).await?;
    let (_, _, mut ledger) = host(chrono::Utc::now().timestamp_millis() as u64, State::Ready);
    ledger.runner_id = info.runner_id.clone();
    ledger.applied_through = 3;
    put(cache, Key::Ledger(&info.runner_id), ledger.fields()?).await?;
    assert!(
        registration::register(cache, "local", &request, |_| grant(info.clone()))
            .await
            .is_err()
    );
    request.event_seq = 4;
    let reply = registration::register(cache, "local", &request, |_| grant(info.clone())).await?;
    assert!(reply.draining);
    assert_eq!(reply.control_rev, drained.control_rev);
    assert_eq!(reply.capacity_ack.unwrap().applied_through, 3);
    for revision in [drained.control_rev, drained.control_rev + 1] {
        info.control_rev = revision;
        assert!(
            registration::register(cache, "local", &request, |_| grant(info.clone()))
                .await
                .is_err()
        );
    }
    request.process_id = id();
    drained.process_id = request.process_id.clone();
    assert!(
        registration::register(cache, "local", &request, |_| grant(drained.clone()))
            .await
            .is_err()
    );
    drained.host_epoch += 1;
    let next = registration::register(cache, "local", &request, |_| grant(drained.clone())).await?;
    assert!(next.capacity_ack.is_none());
    drained.vm_instance_id = id();
    assert!(
        registration::register(cache, "local", &request, |_| grant(drained))
            .await
            .is_err()
    );
    Ok(())
}

async fn assert_persisted(
    trace: &str,
    sdk_op: &str,
    audit_id: &str,
    keyed_op: &str,
    org: &str,
) -> Test {
    use cp_integration_tests::telemetry;
    let reader = telemetry::local_database();
    let required = [
        ("cp-api", Stage::Http),
        ("cp-api", Stage::Reserve),
        ("cp-api", Stage::PoolWait),
        ("cp-api", Stage::Rpc),
        ("cp-runner", Stage::Accept),
        ("cp-runner", Stage::Start),
        ("cp-api", Stage::Commit),
    ];
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            tokio::time::sleep(Duration::from_millis(200)).await;
            let spans = telemetry::spans(&reader, trace).await?;
            let logs = telemetry::logs(&reader, trace).await?;
            let audits = reader.query("SELECT countIf(LogAttributes['operation_id']={sdk:String}),
                countIf(LogAttributes['event_id']={id:String} AND LogAttributes['operation_id']={keyed:String})
                FROM otel_logs WHERE ScopeName='cp.audit' AND Body='cp.audit.request' AND ServiceName='cp-api'
                AND LogAttributes['action']='create' AND LogAttributes['http_status']='201'
                AND LogAttributes['org_id']={org:String}")
                .param("sdk",sdk_op).param("id",audit_id).param("keyed",keyed_op).param("org",org)
                .fetch_one::<(u64,u64)>().await?;
            if audits == (1,1) && required.iter().all(|(service, stage)| {
                spans.iter().any(|span| {
                    span.trace_id == trace
                        && span.service == *service
                        && span.name == stage.metric().0
                        && logs.iter().any(|log| log.span_id == span.span_id && log.trace_id == trace)
                })
            }) {
                println!("SDK creation linked through Commerce, admission, RPC, Runner and commit with seven correlated spans, logs and a request audit in ClickHouse");
                return Ok::<_, clickhouse::error::Error>(());
            }
        }
    }).await??;
    Ok(())
}
