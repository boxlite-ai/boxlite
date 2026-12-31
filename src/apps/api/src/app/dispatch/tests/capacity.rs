use super::*;
use crate::store::operation::Target;
use cp_contracts::dispatch::{CapacityEvent, CapacityEventKind};

impl Fixture {
    async fn create_hold(&self, seq: u64) -> Test<(Operation, OperationProgress, CapacityEvent)> {
        let mut op = self.operation.clone();
        op.action = Action::Create;
        op.amount.disk_bytes = 10 << 30;
        op.attempt = 1;
        op.id = Uuid::new_v4().simple().to_string();
        // box_lifecycle has a global 12-character primary key. Preserve the
        // operation bucket without reusing a Box whenever a journal starts at 1.
        op.box_id = op.id[..12].to_owned();
        op.body = serde_json::json!({"box_id":&op.box_id});
        op.epoch = 0;
        op.box_op_seq = 1;
        op.target = Some(Target {
            runner: op.runner.clone(),
            process: "process".into(),
            stream: 1,
            ledger: 1,
            acked_before: 0,
            revision: 1,
            heartbeat: 1,
            policy_version: 1,
            control_rev: 1,
            token: Uuid::new_v4().to_string(),
            hold: Uuid::new_v4().to_string(),
        });
        let env = &self.boxes.test_core().cfg.environment;
        let t = op.target()?;
        let key = Key::Hold(&t.runner, &t.hold, 1).name(env)?;
        let ledger = Key::Ledger(&t.runner).name(env)?;
        self.valkey
            .eval(
                "redis.call('hsetnx',KEYS[2],'uncovered_count','0')
             redis.call('hincrby',KEYS[2],'holds',1)
             redis.call('hincrby',KEYS[2],'held_cpu_milli',1000)
             redis.call('hincrby',KEYS[2],'held_mem_mib',128)
             return redis.call('hset',KEYS[1],'state','bound','token',ARGV[1],'process','process',
                'kind','Create','op',ARGV[2],'org',ARGV[3],'box',ARGV[4],'hold',ARGV[5],
                'owner','1','run','1','cpu','1000','mem','128','disk',ARGV[6])",
                &[&key, &ledger],
                &[
                    &t.token,
                    &op.id,
                    &op.org,
                    &op.box_id,
                    &t.hold,
                    &op.amount.disk_bytes.to_string(),
                ],
            )
            .await?;
        let event = CapacityEvent {
            runner_id: t.runner.clone(),
            runner_process_id: t.process.clone(),
            stream_epoch: t.stream,
            ledger_epoch: t.ledger,
            event_seq: seq,
            org_id: op.org.clone(),
            operation_id: op.id.clone(),
            box_id: op.box_id.clone(),
            attempt_no: 1,
            hold_id: t.hold.clone(),
            kind: CapacityEventKind::Occupy as i32,
            resources: Some(Resources {
                cpu_milli: 1000,
                mem_mib: 128,
                disk_bytes: op.amount.disk_bytes,
            }),
        };
        let result = ExecutionResult {
            runner_id: t.runner.clone(),
            runner_process_id: t.process.clone(),
            org_id: op.org.clone(),
            operation_id: op.id.clone(),
            attempt_no: 1,
            box_id: op.box_id.clone(),
            wire_version: 1,
            result_version: 1,
            occurred_at_ms: now(),
            result_id: format!("result-{seq}"),
            instance_id: format!("instance-{seq}"),
            outcome: ExecutionOutcome::Succeeded as i32,
            run_epoch: 1,
            box_op_seq: 1,
            ..Default::default()
        };
        let delivered = OperationProgress {
            receipt: Some(AdmissionReceipt {
                event_seq: seq,
                org_id: op.org.clone(),
                operation_id: op.id.clone(),
                attempt_no: 1,
                outcome: AdmissionOutcome::Accepted as i32,
                ..Default::default()
            }),
            result: Some(result.encode_to_vec()),
        };
        Ok((op, delivered, event))
    }
}

#[tokio::test]
#[ignore = "requires isolated CP_DATABASE_URL and CP_VALKEY_URL"]
async fn common_prefix_replays_after_gap_and_rechecks_every_waiter() -> Test {
    let f = Fixture::new(Duration::from_secs(60), "127.0.0.1:9000".parse()?).await?;
    let core = f.boxes.test_core();
    let host = core.runners.host("runner").await?;
    let (first, p1, e1) = f.create_hold(1).await?;
    let (second, p2, e2) = f.create_hold(2).await?;
    let (third, p3, e3) = f.create_hold(3).await?;
    let prefix = Attached::new(vec![e1, e2, e3]);
    let journal = core.capacity.journals.session(&host);
    let (tx, mut rx) = mpsc::unbounded_channel();
    pause();
    let mut waiting = pin!(RECORDED_CHECKS.scope(tx, async {
        tokio::join!(
            core.account(&second, &host, p2, Some(&prefix), true),
            core.account(&third, &host, p3, Some(&prefix), true)
        )
    }));
    fixed_time(async {
        for _ in 0..2 {
            tokio::select! {
                result=&mut waiting=>panic!("unexpected early completion {result:?}"),
                check=rx.recv()=>assert_eq!(check.unwrap().1,0),
            }
        }
        tokio::select! {
            result=&mut waiting=>panic!("unexpected early completion {result:?}"),
            ack=prefix.apply(&core.capacity, &host, 3)=>assert_eq!(ack.unwrap(),0),
        }
        assert!(futures::poll!(&mut waiting).is_pending());
    })
    .await;
    assert_eq!(journal.through(), 0);
    // Invalidate one waiting receipt, without changing the contiguous OCCUPY prefix.
    let stale = Key::Hold("runner", &third.target()?.hold, 1).name(&core.cfg.environment)?;
    fixed_time(f.valkey.eval(
        "return redis.call('hset',KEYS[1],'token','new')",
        &[&stale],
        &[],
    ))
    .await?;
    fixed_time(core.account(&first, &host, p1, Some(&prefix), true)).await?;
    let (ready, stale) = fixed_time(&mut waiting).await;
    assert!(ready.is_ok());
    assert_eq!(stale.unwrap_err().code, UNKNOWN.code);
    assert_eq!(journal.through(), 3);
    assert_eq!(fixed_time(prefix.apply(&core.capacity, &host, 1)).await?, 3);
    assert!(rx.try_recv().is_err(), "waiting must not rewrite evidence");
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated CP_DATABASE_URL and CP_VALKEY_URL"]
async fn remote_ack_uses_interval_fallback_without_rewriting_terminal() -> Test {
    let interval = Duration::from_millis(137);
    let f = Fixture::new(interval, "127.0.0.1:9000".parse()?).await?;
    let core = f.boxes.test_core();
    let host = core.runners.host("runner").await?;
    let (op, result, event) = f.create_hold(1).await?;
    let mut remote = core.capacity.clone();
    remote.journals = Default::default();
    let (tx, mut rx) = mpsc::unbounded_channel();
    pause();
    let mut waiting = pin!(RECORDED_CHECKS.scope(tx, core.account(&op, &host, result, None, true)));
    fixed_time(async {
        tokio::select! {
            result=&mut waiting=>panic!("unexpected early completion {result:?}"),
            check=rx.recv()=>assert_eq!(check.unwrap().1,0),
        }
    })
    .await;
    assert_eq!(
        fixed_time(remote.apply(&host.id, &host.process, 1, 1, &[event]))
            .await?
            .acked_seq,
        1
    );
    assert!(futures::poll!(&mut waiting).is_pending());
    advance(interval + Duration::from_millis(1)).await;
    assert!(fixed_time(&mut waiting).await.is_ok());
    assert!(rx.try_recv().is_err());
    Ok(())
}

use crate::worker::reconcile::Reconciler;

#[tokio::test]
#[ignore = "requires isolated CP_DATABASE_URL and CP_VALKEY_URL"]
async fn deferred_recovers_crash_after_primary_commit_and_rejects_false_ack() -> Test {
    let runner = Uuid::new_v4().to_string();
    let f = Fixture::with_runner(
        Duration::from_millis(25),
        "127.0.0.1:9000".parse()?,
        &runner,
    )
    .await?;
    let core = f.boxes.test_core();
    let host = core.runners.host(&runner).await?;
    let (mut op, result, event) = f.create_hold(1).await?;
    core.ops.save(&mut op, Phase::Dispatched).await?;
    let (executed, deferred) = core
        .account_delivery(&op, &host, result, None, true, true)
        .await?;
    assert_eq!(deferred, Some(1));
    core.ops.save(&mut op, Phase::RecordingCapacity(1)).await?;
    op.set_response(&executed)?;
    core.lifecycle.commit_creation(&op, &executed).await?;
    // Crash before persisting a 201. A fresh worker must recover the pending
    // state, not take the usual PG fast path to ConfirmResult.
    Reconciler::recover(core.clone(), &op).await?;
    let mut recovered = core.ops.find(&op.id).await?.unwrap();
    assert_eq!(recovered.phase, Phase::AwaitingCapacity(1));
    assert_eq!(recovered.replay(&op.org, &op.hash)?, op.body);
    let mut false_ack = host.clone();
    false_ack.position.acked_seq = 100;
    assert!(
        core.settle_create(&mut recovered, &false_ack, 1)
            .await
            .is_err()
    );
    assert_eq!(recovered.phase, Phase::AwaitingCapacity(1));
    pause();
    fixed_time(core.capacity.apply(&runner, "process", 1, 1, &[event])).await?;
    // An unreachable Runner leaves the durable confirmation for a peer.
    assert!(
        fixed_time(Reconciler::recover(core.clone(), &recovered))
            .await
            .is_err()
    );
    assert_eq!(
        fixed_time(core.ops.find(&op.id)).await?.unwrap().phase,
        Phase::Confirming
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated CP_DATABASE_URL and CP_VALKEY_URL"]
async fn deferred_immediate_stop_and_delete_do_not_release_a_missing_occupy() -> Test {
    for action in [Action::Stop, Action::Delete] {
        let runner = Uuid::new_v4().to_string();
        let f = Fixture::with_runner(
            Duration::from_millis(25),
            "127.0.0.1:9000".parse()?,
            &runner,
        )
        .await?;
        let core = f.boxes.test_core();
        let host = core.runners.host(&runner).await?;
        let (mut op, result, occupy) = f.create_hold(1).await?;
        core.ops.save(&mut op, Phase::Dispatched).await?;
        let body = core.complete(&mut op, &host, result, None, true).await?;
        assert_eq!(op.phase, Phase::AwaitingCapacity(1));
        assert_eq!(op.status, 201);
        let mut follow = f.operation.clone();
        follow.action = action;
        let owner = core.lifecycle.read(&op.org, &op.box_id).await?.unwrap();
        follow.box_id = op.box_id.clone();
        Core::pin(&mut follow, owner);
        core.ops.save(&mut follow, Phase::Waiting).await?;
        core.lifecycle.intend(&follow).await?;
        let Placement::Bound(_) = core.scheduler.bind(&mut follow).await? else {
            panic!("missing lifecycle binding")
        };
        let release = CapacityEvent {
            resources: Some(Resources {
                disk_bytes: if action == Action::Delete {
                    op.amount.disk_bytes
                } else {
                    0
                },
                ..occupy.resources.unwrap()
            }),
            operation_id: follow.id.clone(),
            kind: CapacityEventKind::Release as i32,
            hold_id: String::new(),
            event_seq: 2,
            ..occupy.clone()
        };
        pause();
        let apply = |events: Vec<CapacityEvent>| {
            let runner = &runner;
            async move { core.capacity.apply(runner, "process", 1, 1, &events).await }
        };
        assert_eq!(fixed_time(apply(vec![release.clone()])).await?.acked_seq, 0);
        assert_eq!(
            fixed_time(apply(vec![occupy.clone(), release.clone()]))
                .await?
                .acked_seq,
            2
        );
        assert_eq!(fixed_time(apply(vec![occupy, release])).await?.acked_seq, 2);
        assert!(
            fixed_time(Reconciler::recover(core.clone(), &op))
                .await
                .is_err()
        );
        let saved = fixed_time(core.ops.find(&op.id)).await?.unwrap();
        assert_eq!(saved.phase, Phase::Confirming);
        assert_eq!(saved.replay(&op.org, &op.hash)?, body);
        tokio::time::resume();
    }
    Ok(())
}

mod recovery;
