use super::*;

#[derive(Clone, Copy, PartialEq)]
enum Decision {
    Stop,
    Resume,
    SavedResume,
    CancelBeforeStop,
}

async fn prepare(
    rig: &Rig,
    paused: &std::sync::atomic::AtomicBool,
    decision: Decision,
) -> Test<(Executor, Target)> {
    let mut sample = native::observe(rig, |(i, s, l)| i.can_create(s, l, now())).await?;
    let mut target = Target::new(&Uuid::new_v4().to_string(), "host", &sample.0)?;
    let mut caller = executor(&target, &sample);
    plan(rig, &target, &caller.authority).await?;
    caller
        .requests
        .push(("drain/stop".into(), serde_json::to_vec(&target)?));
    let (first, endpoint) = peer(rig, caller.clone()).await?;
    let scaler = endpoint.scaler(caller.token.clone())?;
    if matches!(decision, Decision::Resume | Decision::SavedResume) {
        target = scaler
            .advance(&target, &sample, now(), Intent::Proceed)
            .await?;
        persist_stage(rig, &mut caller, &target, "draining").await?;
        paused.store(false, Ordering::Release);
        sample = native::observe(rig, |(i, s, l)| {
            i.drain_confirmed(s, now()) && i.sample_matches(s, l, now())
        })
        .await?;
        paused.store(true, Ordering::Release);
    }
    if decision != Decision::Stop {
        expire_plan(rig, &target).await?;
        target = scaler
            .advance(&target, &sample, now(), Intent::Cancel)
            .await?;
        persist_stage(rig, &mut caller, &target, "cancelling").await?;
        caller
            .requests
            .push(("drain/resume".into(), serde_json::to_vec(&target)?));
    }
    drop(endpoint);
    first.shutdown().await;
    caller
        .requests
        .push(("drain/inspect".into(), serde_json::to_vec(&target)?));
    Ok((caller, target))
}

// Disconnect only the control listener. SQLite and the heartbeat writer
// belong to the same process before and after the interrupted delivery.
async fn disconnect(rig: &mut Rig, caller: &Executor, target: &Target, action: &str) -> Test {
    let listener = rig.server.take().unwrap();
    let addr = listener.addr();
    listener.shutdown().await?;
    let (second, dispatch) = peer(rig, caller.clone()).await?;
    let failed = dispatch
        .post(action)
        .bearer_auth(&caller.token)
        .json(target)
        .send()
        .await?;
    assert!(!failed.status().is_success());
    let rev = target.control_rev + 1;
    let written = rig.fields(Key::Registration(&target.runner_id)).await?;
    assert_eq!(
        written["control_rev"],
        rev.to_string(),
        "decision missing after failed delivery"
    );
    assert_eq!(written["drain_plan_id"], target.plan_id);
    assert_eq!(rig.runner.progress().control.control_version, rev - 1);
    drop(dispatch);
    second.shutdown().await;
    rig.server = Some(rig.runner.listen(addr).await?);
    Ok(())
}

async fn interrupted(decision: Decision) -> Test {
    let (mut rig, paused) = ledger::paused_runner(
        Resources {
            cpu_milli: 4000,
            mem_mib: 8192,
            disk_bytes: 8 << 30,
        },
        format!("local-ops{}", Uuid::new_v4().simple()),
    )
    .await?;
    let (mut caller, mut target) = prepare(&rig, &paused, decision).await?;
    let (action, intent) = if decision == Decision::Stop {
        ("drain/stop", Intent::Proceed)
    } else {
        ("drain/resume", Intent::Cancel)
    };
    let rev = target.control_rev + 1;
    disconnect(&mut rig, &caller, &target, action).await?;
    if decision == Decision::SavedResume {
        target = target.transition(Stage::Resuming, rev);
        persist_stage(&rig, &mut caller, &target, "resuming").await?;
        for name in ["drain/inspect", "drain/resume"] {
            caller
                .requests
                .push((name.into(), serde_json::to_vec(&target)?));
        }
    }
    paused.store(false, Ordering::Release);
    let behind = native::observe(&rig, |(i, s, l)| {
        s.heartbeat_seq > l.applied_snapshot_seq && i.route_until_ms == s.heartbeat_valid_until_ms
    })
    .await?;
    paused.store(true, Ordering::Release);
    assert_eq!(behind.1.applied_control_rev, Some(rev - 1));
    assert!(!behind.0.sample_matches(&behind.1, &behind.2, now()));
    assert!(!behind.0.can_create(&behind.1, &behind.2, now()));
    if decision == Decision::Resume {
        let mut blocked = caller.clone();
        blocked.authority.other_stops_cleared = false;
        let (boxes, denied) = peer(&rig, blocked).await?;
        response(
            denied.post(action).bearer_auth(&caller.token).json(&target),
            503,
        )
        .await?;
        drop(denied);
        boxes.shutdown().await;
    }
    let (third, successor) = peer(&rig, caller.clone()).await?;
    response(
        successor
            .post("drain/inspect")
            .bearer_auth(&caller.token)
            .json(&target),
        503,
    )
    .await?;
    assert_eq!(rig.runner.progress().control.control_version, rev - 1);
    let api = successor.scaler(caller.token.clone())?;
    assert_eq!(
        api.advance(&target, &behind, now(), Intent::Hold).await?,
        target
    );
    for case in 0..6 {
        let mut stale = behind.clone();
        match case {
            0 => stale.1.applied_control_rev = Some(rev - 2),
            1 => stale.1.runner_process_id = Uuid::new_v4().to_string(),
            2 => stale.1.stream_epoch += 1,
            3 => stale.2.applied_through += 1,
            4 => stale.0.route_until_ms = now(),
            _ => stale.1.retiring = true,
        }
        assert!(api.advance(&target, &stale, now(), intent).await.is_err());
    }
    assert_eq!(rig.runner.progress().control.control_version, rev - 1);
    let retry = api.advance(&target, &behind, now(), intent).await;
    assert!(
        retry.is_ok(),
        "could not deliver the saved revision: {retry:?}"
    );
    assert_eq!(retry?, target, "a retry alone cannot advance the plan");
    let local: (u64, bool) = rig.sqlite()?.query_row(
        "SELECT control_version,draining FROM host_meta",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    assert_eq!(local, (rev, decision == Decision::Stop));
    assert_eq!(
        rig.ledger().await?["revision"],
        behind.2.revision.to_string()
    );
    assert_eq!(
        rig.fields(Key::Registration(&target.runner_id)).await?["control_rev"],
        rev.to_string()
    );

    paused.store(false, Ordering::Release);
    let applied = native::observe(&rig, |(i, s, l)| {
        s.applied_control_rev == Some(rev) && i.sample_matches(s, l, now())
    })
    .await?;
    let next = api.advance(&target, &applied, now(), intent).await?;
    if decision == Decision::Stop {
        assert_eq!(next, target.transition(Stage::Draining, rev));
    } else if decision == Decision::SavedResume {
        assert_eq!(next, target.transition(Stage::Cancelled, rev));
    } else {
        assert_eq!(next, target.transition(Stage::Resuming, rev));
        persist_stage(&rig, &mut caller, &next, "resuming").await?;
        caller
            .requests
            .push(("drain/inspect".into(), serde_json::to_vec(&next)?));
        let (last, reader) = peer(&rig, caller.clone()).await?;
        let done = reader
            .scaler(caller.token)?
            .advance(&next, &applied, now(), intent)
            .await?;
        assert_eq!(done, next.transition(Stage::Cancelled, rev));
        drop(reader);
        last.shutdown().await;
    }
    drop(successor);
    third.shutdown().await;
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn retry_an_undelivered_stop() -> Test {
    interrupted(Decision::Stop).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn retry_an_undelivered_resume() -> Test {
    interrupted(Decision::Resume).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn resuming_can_only_repeat_the_saved_revision() -> Test {
    interrupted(Decision::SavedResume).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn retry_a_cancellation_that_expired_before_stop() -> Test {
    interrupted(Decision::CancelBeforeStop).await
}
