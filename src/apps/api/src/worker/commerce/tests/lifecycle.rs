use super::*;
use crate::{
    Action,
    store::{
        lifecycle::LifecycleStore,
        operation::{Operation, Phase},
    },
};
use cp_contracts::dispatch::{ExecutionOutcome, ExecutionResult};
use std::time::Instant;

pub(super) async fn transition_at(
    f: &Fixture,
    action: Action,
    id: i64,
) -> Test<(Operation, ExecutionResult)> {
    let box_id = format!("{id:012x}");
    let (org, runner, epoch, box_op_seq, instance): (String, String, i64, i64, String) =
        sqlx::query_as(
            "SELECT org_id::text,runner_id::text,run_epoch,box_op_seq,instance_id
         FROM box_lifecycle WHERE box_id=$1",
        )
        .bind(&box_id)
        .fetch_one(f.db.pool())
        .await?;
    let op = Operation {
        image: None,
        org,
        id: Uuid::new_v4().to_string(),
        hash: "hash".into(),
        pod: "api".into(),
        box_id,
        action,
        rev: 1,
        phase: Phase::Dispatched,
        deadline: crate::now() + 5_000,
        queue_deadline: 0,
        round_id: 1,
        attempt: 1,
        target: None,
        amount: Default::default(),
        required_caps: vec![],
        creation: format!("a{id}"),
        owner: 1,
        runner,
        box_op_seq: box_op_seq as u64 + 1,
        instance,
        epoch: epoch as u64,
        body: Value::Null,
        status: 0,
        result_version: 0,
        keyed: false,
        quota_hold_id: None,
        denial: None,
        recovery: None,
        cleanup_alerted_at: None,
    };
    let result = ExecutionResult {
        org_id: op.org.clone(),
        operation_id: op.id.clone(),
        attempt_no: 1,
        box_id: op.box_id.clone(),
        runner_id: op.runner.clone(),
        run_epoch: op.epoch + u64::from(action == Action::Start),
        instance_id: op.instance.clone(),
        result_id: Uuid::new_v4().to_string(),
        wire_version: 1,
        result_version: 1,
        box_op_seq: op.box_op_seq,
        outcome: ExecutionOutcome::Succeeded as i32,
        ..Default::default()
    };
    Ok((op, result))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated CP_DATABASE_URL"]
async fn stop_waiting_for_the_daily_writer_uses_its_new_boundary() -> Test {
    overlap(Action::Stop, 1, "east", "STOPPED").await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated CP_DATABASE_URL"]
async fn start_and_delete_after_daily_settlement_use_their_original_allocations() -> Test {
    overlap(Action::Start, 2, "west", "STARTED").await?;
    overlap(Action::Delete, 1, "east", "DESTROYED").await
}

#[tokio::test]
#[ignore = "requires isolated CP_DATABASE_URL"]
async fn cleanup_of_a_running_box_closes_compute_and_restores_the_snapshot() -> Test {
    cleanup(1, "east", 1125, 1025).await
}

#[tokio::test]
#[ignore = "requires isolated CP_DATABASE_URL"]
async fn cleanup_of_a_stopped_box_closes_only_retained_disk() -> Test {
    cleanup(2, "west", 0, 0).await
}

async fn cleanup(id: i64, region: &str, cpu: i64, mem: i64) -> Test {
    let f = Fixture::start().await?;
    let store = LifecycleStore::primary(f.db.clone(), region.into(), 8)?;
    f.boxes(id..=id, 86_500_000).await?;
    f.boxes(3..=3, 1_000).await?;
    assert_eq!(f.usage.snapshot().await?.open.len(), 2);
    let (delete, mut failure) = transition_at(&f, Action::Delete, id).await?;
    failure.outcome = ExecutionOutcome::Failed as i32;
    failure.error_code = "REMOVE_FAILED".into();
    failure.residual = Some(cp_contracts::dispatch::Residual {
        instance_retained: true,
        retained_disk_bytes: 11 << 30,
    });
    store.intend(&delete).await?;
    store.commit_change(&delete, &failure).await?;
    assert!(f.usage.snapshot().await.is_err());
    assert!(!f.usage.drained(&delete.runner).await?);
    assert_eq!(f.usage.rollover().await?, 0);
    assert_eq!(f.usage.backlog().await?.0, 0);

    let (mut cleanup, mut success) = transition_at(&f, Action::Delete, id).await?;
    cleanup.id = format!("{}-cleanup", delete.id);
    cleanup.phase = Phase::Cleaning;
    success.operation_id.clone_from(&cleanup.id);
    store.plan_cleanup(&delete, &cleanup).await?;
    sqlx::query("ALTER TABLE usage_outbox ADD CONSTRAINT reject_cleanup CHECK (false)")
        .execute(f.db.pool())
        .await?;
    assert!(store.commit_change(&cleanup, &success).await.is_err());
    assert!(store.has_intent(&cleanup).await?);
    assert!(f.usage.snapshot().await.is_err());
    assert_eq!(f.usage.backlog().await?.0, 0);
    sqlx::query("ALTER TABLE usage_outbox DROP CONSTRAINT reject_cleanup")
        .execute(f.db.pool())
        .await?;
    tokio::try_join!(
        store.commit_change(&cleanup, &success),
        store.commit_change(&cleanup, &success)
    )
    .expect("confirmed cleanup must close the open allocation");
    store.commit_change(&cleanup, &success).await?;
    assert_eq!(store.committed(&delete).await?.unwrap().result, failure);
    assert_eq!(store.committed(&cleanup).await?.unwrap().result, success);
    assert!(f.usage.drained(&delete.runner).await?);
    let periods = sqlx::query_as::<_, (i64, i64, i64, i64, bool)>(
        "SELECT u.run_epoch,u.cpu_milli,u.mem_mib,u.disk_bytes,
                b.state='DESTROYED' AND b.usage_start_ms IS NULL AND b.usage_closed_ms=u.end_ms
                AND u.start_ms=floor(extract(epoch FROM b.created_at)*1000)::bigint
         FROM usage_outbox u JOIN box_lifecycle b USING(box_id) WHERE u.box_id=$1",
    )
    .bind(&delete.box_id)
    .fetch_all(f.db.pool())
    .await?;
    assert_eq!(periods, [(1, cpu, mem, 11 << 30, true)]);
    let mut server = recorder::Server::start(|_| recorder::reply(200, "{}")).await;
    let worker = f.worker(&server.url)?;
    worker.snapshot().await?;
    let (_, snapshot) = server.next().await;
    let data: Value = serde_json::from_slice(snapshot.body())?;
    let allocations = data["allocations"].as_array().unwrap();
    assert_eq!(allocations.len(), 1);
    assert_eq!(allocations[0]["boxId"], "000000000003");
    worker.deliver().await?;
    let (_, request) = server.next().await;
    let data: Value = serde_json::from_slice(request.body())?;
    let events = data["events"].as_array().unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["boxId"], delete.box_id);
    assert_eq!(f.usage.backlog().await?.0, 0);
    worker.client.close().await?;
    store.close().await;
    f.finish().await
}

pub(super) async fn daily_in_progress(
    f: &Fixture,
) -> Test<tokio::task::JoinHandle<Result<i64, sqlx::Error>>> {
    // Stretch the daily write only. Check pg_stat_activity to prove the
    // UPDATE actually owns this row before admitting the concurrent change.
    sqlx::raw_sql(
        "CREATE FUNCTION delay_rollover() RETURNS trigger LANGUAGE plpgsql AS $$
            BEGIN PERFORM pg_sleep(0.25); RETURN NEW; END $$;
         CREATE TRIGGER slow_rollover BEFORE UPDATE ON box_lifecycle
            FOR EACH ROW WHEN (NEW.box_op_seq=OLD.box_op_seq)
            EXECUTE FUNCTION delay_rollover();",
    )
    .execute(f.db.pool())
    .await?;
    let daily = f.usage.clone();
    let roll = tokio::spawn(async move { daily.rollover().await });
    timeout(Duration::from_secs(3), async {
        while !sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT FROM pg_stat_activity a JOIN pg_locks l ON l.pid=a.pid
             WHERE l.relation='box_lifecycle'::regclass AND a.wait_event='PgSleep')",
        )
        .fetch_one(f.db.pool())
        .await?
        {
            sleep(Duration::from_millis(2)).await;
        }
        Test::Ok(())
    })
    .await??;
    Ok(roll)
}

async fn overlap(action: Action, id: i64, region: &str, state: &str) -> Test {
    let f = Fixture::start().await?;
    let lifecycle = LifecycleStore::primary(f.db.clone(), region.into(), 8)?;
    f.boxes(id..=id, 86_500_000).await?;
    let (op, result) = transition_at(&f, action, id).await?;
    let roll = daily_in_progress(&f).await?;
    lifecycle.intend(&op).await?;
    let at = Instant::now();
    let committed = lifecycle.commit_change(&op, &result).await;
    eprintln!(
        "{action:?} overlapping a 250ms injected delay waited {:?}",
        at.elapsed()
    );
    assert_eq!(roll.await??, 1);
    committed?;
    let intervals: Vec<(i64, i64, i64)> =
        sqlx::query_as("SELECT start_ms,end_ms,cpu_milli FROM usage_outbox ORDER BY start_ms")
            .fetch_all(f.db.pool())
            .await?;
    assert_eq!(intervals.len(), 2);
    assert_eq!(intervals[0].1, intervals[1].0);
    let current: (Option<i64>, String, i64) =
        sqlx::query_as("SELECT usage_start_ms,state,box_op_seq FROM box_lifecycle")
            .fetch_one(f.db.pool())
            .await?;
    assert_eq!(
        current,
        (
            (action != Action::Delete).then_some(intervals[1].1),
            state.into(),
            2
        )
    );
    assert!(
        intervals
            .iter()
            .all(|r| r.2 == if action == Action::Start { 0 } else { 1125 })
    );
    assert_eq!(f.usage.drained(&op.runner).await?, action == Action::Delete);
    lifecycle.close().await;
    f.finish().await
}

#[tokio::test]
#[ignore = "requires isolated CP_DATABASE_URL"]
async fn an_outbox_rejection_rolls_back_the_transition_and_a_gap_blocks_retirement() -> Test {
    let f = Fixture::start().await?;
    let lifecycle = LifecycleStore::primary(f.db.clone(), "east".into(), 8)?;
    f.boxes(1..=1, 86_500_000).await?;
    let (stop, result) = transition_at(&f, Action::Stop, 1).await?;
    lifecycle.intend(&stop).await?;
    assert_eq!(f.usage.rollover().await?, 0);
    sqlx::query("ALTER TABLE usage_outbox ADD CONSTRAINT fail_insertion CHECK (false)")
        .execute(f.db.pool())
        .await?;
    assert!(lifecycle.commit_change(&stop, &result).await.is_err());
    assert!(lifecycle.has_intent(&stop).await?);
    let row: (String, i64) = sqlx::query_as("SELECT state,box_op_seq FROM box_lifecycle")
        .fetch_one(f.db.pool())
        .await?;
    assert_eq!(row, ("STARTED".into(), 1));
    assert_eq!(f.usage.backlog().await?.0, 0);
    sqlx::query("ALTER TABLE usage_outbox DROP CONSTRAINT fail_insertion")
        .execute(f.db.pool())
        .await?;
    lifecycle.commit_change(&stop, &result).await?;
    lifecycle.commit_change(&stop, &result).await?;
    assert!(lifecycle.has_dependents(&stop.runner).await?);
    assert_eq!(f.usage.backlog().await?.0, 1);
    for action in [Action::Start, Action::Delete] {
        let (op, result) = transition_at(&f, action, 1).await?;
        lifecycle.intend(&op).await?;
        lifecycle.commit_change(&op, &result).await?;
    }
    assert!(!lifecycle.has_dependents(&stop.runner).await?);
    assert_eq!(f.usage.backlog().await?.0, 3);
    sqlx::query("DELETE FROM usage_outbox WHERE cpu_milli=0")
        .execute(f.db.pool())
        .await?;
    assert!(lifecycle.has_dependents(&stop.runner).await?);
    lifecycle.close().await;
    f.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated CP_DATABASE_URL"]
async fn lifecycle_latency_alongside_due_batches() -> Test {
    let f = Fixture::start().await?;
    let lifecycle = LifecycleStore::primary(f.db.clone(), "east".into(), 8)?;
    let mut timings = [Vec::new(), Vec::new()];
    let mut daily_first = 0;
    let rounds = std::env::var("CP_COMMERCE_STOP_ROUNDS").map_or(Ok(120), |s| s.parse::<i64>())?;
    assert!((1..=10_000).contains(&rounds));
    for batch in 0..rounds {
        let first = batch * ROLLOVER_BATCH + 1;
        f.boxes(first..=first + ROLLOVER_BATCH - 1, 86_500_000)
            .await?;
        let change = |op: Operation, result: ExecutionResult| {
            let lifecycle = &lifecycle;
            async move {
                let start = Instant::now();
                lifecycle.intend(&op).await?;
                lifecycle.commit_change(&op, &result).await?;
                Test::Ok(start.elapsed().as_micros())
            }
        };
        let (op, result) = transition_at(&f, Action::Stop, first).await?;
        let (daily, stop) = tokio::join!(biased; f.usage.rollover(),change(op,result));
        let count = daily?;
        assert!((ROLLOVER_BATCH - 1..=ROLLOVER_BATCH).contains(&count));
        daily_first += i64::from(count == ROLLOVER_BATCH);
        timings[1].push(stop?);
        let (op, result) = transition_at(&f, Action::Stop, first + 2).await?;
        timings[0].push(change(op, result).await?);
    }
    for (label, mut times) in ["baseline", "concurrent"].into_iter().zip(timings) {
        times.sort_unstable();
        eprintln!(
            "Stop intent+commit {label} samples={} daily_batch={} daily_first={daily_first} p50_us={} p99_us={} max_us={}",
            times.len(),
            ROLLOVER_BATCH,
            times[times.len() / 2],
            times[times.len() * 99 / 100],
            times.last().unwrap()
        );
    }
    let verified:(i64,i64)=sqlx::query_as(
        "SELECT count(*),count(*) FILTER(WHERE b.state='STOPPED' AND b.usage_start_ms=u.last_ms
          AND floor(extract(epoch FROM b.created_at)*1000)::bigint=u.first_ms
          AND u.duration=u.last_ms-u.first_ms) FROM box_lifecycle b
         JOIN (SELECT box_id,min(start_ms) AS first_ms,max(end_ms) AS last_ms,sum(end_ms-start_ms) AS duration
               FROM usage_outbox GROUP BY box_id) u USING(box_id) WHERE b.box_op_seq=2"
    ).fetch_one(f.db.pool()).await?;
    assert_eq!(verified, (2 * rounds, 2 * rounds));
    lifecycle.close().await;
    f.finish().await
}
