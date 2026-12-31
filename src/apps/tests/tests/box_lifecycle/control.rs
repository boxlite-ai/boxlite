use super::*;
use cp_contracts::{
    dispatch::{
        ControlPlaneRequest, control_plane_request::Msg as Request,
        control_plane_response::Msg as Reply,
    },
    redis::Key,
};
use redis::AsyncCommands;

async fn runner() -> Test<Rig> {
    Rig::start(
        Resources {
            cpu_milli: 4000,
            mem_mib: 8192,
            disk_bytes: 8 << 30,
        },
        Duration::from_secs(3),
    )
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn registration_retry_returns_the_stored_drain_decision() -> Test {
    let rig = runner().await?;
    let registration = rig.registration();
    let key = Key::Registration(&registration.runner_id).name(&rig.cfg.environment)?;
    let mut db = rig.redis.clone();
    db.hset_multiple::<_, _, _, ()>(&key, &[("control_rev", 7), ("draining", 1)])
        .await?;
    let client = cp_rpc::DispatchClient::<ControlPlaneRequest>::new(
        rig.control.addr(),
        rig.cfg.rpc.clone(),
    )?;
    let reply = client
        .call(ControlPlaneRequest {
            msg: Some(Request::RegisterRunner(registration)),
        })
        .await?;
    let Some(Reply::RegisterRunner(reply)) = reply.msg else {
        panic!("valid registration retry rejected");
    };
    assert_eq!(reply.position.unwrap().ledger_epoch, rig.cfg.ledger_epoch);
    let base = std::env::var("BOXLITE_SYSTEM_BASE_IMAGE")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "ghcr.io/boxlite-ai/boxlite-agent-base:v0.1.0".into());
    assert_eq!(reply.curated_image_refs.first(), Some(&base));
    let control = reply.control.unwrap();
    assert_eq!(control.control_version, 7);
    assert!(control.draining);
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn drain_in_registration_blocks_a_still_accepting_runner() -> Test {
    let rig = runner().await?;
    let key = Key::Registration(&rig.inventory.runner.runner_id).name(&rig.cfg.environment)?;
    let mut db = rig.redis.clone();
    db.hset_multiple::<_, _, _, ()>(&key, &[("control_rev", 7), ("draining", 1)])
        .await?;
    let result = response(rig.post("").json(&json!({"image":"alpine"})), 503).await?;
    assert_eq!(result["code"], "no_capacity");
    assert_eq!(rig.runner.progress().event_seq, 0);
    assert_eq!(rig.ledger().await?["holds"], "0");
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn idle_runner_persists_versioned_plan_control_and_rejects_other_owners() -> Test {
    let rig = runner().await?;
    let mut change = cp_api::DrainChange {
        runner_id: rig.inventory.runner.runner_id.clone(),
        runner_process_id: rig.runner.process_id().into(),
        plan_id: "unauthorized".into(),
        control_rev: 1,
        draining: true,
    };
    let read = || -> Test<(u64, bool)> {
        Ok(rig.sqlite()?.query_row(
            "SELECT control_version,draining FROM host_meta",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?)
    };
    assert_eq!(rig.api.set_draining(&change).await.unwrap_err().status, 403);
    assert_eq!(read()?, (1, false));
    change.plan_id = "scale-in-1".into();
    let first = rig.api.set_draining(&change);
    let retry = rig.api.set_draining(&change);
    assert_eq!(tokio::try_join!(first, retry)?, (2, 2));
    assert_eq!(read()?, (2, true));
    let now = || chrono::Utc::now().timestamp_millis() as u64;
    let stopped = native::observe(&rig, |(host, beat, ledger)| {
        host.control_rev == 2
            && host.drain_confirmed(beat, now())
            && host.sample_matches(beat, ledger, now())
    })
    .await?;
    assert_eq!(stopped.1.runner_process_id, change.runner_process_id);
    assert!(!stopped.1.accepting_create && !stopped.1.accepting_start);
    assert_eq!(rig.runner.progress().event_seq, 0);
    response(rig.post("").json(&json!({"image":"alpine"})), 503).await?;
    assert_eq!(rig.runner.progress().event_seq, 0);

    let mut resume = cp_api::DrainChange {
        plan_id: "another-plan".into(),
        control_rev: 2,
        draining: false,
        ..change.clone()
    };
    assert_eq!(rig.api.set_draining(&resume).await.unwrap_err().status, 409);
    resume.plan_id.clone_from(&change.plan_id);
    resume.runner_process_id = Uuid::new_v4().to_string();
    assert_eq!(rig.api.set_draining(&resume).await.unwrap_err().status, 409);
    assert_eq!(read()?, (2, true));
    resume
        .runner_process_id
        .clone_from(&change.runner_process_id);
    assert_eq!(rig.api.set_draining(&resume).await?, 3);
    assert_eq!(rig.api.set_draining(&change).await.unwrap_err().status, 409);
    assert_eq!(read()?, (3, false));
    let (host, beat, ledger) = native::observe(&rig, |(host, beat, ledger)| {
        host.control_rev == 3 && host.can_create(beat, ledger, now()) && beat.accepting_start
    })
    .await?;
    assert_eq!(beat.runner_process_id, stopped.1.runner_process_id);
    assert_eq!(beat.applied_control_rev, Some(3));
    assert!(beat.heartbeat_seq > stopped.1.heartbeat_seq);
    assert!(!host.can_create(&stopped.1, &ledger, now()));
    assert_eq!(rig.runner.progress().event_seq, 0);
    assert_eq!(
        rig.fields(Key::Registration(&change.runner_id)).await?["control_rev"],
        "3"
    );
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn policy_is_captured_on_the_attempt_and_cold_pods_reject_a_missing_catalog() -> Test {
    let rig = runner().await?;
    let create = || rig.post("").json(&json!({"image":"alpine"}));
    let created = response(create(), 201).await?;
    let id = &rig.inventory.runner.runner_id;
    let ledger = rig.ledger().await?;
    assert_eq!(ledger["policy_version"], "4");
    let (hold, attempt): (String, u32) = rig.sqlite()?.query_row(
        "SELECT hold_id,accepted_attempt_no FROM operation WHERE kind = 'CREATE'",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let key = Key::Hold(id, &hold, attempt);
    assert_eq!(rig.fields(key).await?["policy_version"], "4");
    let mut db = rig.redis.clone();
    db.del::<_, ()>(Key::Regions.name(&rig.cfg.environment)?)
        .await?;
    let (api, http) = rig.peer(rig.cfg.clone()).await?;
    let post = |suffix: &str| {
        rig.client
            .post(format!("http://{}/v1/boxes{suffix}", http.addr()))
            .bearer_auth("owner")
    };
    response(post("").json(&json!({"image":"alpine"})), 503).await?;
    response(
        post(&format!("/{}/stop", created["box_id"].as_str().unwrap())),
        200,
    )
    .await?;
    assert_eq!(rig.ledger().await?["allocated_cpu_milli"], "0");
    http.shutdown().await?;
    api.shutdown().await;
    rig.shutdown().await
}
