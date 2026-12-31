use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn stopped_box_keeps_its_disk_and_blocks_retirement_over_https() -> Test {
    let rig = runner().await?;
    let created = response(rig.post("").json(&json!({"image":"alpine"})), 201).await?;
    let id = created["box_id"].as_str().unwrap();
    response(rig.post(&format!("/{id}/stop")), 200).await?;
    let before = native::observe(&rig, |(i, s, l)| {
        s.sampled_through == 2 && i.can_create(s, l, now()) && s.accepting_start
    })
    .await?;
    let target = Target::new(&Uuid::new_v4().to_string(), "host", &before.0)?;
    let mut executor = executor(&target, &before);
    plan(&rig, &target, &executor.authority).await?;
    executor
        .requests
        .push(("drain/stop".into(), serde_json::to_vec(&target)?));
    let (one, first) = peer(&rig, executor.clone()).await?;
    let stopped = first
        .scaler(executor.token.clone())?
        .advance(&target, &before, now(), Intent::Proceed)
        .await?;
    let sample = native::observe(&rig, |(i, s, l)| {
        i.drain_confirmed(s, now()) && i.sample_matches(s, l, now())
    })
    .await?;
    assert!(sample.1.allocated.disk_bytes > 0);
    executor.authority.plan_revision += 1;
    executor.requests = vec![("drain/retire".into(), serde_json::to_vec(&stopped)?)];
    sqlx::query(
        "UPDATE scaling_plan SET summary=$1::text::jsonb,revision=revision+1 WHERE plan_id=$2",
    )
    .bind(json!({"target": stopped}).to_string())
    .bind(&target.plan_id)
    .execute(rig.db.pool())
    .await?;
    let (two, next) = peer(&rig, executor.clone()).await?;
    let error = response(
        next.post("drain/retire")
            .bearer_auth(&executor.token)
            .json(&stopped),
        409,
    )
    .await?;
    assert_eq!(error["code"], "runner_not_drained");
    assert!(
        next.scaler(executor.token)?
            .advance(&stopped, &sample, now(), Intent::Proceed)
            .await
            .is_err()
    );
    let row = rig.fields(Key::Registration(&target.runner_id)).await?;
    assert_eq!(row["control_rev"], "2");
    assert_eq!(row["retiring"], "0");
    assert_eq!(rig.record(id).await?.0, "STOPPED");
    assert_eq!(rig.runner.progress().event_seq, 2);
    drop((first, next));
    one.shutdown().await;
    two.shutdown().await;
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn an_empty_automatic_target_still_needs_retirement_evidence() -> Test {
    let rig = runner().await?;
    let ready = native::observe(&rig, |(i, s, l)| {
        i.can_create(s, l, now()) && s.accepting_start
    })
    .await?;
    let original = Target::new(&Uuid::new_v4().to_string(), "host", &ready.0)?;
    let mut caller = executor(&original, &ready);
    plan_from(&rig, &original, &caller.authority, Origin::Automatic).await?;
    let store = cp_autoscaler::plan_store::Store::new(
        rig.db.clone(),
        &rig.cfg.environment,
        &rig.cfg.region,
        &original.project_id,
    )?;
    let plan = store.history(&original.plan_id).await?.unwrap();
    assert_ne!(plan.spec.request_id, plan.spec.plan_id);
    assert_eq!(
        Target::original(
            &plan.spec.plan_id,
            &plan.spec.request_id,
            plan.spec.request_spec
        ),
        Some((original.clone(), Origin::Automatic))
    );
    caller
        .requests
        .push(("drain/stop".into(), serde_json::to_vec(&original)?));
    let (one, first) = peer(&rig, caller.clone()).await?;
    let stopped = first
        .scaler(caller.token.clone())?
        .advance(&original, &ready, now(), Intent::Proceed)
        .await?;
    let sample = native::observe(&rig, |(i, s, l)| i.drained_sample(s, l, now())).await?;
    persist_stage(&rig, &mut caller, &stopped, "draining").await?;
    caller
        .requests
        .push(("drain/retire".into(), serde_json::to_vec(&stopped)?));
    let before = store.history(&original.plan_id).await?;
    let (two, api) = peer(&rig, caller.clone()).await?;
    let blocked = response(
        api.post("drain/retire")
            .bearer_auth(&caller.token)
            .json(&stopped),
        503,
    )
    .await?;
    assert_eq!(blocked["code"], "runner_evidence_unavailable");
    assert!(
        api.scaler(caller.token)?
            .advance(&stopped, &sample, now(), Intent::Proceed)
            .await
            .is_err()
    );
    assert_eq!(store.history(&original.plan_id).await?, before);
    let row = rig.fields(Key::Registration(&original.runner_id)).await?;
    assert_eq!(row["control_rev"], "2");
    assert_eq!(row["draining"], "1");
    assert_eq!(row["retiring"], "0");
    let on_disk: (u64, bool, bool) = rig.sqlite()?.query_row(
        "SELECT control_version,draining,retiring FROM host_meta",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    assert_eq!(on_disk, (2, true, false));
    assert_eq!(rig.runner.progress().event_seq, 0);
    drop((first, api));
    one.shutdown().await;
    two.shutdown().await;
    rig.shutdown().await
}
