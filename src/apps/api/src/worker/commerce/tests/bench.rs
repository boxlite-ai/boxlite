//! Run with CP_COMMERCE_BENCH_ROWS=1000000 for a local scale check.
use super::*;
use std::time::Instant;

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "requires isolated CP_DATABASE_URL"]
async fn concurrent_rollover_and_outbox_throughput() -> Test {
    let f = Fixture::start().await?;
    let total = std::env::var("CP_COMMERCE_BENCH_ROWS").map_or(Ok(2048), |s| s.parse::<i64>())?;
    assert!((1..=1_000_000).contains(&total));
    let seeded = Instant::now();
    for start in (1..=total).step_by(10_000) {
        f.boxes(start..=total.min(start + 9_999), 86_500_000)
            .await?;
    }
    sqlx::query("ANALYZE box_lifecycle")
        .execute(f.db.pool())
        .await?;
    eprintln!(
        "usage fixture rows={total} seed_s={:.3}",
        seeded.elapsed().as_secs_f64()
    );
    if total > 100_000 {
        assert!(f.usage.snapshot().await.is_err());
    } else {
        assert_eq!(f.usage.snapshot().await?.open.len(), total as usize);
    }
    for phase in ["rollover", "claim_and_ack"] {
        let started = Instant::now();
        let mut workers = tokio::task::JoinSet::new();
        for _ in 0..5 {
            let usage = f.usage.clone();
            workers.spawn(async move {
                let mut latencies = Vec::new();
                let mut claims = Vec::new();
                let mut confirmations = Vec::new();
                let mut count = 0i64;
                loop {
                    let before = Instant::now();
                    let rows = if phase == "rollover" {
                        usage.rollover().await?
                    } else {
                        let batch = usage.claim().await?;
                        assert!(batch.ids.len() <= CLAIM_BATCH);
                        if batch.ids.is_empty() {
                            break;
                        }
                        claims.push(before.elapsed().as_micros());
                        let confirm = Instant::now();
                        let acknowledged = usage.finish(&batch.claim, &batch.ids, true).await?;
                        confirmations.push(confirm.elapsed().as_micros());
                        assert_eq!(acknowledged as usize, batch.ids.len());
                        acknowledged as i64
                    };
                    if rows == 0 {
                        break;
                    }
                    count += rows;
                    latencies.push(before.elapsed().as_micros());
                }
                Test::Ok((count, latencies, claims, confirmations))
            });
        }
        let mut processed = 0;
        let mut durations = Vec::new();
        let mut claims = Vec::new();
        let mut confirmations = Vec::new();
        while let Some(result) = workers.join_next().await {
            let (count, mut latencies, mut acquired, mut confirmed) = result??;
            claims.append(&mut acquired);
            confirmations.append(&mut confirmed);
            processed += count;
            durations.append(&mut latencies);
        }
        let elapsed = started.elapsed().as_secs_f64();
        assert_eq!(processed, total);
        durations.sort_unstable();
        eprintln!(
            "{phase} workers=5 rows={processed} seconds={elapsed:.3} rows_per_sec={:.1} batch_p50_us={} batch_p99_us={} max_us={}",
            processed as f64 / elapsed,
            durations[durations.len() / 2],
            durations[durations.len() * 99 / 100],
            durations.last().unwrap()
        );
        for (step, mut times) in [("claim", claims), ("ack", confirmations)] {
            if !times.is_empty() {
                times.sort_unstable();
                eprintln!(
                    "{step} p50_us={} p99_us={} max_us={}",
                    times[times.len() / 2],
                    times[times.len() * 99 / 100],
                    times.last().unwrap()
                );
            }
        }
        let pending = f.usage.backlog().await?.0;
        assert_eq!(pending, if phase == "rollover" { total } else { 0 });
    }
    let verified: (i64,i64) = sqlx::query_as(
        "SELECT count(*),count(*) FILTER (WHERE u.end_ms=b.usage_start_ms AND u.delivered_at IS NOT NULL AND u.available_at IS NULL
           AND b.box_version=1 AND u.run_epoch=b.usage_epoch AND u.attempts=1)
         FROM box_lifecycle b JOIN usage_outbox u USING (box_id)"
    ).fetch_one(f.db.pool()).await?;
    assert_eq!(verified, (total, total));
    f.finish().await
}
