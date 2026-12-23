//! Run with `make cp-local-check CP_GROUP=runner`. The harness supplies loopback
//! CP_VALKEY_URL (Envoy). To repeat on a running stack,
//! use `make cp-integration CP_GROUP=runner`, then `make cp-local-down`.
//!
//! One SQLite-backed startup produces a snapshot, an idle deadline and a simulated
//! runtime artifact. The API and physical sample are synthetic.
//! Only the snapshot and the local auto-stop index are writable here.
//! The GCS JSON server is local to this test.

#[path = "../../crates/clients/http/tests/support/mod.rs"]
mod support;

use base64::{Engine, engine::general_purpose::STANDARD};
use cp_contracts::{
    redis::{Fields, HashRecord, Key},
    rpc::{Item, ReservationRef, RunnerResult},
    runner::RunnerSnapshot,
    samples::{self, ORG, State},
};
use cp_http::Client as Http;
use cp_rpc::Pool;
use cp_runner::{
    Runner, Settings,
    heartbeat::{Heartbeat, Run, Sessions},
};
use cp_valkey::{Effect, Valkey};
use prost::Message as _;
use redis::{cmd, from_redis_value};
use reqwest::Method;
use std::{env, io::Cursor, net::SocketAddr, sync::Mutex};
use uuid::Uuid;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn loopback(variable: &str, prefix: &str) -> Result<SocketAddr> {
    let value = env::var(variable)?;
    let addr: SocketAddr = value
        .strip_prefix(prefix)
        .ok_or("bad local endpoint")?
        .parse()?;
    if !addr.ip().is_loopback() || addr.port() == 0 {
        return Err("expected isolated loopback endpoint".into());
    }
    Ok(addr)
}

async fn start(runner: &Runner, host: &str) -> Result<RunnerResult> {
    let server = runner.serve(([127, 0, 0, 1], 0).into()).await?;
    let pool = Pool::new(Default::default())?;
    let peer = pool.connection(server.addr()).await?;
    let item = Item {
        reservation: Some(ReservationRef {
            org_id: ORG.into(),
            operation_id: Uuid::new_v4().to_string(),
            box_id: "cp1234567890".into(),
            attempt_no: 1,
            hold_id: Uuid::new_v4().to_string(),
            region_id: "us-east5".into(),
            runner_id: host.into(),
            host_epoch: 1,
            ledger_epoch: 1,
            stream_epoch: 1,
            policy_version: 1,
            requested: Some(samples::unit()),
            startup_estimate: Some(samples::unit()),
        }),
        request_hash: "test-request".into(),
        control_rev: 1,
        required_caps: vec!["isolation".into()],
        ..Default::default()
    };
    let batches = peer.create(vec![item], None).await?;
    let events = &batches[0];
    assert_eq!(events[0].status, "ACK");
    assert_eq!(events[1].status, "STARTED");
    let result = RunnerResult::decode(&*events[1].result_bytes)?;
    pool.close().await;
    server.shutdown().await?;
    Ok(result)
}

async fn artifact(result: &RunnerResult) -> Result<()> {
    let stored = Mutex::new(None);
    let mut server = support::Server::start(move |req| {
        let mut object = stored.lock().unwrap();
        match *req.method() {
            Method::POST => {
                let checksum = STANDARD.encode(crc32c::crc32c(req.body()).to_be_bytes());
                *object = Some(req.body().clone());
                support::reply(
                    200,
                    format!(r#"{{"generation":"7","crc32c":"{checksum}"}}"#),
                )
            }
            Method::GET if object.is_some() => support::reply(200, object.clone().unwrap()),
            _ => support::reply(404, "missing"),
        }
    })
    .await;
    let storage = cp_storage::Client::new(
        Http::local(&server.url, Default::default())?,
        "runner-objects",
    )?;
    let name = format!(
        "artifacts/{}",
        result.instance_id.as_deref().ok_or("missing instance")?
    );
    // The simulated Runtime produces an artifact larger than one upload chunk.
    let bytes = result.operation_id.as_bytes().repeat(2048);
    let version = storage.upload(&name, 0, Cursor::new(bytes.clone())).await?;
    let mut downloaded = Vec::new();
    storage.download(&name, version, &mut downloaded).await?;
    assert_eq!(downloaded, bytes);
    assert!(
        server
            .next()
            .await
            .1
            .uri()
            .query()
            .unwrap()
            .contains("ifGenerationMatch=0")
    );
    assert!(
        server
            .next()
            .await
            .1
            .uri()
            .query()
            .unwrap()
            .contains("generation=7")
    );
    storage.close().await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated Envoy + Valkey Cluster"]
async fn runner_clients_preserve_independent_confirmations() -> Result<()> {
    let envoy = loopback("CP_VALKEY_URL", "redis://")?;
    let home = tempfile::tempdir()?;
    let id = Uuid::new_v4().to_string();
    let runner = Runner::open(
        home.path().join("runner.db"),
        Settings {
            runner_id: id.clone(),
            ..Default::default()
        },
    )
    .await?;
    let started = start(&runner, &id).await?;
    let progress = runner.progress().await?;
    assert_eq!(progress.event_seq, 1);
    let now = started.occurred_at_ms;
    let run_epoch = started.run_epoch.ok_or("missing runtime epoch")?;
    let member = format!("{}:{run_epoch}", started.box_id);
    let deadline = now + 60_010;
    let (mut info, mut sample, _) = samples::host(now, State::Ready);
    info.runner_id = id.clone();
    sample.runner_id = id.clone();
    sample.allocated = progress.allocated;
    sample.usage = samples::unit();
    sample.applied_control_rev = Some(progress.control_rev);
    sample.event_seq = progress.event_seq;
    sample.acked_seq = progress.acked_seq;
    sample.sampled_through = progress.event_seq;
    assert_eq!(sample.pending_exec_events, 0);

    let cache = Valkey::connect(&format!("redis://{envoy}"), &Default::default()).await?;
    let publisher = Heartbeat::new("local", &id, sample.host_epoch)?;
    let run = Run {
        box_id: started.box_id.clone(),
        run_epoch,
        owner_version: 1,
    };
    assert!(publisher.start(run.clone(), now, Some(60_000)));
    assert!(publisher.activity(&run, now + 5, Sessions::default()));
    // No registration yet. Keep the change, then send only the latest deadline.
    assert!(!publisher.flush(&cache, &sample).await?);
    assert!(publisher.activity(&run, now + 10, Sessions::default()));
    let reg = Key::Registration(&id).name("local")?;
    let mut register = cmd("HSET");
    register.arg(&reg);
    for (name, value) in info.fields()? {
        register.arg(name).arg(value);
    }
    let replies = cache.pipeline(vec![register], Effect::Write).await?;
    assert!(from_redis_value::<u64>(&replies[0])? > 0);
    assert!(publisher.flush(&cache, &sample).await?);
    artifact(&started).await?;
    // Artifact transfer cannot acknowledge SQLite capacity events.
    assert_eq!(runner.progress().await?.acked_seq, 0);
    let old = sample.clone();
    sample.heartbeat_seq += 1;
    sample.heartbeat_at_ms += 1;
    sample.heartbeat_valid_until_ms += 1;
    let mut heartbeat_only = sample.clone();
    heartbeat_only.snapshot_valid_until_ms += 100;
    assert!(publisher.flush(&cache, &heartbeat_only).await?);
    assert!(publisher.policy(&run, Some(1_000)));
    assert!(!publisher.flush(&cache, &old).await?);
    let snapshot = Key::Snapshot(&id).name("local")?;
    let index = Key::AutoStop(&id).name("local")?;
    let ledger = Key::Ledger(&id).name("local")?;
    let response = cache
        .pipeline(
            vec![
                cmd("HGETALL").arg(&snapshot).clone(),
                cmd("ZSCORE").arg(&index).arg(&member).clone(),
                cmd("EXISTS").arg(ledger).clone(),
            ],
            Effect::Read,
        )
        .await?;
    let observed = RunnerSnapshot::read(&from_redis_value::<Fields>(&response[0])?)?;
    assert_eq!(observed, sample);
    assert_eq!(from_redis_value::<u64>(&response[1])?, deadline);
    assert_eq!(from_redis_value::<u64>(&response[2])?, 0);
    // An interrupted write must not discard the newer local state.
    let closed = Valkey::connect(&format!("redis://{envoy}"), &Default::default()).await?;
    closed.close().await?;
    sample.heartbeat_seq += 1;
    assert!(publisher.flush(&closed, &sample).await.is_err());
    assert!(publisher.policy(&run, Some(2_000)));
    sample.heartbeat_seq += 1;
    assert!(publisher.flush(&cache, &sample).await?);
    let score = || async {
        let replies = cache
            .pipeline(
                vec![cmd("ZSCORE").arg(&index).arg(&member).clone()],
                Effect::Read,
            )
            .await?;
        Ok::<_, Box<dyn std::error::Error>>(from_redis_value::<Option<u64>>(&replies[0])?)
    };
    assert_eq!(score().await?, Some(now + 2_010));
    let lost = cache
        .pipeline(vec![cmd("DEL").arg(&index).clone()], Effect::Write)
        .await?;
    assert_eq!(from_redis_value::<u64>(&lost[0])?, 1);
    sample.heartbeat_seq += 1;
    assert!(publisher.flush(&cache, &sample).await?);
    assert_eq!(
        score().await?,
        None,
        "unchanged deadlines must not be rewritten"
    );
    publisher.rebuild();
    sample.heartbeat_seq += 1;
    assert!(publisher.flush(&cache, &sample).await?);
    assert_eq!(score().await?, Some(now + 2_010));
    assert!(publisher.activity(&run, now + 2_009, Sessions::default()));
    assert!(!publisher.try_stop(&id, sample.host_epoch, &run, now + 2_010));
    assert!(publisher.policy(&run, None));
    sample.heartbeat_seq += 1;
    assert!(publisher.flush(&cache, &sample).await?);
    assert_eq!(score().await?, None);

    // An API-side generation change fences even a newer heartbeat from the old process.
    let changed = cache
        .pipeline(
            vec![cmd("HSET").arg(&reg).arg("host_epoch").arg(2).clone()],
            Effect::Write,
        )
        .await?;
    assert_eq!(from_redis_value::<u64>(&changed[0])?, 0);
    assert!(publisher.policy(&run, Some(5_000)));
    sample.heartbeat_seq += 1;
    assert!(!publisher.flush(&cache, &sample).await?);
    assert_eq!(score().await?, None);
    let removed = cache
        .pipeline(
            vec![
                cmd("DEL").arg(reg).clone(),
                cmd("DEL").arg(snapshot).clone(),
            ],
            Effect::Write,
        )
        .await?;
    for value in removed {
        assert_eq!(from_redis_value::<u64>(&value)?, 1);
    }
    cache.close().await?;
    runner.shutdown().await;
    drop(runner);
    home.close()?;
    Ok(())
}
