use super::{
    Fixture, Test,
    lifecycle::{daily_in_progress, transition_at},
};
use crate::{
    Action,
    store::{capacity::Run, lifecycle::LifecycleStore, operation::Operation, runner::Host},
};
use cp_contracts::dispatch::{CapacityPosition, ExecutionOutcome, Residual};

async fn origin(f: &Fixture, op: &Operation) -> Test<Host> {
    let proof = serde_json::json!({
        "stream": 4, "ledger": 2,
        "amount": {"cpu_milli": 1125, "memory_mib": 1025, "disk_bytes": 11_u64 << 30}
    });
    sqlx::query("UPDATE box_lifecycle SET creation_response=$1 WHERE box_id=$2")
        .bind(serde_json::to_vec(&proof)?)
        .bind(&op.box_id)
        .execute(f.db.pool())
        .await?;
    Ok(Host {
        id: op.runner.clone(),
        addr: ([127, 0, 0, 1], 0).into(),
        process: "runner".into(),
        position: CapacityPosition {
            stream_epoch: 4,
            ledger_epoch: 2,
            ..Default::default()
        },
        control: Default::default(),
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated CP_DATABASE_URL"]
async fn exit_competing_with_rollover_closes_only_the_remainder() -> Test {
    let f = Fixture::start().await?;
    let store = LifecycleStore::primary(f.db.clone(), "east".into(), 8)?;
    f.boxes(1..=1, 86_500_000).await?;
    let (op, _) = transition_at(&f, Action::Stop, 1).await?;
    let host = origin(&f, &op).await?;
    let run = Run {
        org: &op.org,
        id: &op.box_id,
        runner: &op.runner,
        owner: op.owner,
        epoch: op.epoch,
    };
    let original = f.usage.snapshot().await?.open[0].start_at_ms;
    let old = store.observation(&run, &host, None).await?.unwrap();
    let daily = daily_in_progress(&f).await?;
    let first = store.record_observation(&run, &old, "STOPPED").await;
    assert_eq!(daily.await??, 1);
    if first.is_err() {
        let retry = store.observation(&run, &host, None).await?.unwrap();
        store.record_observation(&run, &retry, "STOPPED").await?;
    }
    assert!(
        store
            .record_observation(&run, &old, "STOPPED")
            .await
            .is_err()
    );
    let periods: Vec<(i64, i64, i64)> =
        sqlx::query_as("SELECT start_ms,end_ms,cpu_milli FROM usage_outbox ORDER BY start_ms")
            .fetch_all(f.db.pool())
            .await?;
    assert_eq!(
        periods.len(),
        2,
        "rollover and exit each close their own interval"
    );
    assert_eq!(periods[0], (original, periods[1].0, 1125));
    let open = f.usage.snapshot().await?.open;
    assert_eq!(periods[1].1, open[0].start_at_ms);
    assert_eq!(periods[1].2, 1125);
    assert_eq!((open[0].cpu, open[0].mem, open[0].disk), (0., 0., 11.));
    store.close().await;
    f.finish().await
}

#[tokio::test]
#[ignore = "requires isolated CP_DATABASE_URL"]
async fn a_failed_start_verified_running_reopens_compute_and_the_snapshot() -> Test {
    let f = Fixture::start().await?;
    let store = LifecycleStore::primary(f.db.clone(), "west".into(), 8)?;
    f.boxes(2..=2, 86_500_000).await?;
    let (op, mut failure) = transition_at(&f, Action::Start, 2).await?;
    let host = origin(&f, &op).await?;
    let original = f.usage.snapshot().await?.open[0].start_at_ms;
    failure.outcome = ExecutionOutcome::Failed as i32;
    failure.error_code = "INSTANCE_NOT_FOUND".into();
    failure.residual = Some(Residual {
        instance_retained: true,
        retained_disk_bytes: 0,
    });
    store.intend(&op).await?;
    store.commit_change(&op, &failure).await?;
    assert!(f.usage.snapshot().await.is_err());
    assert_eq!(f.usage.rollover().await?, 0);
    let run = Run {
        org: &op.org,
        id: &op.box_id,
        runner: &op.runner,
        owner: op.owner,
        epoch: failure.run_epoch,
    };
    let old = store.observation(&run, &host, Some(&op)).await?.unwrap();
    store.record_observation(&run, &old, "STARTED").await?;
    let open = f.usage.snapshot().await?.open;
    assert_eq!(
        (open[0].cpu, open[0].mem, open[0].disk),
        (1.125, 1025. / 1024., 11.)
    );
    let closed: Vec<(i64, i64, i64, i64, i64, i64)> = sqlx::query_as(
        "SELECT start_ms,end_ms,run_epoch,cpu_milli,mem_mib,disk_bytes FROM usage_outbox",
    )
    .fetch_all(f.db.pool())
    .await?;
    assert_eq!(closed, [(original, open[0].start_at_ms, 1, 0, 0, 11 << 30)]);
    let epoch: i64 = sqlx::query_scalar("SELECT usage_epoch FROM box_lifecycle WHERE box_id=$1")
        .bind(&op.box_id)
        .fetch_one(f.db.pool())
        .await?;
    assert_eq!(epoch, 2);
    assert_eq!(store.committed(&op).await?.unwrap().result, failure);
    store.close().await;
    f.finish().await
}
