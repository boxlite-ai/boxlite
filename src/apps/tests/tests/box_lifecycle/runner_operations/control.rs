use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn scaler_stops_and_recovers_the_decision_from_a_read_only_peer() -> Test {
    let (rig, paused) = paused_runner().await?;
    let ready = native::observe(&rig, |(i, s, l)| {
        i.can_create(s, l, now()) && s.accepting_start
    })
    .await?;
    let target = Target::new(&Uuid::new_v4().to_string(), "host", &ready.0)?;
    let mut writer = executor(&target, &ready);
    plan(&rig, &target, &writer.authority).await?;
    let mut reader = writer.clone();
    writer.cut_reply = Some(("drain/stop", Default::default()));
    let bytes = serde_json::to_vec(&target)?;
    writer.requests.push(("drain/stop".into(), bytes.clone()));
    reader.requests.push(("drain/inspect".into(), bytes));
    let (one, first) = peer(&rig, writer.clone()).await?;
    let (two, second) = peer(&rig, reader.clone()).await?;
    first
        .lose_reply(&writer, &target, &ready, Intent::Proceed)
        .await?;
    let local: (u64, bool) =
        rig.sqlite()?
            .query_row("SELECT control_version,draining FROM host_meta", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?;
    assert_eq!(local, (2, true));
    let confirmed = next_heartbeat(&rig, &paused, |(i, s, l)| {
        i.drain_confirmed(s, now()) && i.sample_matches(s, l, now())
    })
    .await?;
    assert_eq!(confirmed.1.applied_control_rev, Some(2));
    // The writer lost its reply. The second endpoint authorizes only inspection.
    drop(first);
    one.shutdown().await;
    let read = second.scaler(reader.token)?;
    for _ in 0..2 {
        let found = read
            .advance(&target, &confirmed, now(), Intent::Proceed)
            .await?;
        assert_eq!(found, target.transition(Stage::Draining, 2));
    }
    response(rig.post("").json(&json!({"image":"alpine"})), 503).await?;
    assert_eq!(rig.ledger().await?["holds"], "0");
    let row = rig.fields(Key::Registration(&target.runner_id)).await?;
    assert_eq!(row["drain_plan_id"], target.plan_id);
    assert_eq!(row["control_rev"], "2");
    drop(second);
    two.shutdown().await;
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn a_lost_resume_reply_recovers_once_and_preserves_the_stopped_box() -> Test {
    use redis::AsyncCommands;
    let (rig, paused) = paused_runner().await?;
    paused.store(false, Ordering::Release);
    let created = response(rig.post("").json(&json!({"image":"alpine"})), 201).await?;
    let id = created["box_id"].as_str().unwrap();
    response(rig.post(&format!("/{id}/stop")), 200).await?;
    let prior = rig.record(id).await?;
    let ready = next_heartbeat(&rig, &paused, |(i, s, l)| {
        s.sampled_through == 2 && i.can_create(s, l, now()) && s.accepting_start
    })
    .await?;
    let target = Target::new(&Uuid::new_v4().to_string(), "host", &ready.0)?;
    let mut caller = executor(&target, &ready);
    plan(&rig, &target, &caller.authority).await?;
    caller
        .requests
        .push(("drain/stop".into(), serde_json::to_vec(&target)?));
    let (one, first) = peer(&rig, caller.clone()).await?;
    let writer = first.scaler(caller.token.clone())?;
    let stopped = writer
        .advance(&target, &ready, now(), Intent::Proceed)
        .await?;
    let drained = next_heartbeat(&rig, &paused, |(i, s, l)| {
        i.drain_confirmed(s, now()) && i.sample_matches(s, l, now())
    })
    .await?;
    persist_stage(&rig, &mut caller, &stopped, "draining").await?;
    response(rig.post(&format!("/{id}/start")), 503).await?;
    response(rig.post("").json(&json!({"image":"alpine"})), 503).await?;
    assert_eq!(rig.record(id).await?, prior);
    let cancel = writer
        .advance(&stopped, &drained, now(), Intent::Cancel)
        .await?;
    persist_stage(&rig, &mut caller, &cancel, "cancelling").await?;
    for action in ["drain/inspect", "drain/resume"] {
        caller
            .requests
            .push((action.into(), serde_json::to_vec(&cancel)?));
    }

    let key = Key::Registration(&target.runner_id).name(&rig.cfg.environment)?;
    let mut cache = rig.redis.clone();
    for (reason, status) in [
        ("owner", 409),
        ("boot", 409),
        ("stream", 409),
        ("lease", 403),
        ("other_stop", 409),
        ("migration", 409),
        ("delete", 409),
    ] {
        let mut denied = caller.clone();
        match reason {
            "owner" => {
                cache
                    .hset::<_, _, _, ()>(&key, "drain_plan_id", Uuid::new_v4().to_string())
                    .await?
            }
            "boot" => denied.authority.boot_seq += 1,
            "stream" => denied.authority.stream_epoch += 1,
            "lease" => denied.authority.valid_until_ms = now(),
            "other_stop" => denied.authority.other_stops_cleared = false,
            "migration" => denied.authority.migration_settled = false,
            "delete" => {
                sqlx::query("UPDATE scaling_plan SET operation_id='pending' WHERE plan_id=$1")
                    .bind(&target.plan_id)
                    .execute(rig.db.pool())
                    .await?;
            }
            _ => unreachable!(),
        }
        let (boxes, endpoint) = peer(&rig, denied).await?;
        response(
            endpoint
                .post("drain/resume")
                .bearer_auth(&caller.token)
                .json(&cancel),
            status,
        )
        .await?;
        let row = rig.fields(Key::Registration(&target.runner_id)).await?;
        assert_eq!(
            (&row["control_rev"][..], &row["draining"][..]),
            ("2", "1"),
            "{reason}"
        );
        assert_eq!(rig.runner.progress().control.control_version, 2);
        if reason == "owner" {
            cache
                .hset::<_, _, _, ()>(&key, "drain_plan_id", &target.plan_id)
                .await?;
        }
        if reason == "delete" {
            sqlx::query("UPDATE scaling_plan SET operation_id=NULL WHERE plan_id=$1")
                .bind(&target.plan_id)
                .execute(rig.db.pool())
                .await?;
        }
        drop(endpoint);
        boxes.shutdown().await;
    }
    assert_eq!(rig.ledger().await?["holds"], "0");
    assert_eq!(rig.runner.progress().event_seq, 2);
    let mut interrupted = caller.clone();
    interrupted.cut_reply = Some(("drain/resume", Default::default()));
    let (two, second) = peer(&rig, interrupted.clone()).await?;
    second
        .lose_reply(&interrupted, &cancel, &drained, Intent::Cancel)
        .await?;
    drop(second);
    two.shutdown().await;
    let active = next_heartbeat(&rig, &paused, |(i, s, l)| {
        i.control_rev == 3 && i.can_create(s, l, now()) && s.accepting_start
    })
    .await?;
    assert_eq!(active.1.runner_process_id, drained.1.runner_process_id);
    assert!(active.1.heartbeat_seq > drained.1.heartbeat_seq);
    // A successor can recover the applied decision with inspect alone.
    caller
        .requests
        .retain(|(action, _)| action == "drain/inspect");
    let (three, successor) = peer(&rig, caller.clone()).await?;
    let recovered = successor
        .scaler(caller.token.clone())?
        .advance(&cancel, &active, now(), Intent::Cancel)
        .await?;
    assert_eq!(recovered, cancel.transition(Stage::Resuming, 3));
    persist_stage(&rig, &mut caller, &recovered, "resuming").await?;
    for action in ["drain/inspect", "drain/resume"] {
        caller
            .requests
            .push((action.into(), serde_json::to_vec(&recovered)?));
    }
    let (four, final_api) = peer(&rig, caller.clone()).await?;
    let decision = response(
        final_api
            .post("drain/resume")
            .bearer_auth(&caller.token)
            .json(&recovered),
        200,
    )
    .await?;
    assert_eq!(decision["control_rev"], 3);
    assert_eq!(decision["runner_accepting"], true);
    let done = final_api
        .scaler(caller.token.clone())?
        .advance(&recovered, &active, now(), Intent::Cancel)
        .await?;
    assert_eq!(done.stage, Stage::Cancelled);
    persist_stage(&rig, &mut caller, &done, "cancelled").await?;
    // No business request participates in the resume decision.
    assert_eq!(rig.runner.progress().event_seq, 2);
    assert_eq!(rig.ledger().await?["holds"], "0");
    assert_eq!(rig.record(id).await?, prior);
    paused.store(false, Ordering::Release);
    let started = response(rig.post(&format!("/{id}/start")), 200).await?;
    assert_eq!(started["status"], "running");
    let record = rig.record(id).await?;
    assert_eq!(record.3, prior.3);
    assert_eq!(record.2, prior.2 + 1);
    let fresh = response(rig.post("").json(&json!({"image":"alpine"})), 201).await?;
    assert_ne!(fresh["box_id"], created["box_id"]);
    assert_eq!(rig.runner.progress().event_seq, 4);
    response(
        first
            .post("drain/stop")
            .bearer_auth(&caller.token)
            .json(&target),
        409,
    )
    .await?;
    let row = rig.fields(Key::Registration(&target.runner_id)).await?;
    assert_eq!(row["control_rev"], "3");
    assert_eq!(row["draining"], "0");
    drop((first, successor, final_api));
    one.shutdown().await;
    three.shutdown().await;
    four.shutdown().await;
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn cancellation_needs_the_resumed_process_heartbeat() -> Test {
    cancel_stopped_runner(false).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn an_expired_drain_can_resume_but_cannot_retire() -> Test {
    cancel_stopped_runner(true).await
}

async fn cancel_stopped_runner(expired: bool) -> Test {
    let (rig, paused) = paused_runner().await?;
    let ready = native::observe(&rig, |(i, s, l)| {
        i.can_create(s, l, now()) && s.accepting_start
    })
    .await?;
    let target = Target::new(&Uuid::new_v4().to_string(), "host", &ready.0)?;
    let mut caller = executor(&target, &ready);
    plan(&rig, &target, &caller.authority).await?;
    caller
        .requests
        .push(("drain/stop".into(), serde_json::to_vec(&target)?));
    let (one, first) = peer(&rig, caller.clone()).await?;
    let writer = first.scaler(caller.token.clone())?;
    let stopped = writer
        .advance(&target, &ready, now(), Intent::Proceed)
        .await?;
    let drained = next_heartbeat(&rig, &paused, |(i, s, l)| {
        i.drain_confirmed(s, now()) && i.sample_matches(s, l, now())
    })
    .await?;
    persist_stage(&rig, &mut caller, &stopped, "draining").await?;
    if expired {
        expire_plan(&rig, &stopped).await?;
        let mut retiring = caller.clone();
        retiring
            .requests
            .push(("drain/retire".into(), serde_json::to_vec(&stopped)?));
        let (boxes, api) = peer(&rig, retiring).await?;
        response(
            api.post("drain/retire")
                .bearer_auth(&caller.token)
                .json(&stopped),
            409,
        )
        .await?;
        drop(api);
        boxes.shutdown().await;
    }
    let cancel = writer
        .advance(&stopped, &drained, now(), Intent::Cancel)
        .await?;
    assert_eq!(cancel.stage, Stage::Cancelling);
    persist_stage(&rig, &mut caller, &cancel, "cancelling").await?;
    for action in ["drain/inspect", "drain/resume"] {
        caller
            .requests
            .push((action.into(), serde_json::to_vec(&cancel)?));
    }
    let (two, second) = peer(&rig, caller.clone()).await?;
    if expired {
        let mut stale = caller.clone();
        stale.authority.valid_until_ms = now();
        let (boxes, denied) = peer(&rig, stale).await?;
        response(
            denied
                .post("drain/resume")
                .bearer_auth(&caller.token)
                .json(&cancel),
            403,
        )
        .await?;
        drop(denied);
        boxes.shutdown().await;
        response(
            second
                .post("drain/inspect")
                .bearer_auth(&caller.token)
                .json(&cancel),
            200,
        )
        .await?;
    }
    let scaler = second.scaler(caller.token.clone())?;
    let resumed = scaler
        .advance(&cancel, &drained, now(), Intent::Cancel)
        .await?;
    assert_eq!((resumed.stage, resumed.control_rev), (Stage::Resuming, 3));
    assert!(
        scaler
            .advance(&resumed, &drained, now(), Intent::Cancel)
            .await
            .is_err()
    );
    let active = next_heartbeat(&rig, &paused, |(i, s, l)| {
        i.control_rev == 3 && i.can_create(s, l, now()) && s.accepting_start
    })
    .await?;
    assert_eq!(active.1.runner_process_id, ready.1.runner_process_id);
    assert_eq!(active.1.applied_control_rev, Some(3));
    assert!(active.1.heartbeat_seq > drained.1.heartbeat_seq);
    // Replay while the primary still says cancelling, as after a lost reply.
    let replay = scaler
        .advance(&cancel, &active, now(), Intent::Cancel)
        .await?;
    assert_eq!(replay, resumed);
    persist_stage(&rig, &mut caller, &resumed, "resuming").await?;
    caller
        .requests
        .push(("drain/inspect".into(), serde_json::to_vec(&resumed)?));
    let (three, last) = peer(&rig, caller.clone()).await?;
    let settled = last
        .scaler(caller.token)?
        .advance(&resumed, &active, now(), Intent::Cancel)
        .await?;
    assert_eq!((settled.stage, settled.control_rev), (Stage::Cancelled, 3));
    let local: (u64, bool) =
        rig.sqlite()?
            .query_row("SELECT control_version,draining FROM host_meta", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?;
    assert_eq!(local, (3, false));
    assert_eq!(rig.runner.progress().event_seq, 0);
    assert_eq!(rig.ledger().await?["holds"], "0");
    assert_eq!(
        rig.fields(Key::Registration(&target.runner_id)).await?["control_rev"],
        "3"
    );
    drop((first, second, last));
    one.shutdown().await;
    two.shutdown().await;
    three.shutdown().await;
    rig.shutdown().await
}
