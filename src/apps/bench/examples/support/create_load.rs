//! Fixed-window scheduling and accounting for create requests.
use serde_json::{Value, json};
use std::{
    future::Future,
    net::SocketAddr,
    time::{Duration, Instant},
};
use tokio::task::JoinSet;

const WINDOW: Duration = Duration::from_secs(60);
pub const LOCAL: ([u8; 4], u16) = ([127, 0, 0, 1], 0);

pub type Probe<T> = Result<T, Box<dyn std::error::Error>>;
pub enum Outcome {
    Success,
    Rejected,
    Failed,
}

#[derive(Clone, Copy)]
pub enum Mode {
    Http,
    Runner,
}

#[derive(Clone, Copy)]
pub struct Plan {
    pub total: usize,
    pub size: usize,
    offer: Duration,
}

pub fn setting(name: &str, default: &str) -> Probe<String> {
    match std::env::var(name) {
        Ok(value) => Ok(value),
        Err(std::env::VarError::NotPresent) => Ok(default.to_owned()),
        Err(error) => Err(error.into()),
    }
}

impl Plan {
    pub fn from_env(mode: Mode) -> Probe<Self> {
        if std::env::args_os().nth(1).is_some() {
            return Err("configure create load with environment variables only".into());
        }
        let key = match mode {
            Mode::Http => "CP_HTTP_ITEMS",
            Mode::Runner => "CP_RUNNER_ITEMS",
        };
        let offer = setting("CP_OFFER_MS", "60000")?;
        let items = setting(key, "1000000")?;
        Self::parse(mode, &items, &offer)
    }

    // Whole batches keep each successful item's weight identical in the latency sample.
    fn parse(mode: Mode, items: &str, offer: &str) -> Probe<Self> {
        let total = items.parse::<usize>()?;
        let size = match total {
            1_000_000 | 500_000 => 32,
            250_000 => 16,
            125_000 => 8,
            62_500 => 4,
            31_250 | 25_000 => 10,
            15_625 => 5,
            _ => {
                return Err(
                    "items must be 1000000, 500000, 250000, 125000, 62500, 31250, 25000 or 15625"
                        .into(),
                );
            }
        };
        let size = if matches!(mode, Mode::Http) { 1 } else { size };
        let offer = Duration::from_millis(offer.parse()?);
        if offer.is_zero() || offer > WINDOW {
            return Err("CP_OFFER_MS must be between 1 and 60000".into());
        }
        Ok(Self { total, size, offer })
    }
}

#[derive(Default)]
struct Counts {
    latency: Vec<u64>,
    on_time: usize,
    rejected: usize,
    failed: usize,
}

impl Counts {
    fn add(
        &mut self,
        result: Result<(Instant, Instant, Outcome), tokio::task::JoinError>,
        end: Instant,
        size: usize,
    ) {
        match result {
            Ok((due, done, Outcome::Success)) => {
                self.latency.push((done - due).as_micros() as u64);
                if done <= end {
                    self.on_time += size;
                }
            }
            Ok((_, _, Outcome::Rejected)) => self.rejected += size,
            _ => self.failed += size,
        }
    }
}

// The scheduler runs on the main thread. Tokio's worker threads drive both endpoints.
// No arrival waits for earlier responses. Backpressure is counted, not hidden.
pub async fn measure<F, Fut>(plan: Plan, limit: usize, submit: F) -> Value
where
    F: Fn(usize) -> Fut,
    Fut: Future<Output = Outcome> + Send + 'static,
{
    let Plan {
        total, size, offer, ..
    } = plan;
    let mut counts = Counts::default();
    let mut skipped = 0;
    let mut peak = 0;
    let mut jobs = JoinSet::new();
    let start = Instant::now();
    let end = start + WINDOW;
    // CP_OFFER_MS moves scheduled arrivals. The hard deadline remains 60 seconds.
    let mut last_submit = None;
    let step = offer / (total / size) as u32;
    for batch in 0..total / size {
        let due = start + step * batch as u32;
        let remaining = due.saturating_duration_since(Instant::now());
        if !remaining.is_zero() {
            std::thread::sleep(remaining);
        }
        while let Some(result) = jobs.try_join_next() {
            counts.add(result, end, size);
        }
        let now = Instant::now();
        if jobs.len() >= limit || now >= end {
            skipped += size;
            continue;
        }
        last_submit = Some(now.duration_since(start).as_micros());
        let request = submit(batch * size + 1);
        jobs.spawn(async move {
            let result = request.await;
            (due, Instant::now(), result)
        });
        peak = peak.max(jobs.len());
    }
    while let Some(result) = jobs.join_next().await {
        counts.add(result, end, size);
    }
    let elapsed = start.elapsed();
    std::thread::sleep(WINDOW.saturating_sub(elapsed));
    let mut report = counts.summary(plan, skipped, peak, limit, elapsed);
    report["last_submission_us"] = json!(last_submit);
    report
}

impl Counts {
    fn summary(
        mut self,
        plan: Plan,
        skipped: usize,
        peak: usize,
        limit: usize,
        elapsed: Duration,
    ) -> Value {
        self.latency.sort_unstable();
        let pct = |p: usize| {
            let rank = (self.latency.len() * p).div_ceil(100);
            self.latency.get(rank.saturating_sub(1)).copied()
        };
        let success = self.latency.len() * plan.size;
        assert_eq!(plan.total, success + skipped + self.failed + self.rejected);
        json!({
            "scheduled_items": plan.total,
            "window_s": WINDOW.as_secs(),
            "offer_ms": plan.offer.as_millis(),
            "batch_items": plan.size,
            "max_batches_in_flight": limit,
            "peak_batches_in_flight": peak,
            "submitted_items": plan.total - skipped,
            "not_submitted_items": skipped,
            "on_time_items": self.on_time,
            "window_target_met": self.on_time == plan.total,
            "shortfall_items": plan.total - self.on_time,
            "on_time_items_per_second": self.on_time as f64 / WINDOW.as_secs_f64(),
            "success_after_drain_items": success,
            "drained_after_window_items": success - self.on_time,
            "rejected_items": skipped + self.rejected,
            "rejected_after_submission_items": self.rejected,
            "failed_items": self.failed,
            "drain_ms": elapsed.saturating_sub(WINDOW).as_millis(),
            "successful_schedule_to_return_us": {"p50": pct(50), "p95": pct(95), "p99": pct(99)}
        })
    }
}

// A point-in-time Linux count of established sockets, not a cumulative accept count.
pub fn established(addr: SocketAddr) -> Option<usize> {
    let table = std::fs::read_to_string("/proc/net/tcp").ok()?;
    let local = format!("0100007F:{:04X}", addr.port());
    Some(
        table
            .lines()
            .filter(|line| {
                let mut columns = line.split_whitespace();
                columns.nth(1) == Some(local.as_str()) && columns.nth(1) == Some("01")
            })
            .count(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_process_offers_whole_batches_inside_the_window() {
        for (total, size) in [
            (1_000_000, 32),
            (500_000, 32),
            (250_000, 16),
            (125_000, 8),
            (62_500, 4),
            (31_250, 10),
            (25_000, 10),
            (15_625, 5),
        ] {
            let items = total.to_string();
            let plan = Plan::parse(Mode::Runner, &items, "59000").unwrap();
            assert_eq!(plan.size, size);
            assert_eq!(plan.total % plan.size, 0);
            assert_eq!(WINDOW - plan.offer, Duration::from_secs(1));
            let plan = Plan::parse(Mode::Http, &items, "60000").unwrap();
            assert_eq!(plan.total, total);
            assert_eq!(plan.size, 1);
            assert_eq!(plan.offer, WINDOW);
        }
        for (items, offer) in [
            ("0", "59000"),
            ("99999", "59000"),
            ("250000", "0"),
            ("250000", "60001"),
            ("bad", "x"),
        ] {
            assert!(Plan::parse(Mode::Runner, items, offer).is_err());
        }
    }

    #[test]
    fn late_success_and_backpressure_remain_visible() {
        let plan = Plan::parse(Mode::Runner, "62500", "59000").unwrap();
        let end = Instant::now();
        let mut counts = Counts::default();
        let due = end - Duration::from_millis(1);
        for (at, outcome) in [
            (end, Outcome::Success),
            (end + Duration::from_millis(1), Outcome::Success),
            (end, Outcome::Rejected),
            (end, Outcome::Failed),
        ] {
            counts.add(Ok((due, at, outcome)), end, plan.size);
        }
        let report = counts.summary(
            plan,
            plan.total - 16,
            4,
            8,
            WINDOW + Duration::from_millis(1),
        );
        assert_eq!(report["window_target_met"], false);
        assert_eq!(report["shortfall_items"], plan.total - 4);
        assert_eq!(report["on_time_items"], 4);
        assert_eq!(report["drained_after_window_items"], 4);
        assert_eq!(report["rejected_items"], plan.total - 12);
        assert_eq!(report["failed_items"], 4);
        assert_eq!(report["successful_schedule_to_return_us"]["p95"], 2000);
    }
}
