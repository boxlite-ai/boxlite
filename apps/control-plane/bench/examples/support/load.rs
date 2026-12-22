//! Both benchmarks use the same absolute arrival times and completion cutoff.
//! The main thread runs the scheduler. Tokio worker threads execute requests.
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    env,
    process::ExitCode,
    time::{Duration, Instant},
};
use tokio::task::{JoinError, JoinSet};

pub type Check<T = ()> = Result<T, &'static str>;
const DEFAULT_WINDOW: usize = 4096;

pub fn setting(name: &str, default: u64) -> Check<u64> {
    match env::var(name) {
        Ok(raw) => raw.parse().map_err(|_| "invalid load setting"),
        Err(env::VarError::NotPresent) => Ok(default),
        Err(_) => Err("invalid load setting"),
    }
}

#[derive(Clone, Copy)]
pub struct Schedule {
    seconds: u64,
    offer_ms: u64,
    target: u64,
    pub window: usize,
}

impl Schedule {
    pub fn from_env(name: &str) -> Check<Self> {
        let seconds = setting(name, 60)?;
        Self::new(
            seconds,
            setting("CP_OFFER_MS", seconds.saturating_mul(1000))?,
        )?
        .with_window(setting("CP_LOAD_INFLIGHT", DEFAULT_WINDOW as u64)?)
    }

    fn with_window(mut self, window: u64) -> Check<Self> {
        if !(1..=16_384).contains(&window) {
            return Err("CP_LOAD_INFLIGHT outside 1..=16384");
        }
        self.window = window as usize;
        Ok(self)
    }

    fn new(seconds: u64, offer_ms: u64) -> Check<Self> {
        let target = match seconds {
            3 => 50_000,
            60 => 1_000_000,
            _ => return Err("expected a 3 or 60 second run"),
        };
        if !(1..=seconds * 1000).contains(&offer_ms) {
            return Err("CP_OFFER_MS outside measurement interval");
        }
        Ok(Self {
            seconds,
            offer_ms,
            target,
            window: DEFAULT_WINDOW,
        })
    }

    fn offset(self, index: u64) -> Duration {
        Duration::from_nanos(index * self.offer_ms * 1_000_000 / self.target)
    }
}

struct Completion {
    index: u64,
    done: Instant,
    latency: Duration,
    outcome: Check,
}

#[derive(Default)]
struct Stats {
    micros: Vec<u64>,
    by_cutoff: u64,
    saturated: u64,
    late: u64,
    rejected: u64,
    errors: BTreeMap<&'static str, u64>,
}

impl Stats {
    fn add(
        &mut self,
        result: Result<Completion, JoinError>,
        end: Instant,
        success: &mut impl FnMut(u64),
    ) {
        let error = match result {
            Ok(c) => match c.outcome {
                Ok(()) => {
                    self.by_cutoff += u64::from(c.done <= end);
                    self.micros.push(c.latency.as_micros() as u64);
                    success(c.index);
                    return;
                }
                Err(error) => error,
            },
            Err(_) => "task_failed",
        };
        if matches!(error, "commit_queue_full" | "commit_queue_closed") {
            self.rejected += 1;
        } else {
            *self.errors.entry(error).or_default() += 1;
        }
    }

    fn percentile(&self, p: usize) -> Option<f64> {
        let rank = (self.micros.len() * p).div_ceil(100);
        self.micros
            .get(rank.checked_sub(1)?)
            .map(|us| *us as f64 / 1000.0)
    }

    fn report(mut self, schedule: Schedule, drain: Duration) -> Value {
        self.micros.sort_unstable();
        let success = self.micros.len() as u64;
        let errors = self.errors.values().sum::<u64>();
        let dropped = self.saturated + self.late;
        json!({
            "target":schedule.target,"seconds":schedule.seconds,"offer_ms":schedule.offer_ms,
            "max_in_flight":schedule.window,"success_by_cutoff":self.by_cutoff,
            "success_after_cutoff":success-self.by_cutoff,"success_total":success,
            "drain_ms":drain.as_millis(),"inflight_limit":self.saturated,
            "missed_deadline":self.late,"dropped":dropped,"writer_rejected":self.rejected,
            "errors":errors,"error_codes":self.errors,
            "success_e2e_ms":{"p50":self.percentile(50),"p95":self.percentile(95),"p99":self.percentile(99)},
            "all_offers_accounted":success+errors+dropped+self.rejected == schedule.target
        })
    }
}

pub async fn drive<F>(
    schedule: Schedule,
    request: impl Fn(u64) -> F,
    mut success: impl FnMut(u64),
) -> Value
where
    F: Future<Output = Check> + Send + 'static,
{
    let mut stats = Stats {
        micros: Vec::with_capacity(schedule.target as usize),
        ..Default::default()
    };
    let mut jobs = JoinSet::new();
    let start = Instant::now();
    let end = start + Duration::from_secs(schedule.seconds);
    let stop_offering = start + Duration::from_millis(schedule.offer_ms);
    for index in 0..schedule.target {
        let due = start + schedule.offset(index);
        while Instant::now() < due {
            if let Some(result) = jobs.try_join_next() {
                stats.add(result, end, &mut success);
            } else {
                // Avoid timer coalescing near the final offers.
                if stop_offering.saturating_duration_since(Instant::now())
                    > Duration::from_millis(1)
                {
                    std::thread::sleep(Duration::from_micros(100));
                } else {
                    std::hint::spin_loop();
                }
            }
        }
        while let Some(result) = jobs.try_join_next() {
            stats.add(result, end, &mut success);
        }
        if Instant::now() >= stop_offering {
            stats.late = schedule.target - index;
            break;
        }
        if jobs.len() >= schedule.window {
            stats.saturated += 1;
            continue;
        }
        let work = request(index);
        jobs.spawn(async move {
            let outcome = work.await;
            let done = Instant::now();
            Completion {
                index,
                done,
                latency: done.duration_since(due),
                outcome,
            }
        });
    }
    while let Some(result) = jobs.join_next().await {
        stats.add(result, end, &mut success);
    }
    let drain = Instant::now().saturating_duration_since(end);
    tokio::time::sleep_until(end.into()).await;
    stats.report(schedule, drain)
}

pub fn finish(result: Check<Value>) -> ExitCode {
    let mut data = match result {
        Ok(data) => data,
        Err(reason) => json!({"failed_stage":reason}),
    };
    let met = data["all_offers_accounted"] == true
        && data["counts_match"] == true
        && data["cleanup_confirmed"] == true
        && data["success_by_cutoff"] == data["target"]
        && data["errors"] == 0
        && data["dropped"] == 0
        && data["writer_rejected"] == 0;
    data["target_met"] = json!(met);
    println!("{data}");
    if met {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn larger_windows_keep_the_same_deadline_and_volume() {
        let normal = Schedule::new(60, 59_000).unwrap();
        assert_eq!(normal.window, 4096);
        let larger = normal.with_window(8192).unwrap();
        assert_eq!(larger.window, 8192);
        assert_eq!(larger.offset(999_999), normal.offset(999_999));
        assert_eq!(larger.target, normal.target);
        assert_eq!(larger.seconds, normal.seconds);
        assert!(normal.with_window(0).is_err());
        assert!(normal.with_window(16_385).is_err());
    }

    #[test]
    fn shorter_offer_interval_preserves_volume_and_cutoff() {
        let normal = Schedule::new(60, 60_000).unwrap();
        let early = Schedule::new(60, 59_000).unwrap();
        assert_eq!(normal.target, early.target);
        assert_eq!(
            early.offset(early.target - 1),
            Duration::from_nanos(58_999_941_000)
        );
        assert_eq!(normal.offset(1), Duration::from_micros(60));
        assert_eq!(Schedule::new(3, 3000).unwrap().target, 50_000);
        assert!(Schedule::new(3, 3001).is_err());
        assert!(Schedule::new(60, 0).is_err());
    }

    #[test]
    fn draining_all_requests_does_not_guarantee_success() {
        let mut stats = Stats::default();
        let end = Instant::now();
        for i in 0..2 {
            let latency = Duration::from_millis(i);
            let c = Completion {
                index: i,
                done: end + latency,
                latency,
                outcome: Ok(()),
            };
            stats.add(Ok(c), end, &mut |_| {});
        }
        let mut report = stats.report(
            Schedule {
                seconds: 3,
                offer_ms: 3000,
                target: 2,
                window: DEFAULT_WINDOW,
            },
            Duration::ZERO,
        );
        report["counts_match"] = json!(true);
        report["cleanup_confirmed"] = json!(true);
        assert_eq!(report["success_total"], 2);
        assert_eq!(report["success_by_cutoff"], 1);
        assert_eq!(report["success_e2e_ms"]["p99"], 1.0);
        assert_eq!(finish(Ok(report)), ExitCode::FAILURE);
    }
}
