//! Isolated PostgreSQL + Valkey fault injections. Force only generated keys
//! across their expiry, never move the shared server's clock.
use super::*;
use cp_contracts::dispatch::{ConfirmOutcome, ConfirmResultRequest, ConfirmResultResponse};
use redis::FromRedisValue;

impl Fixture {
    async fn restart(&mut self) -> Test {
        let cfg = self.boxes.test_core().cfg.clone();
        self.boxes.shutdown().await;
        // Both endpoints were validated as local by Fixture::with_runner.
        let db = Database::connect(&std::env::var("CP_DATABASE_URL")?, &Default::default()).await?;
        self.valkey =
            Arc::new(Valkey::connect(&std::env::var("CP_VALKEY_URL")?, &Default::default()).await?);
        self.boxes = Boxes::with_workers(
            cfg,
            Uuid::new_v4(),
            db,
            self.valkey.clone(),
            |_| Arc::new(UnusedAccess),
            Self::commerce_client(&self.commerce)?,
            crate::worker::Background::with_test_clock(),
        )?;
        Ok(())
    }

    fn hold_key(&self, op: &Operation) -> Test<String> {
        let t = op.target()?;
        let id = if t.hold.is_empty() { &op.id } else { &t.hold };
        Ok(Key::Hold(&t.runner, id, op.attempt).name(&self.boxes.test_core().cfg.environment)?)
    }

    async fn ttl(&self, key: &str) -> Test<i64> {
        let value = self
            .valkey
            .eval("return redis.call('ttl',KEYS[1])", &[key], &[])
            .await?;
        Ok(i64::from_owned_redis_value(value)?)
    }

    async fn expire(&self, key: &str) -> Test {
        let value = self
            .valkey
            .eval("return redis.call('expire',KEYS[1],0)", &[key], &[])
            .await?;
        assert_eq!(i64::from_owned_redis_value(value)?, 1);
        assert_eq!(self.ttl(key).await?, -2);
        Ok(())
    }

    async fn pin_state(&self, key: &str) -> Test<(bool, bool)> {
        let value = self
            .valkey
            .eval(
                "local pending=redis.call('hget',KEYS[1],'confirmation_pin')
            local expiry=redis.call('hget',KEYS[1],'expire_after_confirmation')
            if pending and pending~=redis.call('hget',KEYS[1],'terminal') then return {-1,-1} end
            if expiry and expiry~=pending then return {-1,-1} end
            return {pending and 1 or 0,expiry and 1 or 0}",
                &[key],
                &[],
            )
            .await?;
        let (pin, expiry): (u8, u8) = FromRedisValue::from_owned_redis_value(value)?;
        Ok((pin == 1, expiry == 1))
    }

    // Expire only keys whose real Valkey TTL would elapse within the simulated
    // outage. An unexpired live hold without a TTL must remain untouched.
    async fn elapse_25h(&self, key: &str) -> Test {
        self.valkey
            .eval(
                "local remaining=redis.call('pttl',KEYS[1])
             if remaining>=0 then redis.call('pexpire',KEYS[1],remaining-90000000) end
             return 1",
                &[key],
                &[],
            )
            .await?;
        Ok(())
    }

    async fn balances(&self) -> Test<(u64, u64, u64)> {
        let key =
            Key::Ledger(&self.operation.runner).name(&self.boxes.test_core().cfg.environment)?;
        let value=self.valkey.eval("return {redis.call('hget',KEYS[1],'holds'),redis.call('hget',KEYS[1],'held_cpu_milli'),redis.call('hget',KEYS[1],'allocated_cpu_milli') or '0'}",&[&key],&[]).await?;
        Ok(FromRedisValue::from_owned_redis_value(value)?)
    }
}

async fn runner(
    reject_first: bool,
) -> Test<(
    cp_rpc::Server,
    mpsc::UnboundedReceiver<ConfirmResultRequest>,
)> {
    let (tx, rx) = mpsc::unbounded_channel();
    let reject = Arc::new(std::sync::atomic::AtomicBool::new(reject_first));
    let server =
        cp_rpc::Server::dispatch(([127, 0, 0, 1], 0).into(), Default::default(), move || {
            let tx = tx.clone();
            let reject = reject.clone();
            move |request: RunnerRequest| {
                let tx = tx.clone();
                let reject = reject.clone();
                async move {
                    let Request::ConfirmResult(request) = request.msg.unwrap() else {
                        panic!("unexpected resubmission")
                    };
                    tx.send(request).unwrap();
                    Ok(RunnerResponse {
                        msg: Some(Reply::ConfirmResult(ConfirmResultResponse {
                            outcome: if reject.swap(false, std::sync::atomic::Ordering::Relaxed) {
                                0
                            } else {
                                ConfirmOutcome::Confirmed as i32
                            },
                        })),
                    })
                }
            }
        })
        .await?;
    Ok((server, rx))
}

#[tokio::test]
#[ignore = "requires isolated CP_DATABASE_URL and CP_VALKEY_URL"]
async fn restart_settles_visible_and_recording_creates_but_waits_for_uncertain_ones() -> Test {
    let (server, mut confirms) = runner(true).await?;
    let runner = Uuid::new_v4().to_string();
    let mut f = Fixture::with_runner(Duration::from_secs(10), server.addr(), &runner).await?;
    let core = f.boxes.test_core();
    let host = core.runners.host(&runner).await?;
    let (mut first, result, e1) = f.create_hold(1).await?;
    core.ops.save(&mut first, Phase::Dispatched).await?;
    let first_body = core.complete(&mut first, &host, result, None, true).await?;
    assert_eq!(first.phase, Phase::AwaitingCapacity(1));
    let (mut second, result, e2) = f.create_hold(2).await?;
    core.ops.save(&mut second, Phase::Dispatched).await?;
    let (executed, pending) = core
        .account_delivery(&second, &host, result, None, true, true)
        .await?;
    assert_eq!(pending, Some(2));
    core.ops
        .save(&mut second, Phase::RecordingCapacity(2))
        .await?;
    second.set_response(&executed)?;
    core.lifecycle.commit_creation(&second, &executed).await?;
    f.restart().await?;
    let core = f.boxes.test_core();
    // Pausing Tokio only freezes timers. Drive the two confirmations in
    // order while the startup scan can still claim work and check leases.
    let manual = core.ops.calls.automatic_recovery.write().await;
    pause();
    fixed_time(async {
        Reconciler::recover(core.clone(), &second).await?;
        let mut outstanding = Vec::new();
        for op in [&first, &second] {
            let active = core.ops.find(&op.id).await?.unwrap();
            assert!(matches!(active.phase, Phase::AwaitingCapacity(_)));
            Reconciler::recover(core.clone(), &active).await?;
            assert_eq!(core.ops.find(&op.id).await?.unwrap(), active);
            outstanding.push(active);
        }
        assert_eq!(f.balances().await?, (2, 2000, 0));
        assert!(confirms.try_recv().is_err());
        // A suffix and a stale registration cannot acknowledge either result.
        assert_eq!(
            core.capacity
                .apply(&runner, "process", 1, 1, std::slice::from_ref(&e2))
                .await?
                .acked_seq,
            0
        );
        assert!(
            core.capacity
                .apply(&runner, "expired", 1, 1, std::slice::from_ref(&e1))
                .await
                .is_err()
        );
        assert_eq!(
            core.capacity
                .apply(&runner, "process", 1, 1, &[e1, e2])
                .await?
                .acked_seq,
            2
        );
        for op in outstanding {
            let confirmation = Reconciler::recover(core.clone(), &op).await;
            if op.id == first.id {
                assert_eq!(confirmation.unwrap_err().code, UNKNOWN.code);
                assert_eq!(confirms.recv().await.unwrap().operation_id, op.id);
                let ready = core.ops.find(&op.id).await?.unwrap();
                assert_eq!(ready.phase, Phase::Confirming);
                assert!(f.pin_state(&f.hold_key(&op)?).await?.0);
                // A peer cannot race the inline RPC by claiming its new revision.
                for bucket in crate::store::operation::BUCKETS {
                    assert!(!core.ops.due(bucket, 32).await?.contains(&ready.check_id()));
                }
                Reconciler::recover(core.clone(), &ready).await?;
            } else {
                confirmation?;
                assert_eq!(core.ops.find(&op.id).await?.unwrap().phase, Phase::Done);
            }
            let request = confirms.recv().await.unwrap();
            assert_eq!(request.operation_id, op.id);
            assert_eq!(request.result_version, op.result_version);
            assert_eq!(request.attempt_no, op.attempt);
            assert_eq!(request.org_id, op.org);
            let done = core.ops.find(&op.id).await?.unwrap();
            assert_eq!(done.phase, Phase::Done);
            let key = f.hold_key(&op)?;
            assert_eq!(f.pin_state(&key).await?, (false, false));
            assert_eq!(
                f.ttl(&key).await?,
                -1,
                "ConfirmResult must not expire a live launch"
            );
            assert_eq!(
                done.replay(&op.org, &op.hash)?,
                if op.id == first.id {
                    first_body.clone()
                } else {
                    second.body.clone()
                }
            );
            assert!(core.ops.creating(&op.org, &op.box_id).await?.is_none());
            Reconciler::recover(core.clone(), &op).await?;
        }
        assert!(confirms.try_recv().is_err());
        assert_eq!(f.balances().await?, (0, 0, 2000));
        Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
    })
    .await?;
    drop(manual);
    let (mut new, result, e3) = fixed_time(f.create_hold(3)).await?;
    let id = new.id.clone();
    fixed_time(core.ops.save(&mut new, Phase::Dispatched)).await?;
    // Recovery of an uncertain delivery must still see its own occupancy.
    fixed_time(core.ops.save(&mut new, Phase::Uncertain)).await?;
    let (tx, mut checks) = mpsc::unbounded_channel();
    {
        let mut pending =
            pin!(RECORDED_CHECKS.scope(tx, core.complete(&mut new, &host, result, None, true)));
        fixed_time(async {
            tokio::select! {
                early=&mut pending=>panic!("new Create skipped occupancy: {early:?}"),
                check=checks.recv()=>assert_eq!(check.unwrap().1,0),
            }
        })
        .await;
        let before = fixed_time(core.ops.find(&id)).await?.unwrap();
        assert_eq!(before.phase, Phase::Uncertain);
        assert!(
            fixed_time(core.lifecycle.creation(&before))
                .await?
                .is_none()
        );
        fixed_time(core.capacity.apply(&runner, "process", 1, 1, &[e3])).await?;
        tokio::time::resume();
        pending.await?;
    }
    assert_eq!(new.phase, Phase::Confirming);
    assert_eq!(f.balances().await?, (0, 0, 3000));
    f.boxes.shutdown().await;
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated CP_DATABASE_URL and CP_VALKEY_URL"]
async fn deferred_missing_hold_before_occupy_cannot_be_inferred_from_pg() -> Test {
    let (server, mut confirms) = runner(false).await?;
    let runner = Uuid::new_v4().to_string();
    let mut f = Fixture::with_runner(Duration::from_secs(10), server.addr(), &runner).await?;
    let core = f.boxes.test_core();
    let host = core.runners.host(&runner).await?;
    let (mut op, result, event) = f.create_hold(1).await?;
    core.ops.save(&mut op, Phase::Dispatched).await?;
    let body = core.complete(&mut op, &host, result, None, true).await?;
    let key = f.hold_key(&op)?;
    assert_eq!(f.ttl(&key).await?, -1, "live reservations must have no TTL");
    f.expire(&key).await?;
    f.restart().await?;
    let core = f.boxes.test_core();
    for _ in 0..3 {
        assert_eq!(
            core.capacity
                .apply(&runner, "process", 1, 1, std::slice::from_ref(&event))
                .await?
                .acked_seq,
            0
        );
        Reconciler::recover(core.clone(), &op).await?;
        let saved = core.ops.find(&op.id).await?.unwrap();
        assert_eq!(saved.phase, Phase::AwaitingCapacity(1));
        assert_eq!(saved.replay(&saved.org, &saved.hash)?, body);
        assert_eq!(f.ttl(&key).await?, -2);
        assert_eq!(f.balances().await?, (1, 1000, 0));
        assert!(confirms.try_recv().is_err());
    }
    f.boxes.shutdown().await;
    server.shutdown().await?;
    Ok(())
}

async fn release_by_command(
    f: &Fixture,
    op: &Operation,
    host: &Host,
    occupy: &CapacityEvent,
    action: Action,
) -> Test {
    let core = f.boxes.test_core();
    let mut change = f.operation.clone();
    change.action = action;
    change.box_id = op.box_id.clone();
    Core::pin(
        &mut change,
        core.lifecycle.read(&op.org, &op.box_id).await?.unwrap(),
    );
    core.ops.save(&mut change, Phase::Waiting).await?;
    core.lifecycle.intend(&change).await?;
    let Placement::Bound(_) = core.scheduler.bind(&mut change).await? else {
        panic!("change was not bound")
    };
    let released = Resources {
        disk_bytes: if action == Action::Stop {
            0
        } else {
            op.amount.disk_bytes
        },
        ..occupy.resources.unwrap()
    };
    let release = CapacityEvent {
        resources: Some(released),
        operation_id: change.id.clone(),
        kind: CapacityEventKind::Release as i32,
        hold_id: String::new(),
        event_seq: 2,
        ..occupy.clone()
    };
    let mut completed = progress(change.submit(None, String::new())?);
    let mut result = completed.decode_result()?.unwrap();
    result.runner_id = host.id.clone();
    result.occurred_at_ms = now();
    result.released = Some(released);
    completed.result = Some(result.encode_to_vec());
    let events = [occupy.clone(), release];
    for _ in 0..2 {
        assert_eq!(
            core.capacity
                .apply(&host.id, "process", 1, 1, &events)
                .await?
                .acked_seq,
            2
        );
    }
    let result = core.account(&change, host, completed, None, false).await?;
    change.set_response(&result)?;
    core.lifecycle.commit_change(&change, &result).await?;
    change.status = if action == Action::Delete { 204 } else { 200 };
    core.capacity.retire(&change).await?;
    let key = f.hold_key(&change)?;
    assert!((86390..=86400).contains(&f.ttl(&key).await?));
    f.elapse_25h(&key).await?;
    assert_eq!(f.ttl(&key).await?, -2, "the independent release may expire");
    let owner = core.lifecycle.read(&op.org, &op.box_id).await?;
    if action == Action::Stop {
        assert_eq!(owner.unwrap().state, "STOPPED");
    } else {
        assert!(owner.is_none());
    }
    Ok(())
}

async fn exit_on_runner(f: &Fixture, host: &Host, occupy: &CapacityEvent) -> Test {
    use crate::store::capacity::Run;
    let core = f.boxes.test_core();
    let exit = CapacityEvent {
        resources: Some(Resources {
            disk_bytes: 0,
            ..occupy.resources.unwrap()
        }),
        kind: CapacityEventKind::Release as i32,
        event_seq: 2,
        ..occupy.clone()
    };
    let events = [occupy.clone(), exit];
    assert_eq!(
        core.capacity
            .apply(&host.id, "process", 1, 1, &events)
            .await?
            .acked_seq,
        2
    );
    let due = core.capacity.due_exits(&host.id, 8).await?;
    assert_eq!(due.len(), 1);
    let (id, key) = due[0].split_once('|').unwrap();
    let run = Run::released(host, id)?;
    for _ in 0..2 {
        core.capacity.finish_exit(&run, &due[0], key).await?;
    }
    assert!(core.capacity.due_exits(&host.id, 8).await?.is_empty());
    Ok(())
}

async fn released_before_confirmation(action: Option<Action>, lost: bool) -> Test {
    let (server, mut confirms) = runner(false).await?;
    let runner = Uuid::new_v4().to_string();
    let mut f = Fixture::with_runner(Duration::from_secs(10), server.addr(), &runner).await?;
    let core = f.boxes.test_core();
    // The simulated outage spans the release and expiry checks. The old
    // worker must not send ConfirmResult during that interval.
    let controls = core.ops.calls.clone();
    let outage = controls.automatic_recovery.write().await;
    let host = core.runners.host(&runner).await?;
    let (mut op, result, occupy) = f.create_hold(1).await?;
    core.ops.save(&mut op, Phase::Dispatched).await?;
    let body = core.complete(&mut op, &host, result, None, true).await?;
    let key = f.hold_key(&op)?;
    assert_eq!(f.pin_state(&key).await?, (true, false));
    pause();
    if let Some(action) = action {
        fixed_time(release_by_command(&f, &op, &host, &occupy, action)).await?;
    } else {
        fixed_time(exit_on_runner(&f, &host, &occupy)).await?;
    }
    fixed_time(async {
        assert_eq!(f.balances().await?, (0, 0, 0));
        assert_eq!(f.pin_state(&key).await?, (true, true));
        assert_eq!(f.ttl(&key).await?, -1);
        f.elapse_25h(&key).await?;
        assert_eq!(f.ttl(&key).await?, -1);
        if lost {
            f.expire(&key).await?;
        }
        Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
    })
    .await?;
    tokio::time::resume();
    f.restart().await?;
    drop(outage);
    let core = f.boxes.test_core();
    let manual = core.ops.calls.automatic_recovery.write().await;
    pause();
    fixed_time(async {
        assert_eq!(
            core.capacity
                .apply(&runner, "process", 1, 1, std::slice::from_ref(&occupy))
                .await?
                .acked_seq,
            2
        );
        if lost {
            for _ in 0..3 {
                assert_eq!(
                    Reconciler::recover(core.clone(), &op)
                        .await
                        .unwrap_err()
                        .code,
                    UNKNOWN.code
                );
                assert!(confirms.try_recv().is_err());
                let pending = core.ops.creating(&op.org, &op.box_id).await?.unwrap();
                assert_eq!(pending.phase, Phase::AwaitingCapacity(1));
                assert_eq!(pending.replay(&op.org, &op.hash)?, body);
                assert_eq!(f.ttl(&key).await?, -2);
                assert_eq!(f.balances().await?, (0, 0, 0));
            }
        } else {
            // Interrupt the inline path exactly between the two durable phases.
            let host = core.runners.host(&runner).await?;
            core.settle_create(&mut op, &host, 1).await?;
            let ready = core.ops.find(&op.id).await?.unwrap();
            assert_eq!(ready.phase, Phase::Confirming);
            assert_eq!(f.pin_state(&key).await?, (true, true));
            assert_eq!(f.ttl(&key).await?, -1);
            assert!(confirms.try_recv().is_err());
            Reconciler::recover(core.clone(), &ready).await?;
            assert_eq!(confirms.recv().await.unwrap().operation_id, op.id);
            assert_eq!(f.pin_state(&key).await?, (false, false));
            assert!((86390..=86400).contains(&f.ttl(&key).await?));
            let done = core.ops.find(&op.id).await?.unwrap();
            assert_eq!(done.phase, Phase::Done);
            assert_eq!(done.replay(&op.org, &op.hash)?, body);
            // A lost Valkey retirement reply is repeatable with no new debit.
            core.capacity.retire(&ready).await?;
            assert_eq!(f.balances().await?, (0, 0, 0));
            f.elapse_25h(&key).await?;
            assert_eq!(f.ttl(&key).await?, -2);
        }
        Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
    })
    .await?;
    drop(manual);
    tokio::time::resume();
    f.boxes.shutdown().await;
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated CP_DATABASE_URL and CP_VALKEY_URL"]
async fn deferred_proof_expired_after_release_blocks_rollback_without_double_debit() -> Test {
    released_before_confirmation(Some(Action::Stop), true).await
}

#[tokio::test]
#[ignore = "requires isolated CP_DATABASE_URL and CP_VALKEY_URL"]
async fn deferred_stop_delete_and_exit_preserve_the_proof_across_a_25h_outage() -> Test {
    for action in [Some(Action::Stop), Some(Action::Delete), None] {
        released_before_confirmation(action, false).await?;
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated CP_DATABASE_URL and CP_VALKEY_URL"]
async fn deferred_crash_before_recording_capacity_replays_without_leaking_a_pin() -> Test {
    let (server, mut confirms) = runner(false).await?;
    let runner = Uuid::new_v4().to_string();
    let mut f = Fixture::with_runner(Duration::from_secs(10), server.addr(), &runner).await?;
    let core = f.boxes.test_core();
    let host = core.runners.host(&runner).await?;
    let (mut op, result, occupy) = f.create_hold(1).await?;
    core.ops.save(&mut op, Phase::Dispatched).await?;
    let (_, pending) = core
        .account_delivery(&op, &host, result.clone(), None, true, true)
        .await?;
    assert_eq!(pending, Some(1));
    let key = f.hold_key(&op)?;
    assert_eq!(f.pin_state(&key).await?, (true, false));
    // Only the terminal write landed. Replay the original Runner receipt
    // through the same completion path as an expired Dispatched operation.
    f.restart().await?;
    let core = f.boxes.test_core();
    let manual = core.ops.calls.automatic_recovery.write().await;
    let mut retry = core.ops.find(&op.id).await?.unwrap();
    assert_eq!(retry.phase, Phase::Dispatched);
    assert!(
        core.complete(&mut retry, &host, result.clone(), None, false)
            .await
            .is_err()
    );
    assert_eq!(f.pin_state(&key).await?, (true, false));
    assert_eq!(
        core.capacity
            .apply(&runner, "process", 1, 1, std::slice::from_ref(&occupy))
            .await?
            .acked_seq,
        1
    );
    core.complete(&mut retry, &host, result.clone(), None, false)
        .await?;
    assert_eq!(retry.phase, Phase::Confirming);
    pause();
    fixed_time(async {
        Reconciler::recover(core.clone(), &retry).await?;
        assert_eq!(confirms.recv().await.unwrap().operation_id, op.id);
        assert_eq!(core.ops.find(&op.id).await?.unwrap().phase, Phase::Done);
        assert_eq!(f.pin_state(&key).await?, (false, false));
        assert_eq!(f.ttl(&key).await?, -1);
        let (_, pending) = core
            .account_delivery(&op, &host, result, None, true, true)
            .await?;
        assert_eq!(pending, None);
        assert_eq!(f.pin_state(&key).await?, (false, false));
        exit_on_runner(&f, &host, &occupy).await?;
        assert!((86390..=86400).contains(&f.ttl(&key).await?));
        Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
    })
    .await?;
    drop(manual);
    tokio::time::resume();
    f.boxes.shutdown().await;
    server.shutdown().await?;
    Ok(())
}
