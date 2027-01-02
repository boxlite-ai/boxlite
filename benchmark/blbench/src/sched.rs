//! Open-model fixed-arrival-rate executor (backpressure semantics absorbed
//! from the b2000 S2 loop).
//!
//! Operation `seq` targets `start + seq / rate`:
//! - not late yet → sleep until the target instant, then issue;
//! - late (permits were exhausted upstream) → issue as soon as a permit frees,
//!   catching up to keep the average rate.
//!
//! Backpressure semantics = the verified b2000 behavior: **pause and refill,
//! never drop**. Every operation holds one semaphore permit until it finishes,
//! so the issuing loop blocks on acquire when in-flight hits the cap — tasks
//! never pile up unbounded and no seq is ever skipped.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// issue(seq, permit) returns the task to spawn; the task must hold the permit
/// until it completes.
pub type IssueFn =
    Box<dyn FnMut(u64, OwnedSemaphorePermit) -> Pin<Box<dyn Future<Output = ()> + Send>>>;

/// Fixed-arrival-rate load. Returns the number of operations actually issued.
pub async fn run_arrival(
    rate: f64,
    duration: Duration,
    max_inflight: usize,
    max_total: u64,
    mut issue: IssueFn,
) -> u64 {
    assert!(rate > 0.0, "rate must be positive");
    let sem = Arc::new(Semaphore::new(max_inflight));
    let started = Instant::now();
    let mut seq: u64 = 0;
    while seq < max_total {
        let elapsed = started.elapsed();
        if elapsed >= duration {
            break;
        }
        let target = Duration::from_secs_f64((seq as f64) / rate);
        if target > elapsed {
            tokio::time::sleep(target - elapsed).await;
        }
        let permit = match sem.clone().acquire_owned().await {
            Ok(p) => p,
            Err(_) => break, // semaphore closed (process shutdown path)
        };
        tokio::spawn(issue(seq, permit));
        seq += 1;
    }
    seq
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn paces_close_to_target_rate() {
        let started = Instant::now();
        let issued = run_arrival(
            100.0,
            Duration::from_millis(500),
            1000,
            u64::MAX,
            Box::new(|_seq, _permit| Box::pin(async {})),
        )
        .await;
        let elapsed = started.elapsed();
        // 0.5s @100/s ≈ 50 ops; tolerate scheduling jitter
        assert!((40..=60).contains(&issued), "issued={issued}");
        assert!(elapsed >= Duration::from_millis(400), "elapsed={elapsed:?}");
    }

    #[tokio::test]
    async fn bounded_inflight_blocks_issuing() {
        // Very high rate, each op holds its permit for 200ms: with an in-flight
        // cap of 5, far fewer than the uncapped amount can be issued in 0.5s.
        // Contract: the task must hold the permit until it completes — the
        // moment a permit drops, backpressure disappears.
        let issued = run_arrival(
            10_000.0,
            Duration::from_millis(500),
            5,
            u64::MAX,
            Box::new(|_seq, permit| {
                Box::pin(async move {
                    let _permit = permit;
                    tokio::time::sleep(Duration::from_millis(200)).await;
                })
            }),
        )
        .await;
        // 5 permits × (0.5s / 0.2s ≈ 2.5 waves) ≈ 10–15, way below the ~5000 uncapped
        assert!(issued <= 30, "issued={issued} (backpressure not effective)");
        assert!(issued >= 5, "issued={issued} (nothing issued at all)");
    }

    #[tokio::test]
    async fn respects_max_total() {
        let issued = run_arrival(
            1_000.0,
            Duration::from_secs(10),
            100,
            7,
            Box::new(|_seq, _permit| Box::pin(async {})),
        )
        .await;
        assert_eq!(issued, 7);
    }
}
