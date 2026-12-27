use super::*;
use crate::observation::{Fault, interrupt, wait_state, withhold_inventory};

type Period = (i64, i64, i64, i64, i64, i64);

async fn periods(rig: &Rig, id: &str) -> Test<Vec<Period>> {
    Ok(sqlx::query_as(
        "SELECT start_ms,end_ms,run_epoch,cpu_milli,mem_mib,disk_bytes FROM usage_outbox
         WHERE box_id=$1 ORDER BY start_ms",
    )
    .bind(id)
    .fetch_all(rig.db.pool())
    .await?)
}

async fn create(rig: &Rig) -> Test<String> {
    plan(rig, "14", 1).await?;
    let key = keys(rig, "14").next().unwrap();
    let first = response(
        rig.post("").header("Idempotency-Key", key).json(&json!({
            "image":"alpine","cpus":1.125,"memory_mib":1025,"disk_size_gb":9
        })),
        201,
    )
    .await?;
    check_counts(rig, "14", 1, 0).await?;
    Ok(first["box_id"].as_str().unwrap().into())
}

async fn open(rig: &Rig, id: &str) -> Test<(i64, i64)> {
    Ok(
        sqlx::query_as("SELECT usage_start_ms,usage_epoch FROM box_lifecycle WHERE box_id=$1")
            .bind(id)
            .fetch_one(rig.db.pool())
            .await?,
    )
}

// A second API must be able to start the retained disk without another grant.
// Destruction alone returns the grant and closes the final period.
async fn resume(rig: &Rig, id: &str, original: i64, next: i64) -> Test {
    check_counts(rig, "14", 1, 0).await?;
    let (cut, epoch) = open(rig, id).await?;
    assert_eq!(epoch, 1);
    assert_eq!(
        periods(rig, id).await?,
        [(original, cut, 1, 1125, 1025, 9 << 30)]
    );
    let (peer, http) = rig.peer(rig.cfg.clone()).await?;
    let url = format!("http://{}/v1/boxes/{id}", http.addr());
    let key = Uuid::new_v4().to_string();
    let start = || {
        rig.client
            .post(format!("{url}/start"))
            .bearer_auth("owner")
            .header("Idempotency-Key", &key)
    };
    let first = response(start(), 200).await?;
    assert_eq!(response(start(), 200).await?, first);
    let (reopened, run) = open(rig, id).await?;
    assert_eq!(run, next);
    assert_eq!(rig.runtime.starts.load(Ordering::Relaxed), 2);
    check_counts(rig, "14", 1, 0).await?;
    response(
        rig.client
            .delete(format!("{url}?force=true"))
            .bearer_auth("owner"),
        204,
    )
    .await?;
    check_counts(rig, "14", 0, 0).await?;
    let closed = periods(rig, id).await?;
    assert_eq!(closed.len(), 3);
    assert_eq!(closed[0], (original, cut, 1, 1125, 1025, 9 << 30));
    assert_eq!(closed[1], (cut, reopened, 1, 0, 0, 9 << 30));
    assert_eq!(
        closed[2],
        (reopened, closed[2].1, next, 1125, 1025, 9 << 30)
    );
    http.shutdown().await?;
    peer.shutdown().await;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn exit_needs_matching_inventory_before_compute_can_end() -> Test {
    let mut rig = pool().await?;
    let mismatch = withhold_inventory(&mut rig).await?;
    let id = create(&rig).await?;
    let (original, _) = open(&rig, &id).await?;
    guest_exit(&rig, &id, 2).await?;
    assert!(periods(&rig, &id).await?.is_empty());
    check_counts(&rig, "14", 1, 0).await?;
    let (peer, http) = rig.peer(rig.cfg.clone()).await?;
    mismatch.store(false, Ordering::Relaxed);
    // No Stop, Start or Delete drives the first settlement.
    let until = tokio::time::Instant::now() + Duration::from_secs(8);
    while periods(&rig, &id).await?.is_empty() && tokio::time::Instant::now() < until {
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert_eq!(
        periods(&rig, &id).await?.len(),
        1,
        "a verified exit must close compute without a client request"
    );
    wait_state(&rig, &id, "STOPPED", 1).await?;
    resume(&rig, &id, original, 2).await?;
    http.shutdown().await?;
    peer.shutdown().await;
    rig.shutdown().await
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn the_exit_and_its_usage_retry_together_after_an_outbox_conflict() -> Test {
    let rig = pool().await?;
    let id = create(&rig).await?;
    let (original, _) = open(&rig, &id).await?;
    // Block exactly this period. The unique index rejects the real insert
    // without changing another Box or taking the reporting service offline.
    let blocker: i64 = sqlx::query_scalar(
        "INSERT INTO usage_outbox
           (org_id,box_id,region_id,instance_id,run_epoch,start_ms,end_ms,cpu_milli,mem_mib,disk_bytes)
         SELECT org_id,box_id,region_id,instance_id,usage_epoch,usage_start_ms,usage_start_ms+1,
                spec_cpu_milli,spec_mem_mib,spec_disk_bytes FROM box_lifecycle
         WHERE box_id=$1 RETURNING id",
    )
    .bind(&id)
    .fetch_one(rig.db.pool())
    .await?;
    guest_exit(&rig, &id, 2).await?;
    let denied = response(rig.post(&format!("/{id}/start")), 503).await?;
    assert_eq!(denied["code"], "scheduler_unavailable");
    assert_eq!(rig.runtime.starts.load(Ordering::Relaxed), 1);
    wait_state(&rig, &id, "STARTED", 1).await?;
    assert_eq!(open(&rig, &id).await?, (original, 1));
    check_counts(&rig, "14", 1, 0).await?;

    sqlx::query("DELETE FROM usage_outbox WHERE id=$1 AND box_id=$2")
        .bind(blocker)
        .bind(&id)
        .execute(rig.db.pool())
        .await?;
    wait_state(&rig, &id, "STOPPED", 1).await?;
    resume(&rig, &id, original, 2).await?;
    rig.shutdown().await
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn recovered_stop_cuts_compute_once_despite_failed_key_replay() -> Test {
    let mut rig = pool().await?;
    let id = create(&rig).await?;
    let (original, _) = open(&rig, &id).await?;
    let key = interrupt(&mut rig, &id, Fault::LostStopObservation).await?;
    wait_state(&rig, &id, "STOPPED", 1).await?;
    response(
        rig.post(&format!("/{id}/stop"))
            .header("Idempotency-Key", key),
        502,
    )
    .await?;
    resume(&rig, &id, original, 2).await?;
    rig.shutdown().await
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn lookup_failures_preserve_the_running_and_disk_only_intervals() -> Test {
    let mut rig = pool().await?;
    let id = create(&rig).await?;
    let original = open(&rig, &id).await?;
    interrupt(&mut rig, &id, Fault::StopLookup).await?;
    wait_state(&rig, &id, "STARTED", 1).await?;
    assert_eq!(open(&rig, &id).await?, original);
    assert!(periods(&rig, &id).await?.is_empty());
    response(rig.post(&format!("/{id}/stop")), 200).await?;
    let disk = open(&rig, &id).await?;
    let key = interrupt(&mut rig, &id, Fault::StartLookup).await?;
    wait_state(&rig, &id, "STOPPED", 2).await?;
    response(
        rig.post(&format!("/{id}/start"))
            .header("Idempotency-Key", key),
        502,
    )
    .await?;
    assert_eq!(open(&rig, &id).await?, disk);
    resume(&rig, &id, original.0, 3).await?;
    rig.shutdown().await
}
