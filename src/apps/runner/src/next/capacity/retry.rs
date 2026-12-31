//! One timer per Runner. Ordinary work can shorten a wait for a terminal
//! proof, but cannot circumvent a transport or validation failure.
use super::{Duration, Instant, Prefix, Stats};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Outcome {
    Advanced,
    Stationary,
    Empty,
    Stale,
    Invalid,
    Transport,
    Journal,
}

impl Outcome {
    pub fn label(self) -> &'static str {
        match self {
            Self::Advanced => "advanced",
            Self::Stationary => "stationary",
            Self::Empty => "empty",
            Self::Stale => "stale",
            Self::Invalid => "invalid",
            Self::Transport => "transport",
            Self::Journal => "journal",
        }
    }
}

#[derive(Clone, Copy)]
enum Gate {
    Idle,
    Waiting(u32),
    Failure(u64),
}

pub(super) struct Schedule {
    pub due: Instant,
    gate: Gate,
    ack: u64,
    interval: Duration,
}

impl Schedule {
    pub fn new(interval: Duration, replay: bool, ack: u64) -> Self {
        Self {
            due: Instant::now() + if replay { Duration::ZERO } else { interval },
            gate: Gate::Idle,
            interval,
            ack,
        }
    }

    pub fn ready(&mut self, stats: &Stats, completed: bool, attached: bool) -> bool {
        let now = Instant::now();
        let advanced = stats.acked_seq > self.ack;
        self.ack = stats.acked_seq;
        let pending = stats.event_seq.saturating_sub(self.ack);
        if pending == 0 {
            self.gate = Gate::Idle;
            self.due = now + self.interval;
            return false;
        }
        match self.gate {
            Gate::Idle => attached || pending >= 17 || now >= self.due,
            Gate::Failure(_) => now >= self.due,
            Gate::Waiting(_) => {
                if advanced {
                    self.gate = Gate::Idle;
                    return true;
                }
                if completed {
                    // Coalesce completion bursts and allow time for the API
                    // to register the terminal proof after PollRunner.
                    self.due = self.due.min(now + Duration::from_millis(5));
                }
                now >= self.due
            }
        }
    }

    // Only a valid stationary ACK proves the head was blocking the suffix.
    // A missing or invalid reply must still replay the full journal prefix.
    pub fn prefix(&self) -> Prefix {
        match self.gate {
            Gate::Waiting(_) => Prefix::Probe {
                acked_seq: self.ack,
            },
            Gate::Idle | Gate::Failure(_) => Prefix::Report,
        }
    }

    pub fn finish(&mut self, outcome: Outcome, stats: &Stats) -> Duration {
        let advanced = stats.acked_seq > self.ack;
        self.ack = stats.acked_seq;
        let (gate, delay) = if stats.event_seq <= stats.acked_seq {
            (Gate::Idle, self.interval)
        } else {
            match outcome {
                Outcome::Advanced => (Gate::Idle, Duration::ZERO),
                // Check for a concurrent Submit or PollRunner ACK while
                // the independent report was in flight.
                Outcome::Stationary if advanced => (Gate::Idle, Duration::ZERO),
                Outcome::Stationary => {
                    let round = match self.gate {
                        Gate::Waiting(round) => round,
                        _ => 0,
                    };
                    // A valid stationary position is common before Create
                    // finishes. Slow down if the gap persists without a signal.
                    let ms = match round {
                        0 => 5,
                        1 => 10,
                        2 => 20,
                        3..=10 => 50,
                        11..=14 => 250,
                        _ => 1000,
                    };
                    (
                        Gate::Waiting(round.saturating_add(1)),
                        Duration::from_millis(ms),
                    )
                }
                Outcome::Empty
                | Outcome::Stale
                | Outcome::Invalid
                | Outcome::Transport
                | Outcome::Journal => {
                    let base = match self.gate {
                        Gate::Failure(ms) => ms,
                        _ => 500,
                    };
                    let jitter = uuid::Uuid::new_v4().as_u128() as u64 % (base / 5);
                    (
                        Gate::Failure((base * 2).min(10_000)),
                        Duration::from_millis((base + jitter).min(10_000)),
                    )
                }
            }
        };
        self.gate = gate;
        self.due = Instant::now() + delay;
        delay
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn persistent_gap_slows_down_and_inflight_progress_resets_wait() {
        let mut stats = Stats::default();
        stats.event_seq = 2;
        let mut s = Schedule::new(Duration::from_secs(30), true, 0);
        for ms in [
            5, 10, 20, 50, 50, 50, 50, 50, 50, 50, 50, 250, 250, 250, 250, 1000, 1000,
        ] {
            assert!(s.ready(&stats, false, false));
            let delay = s.finish(Outcome::Stationary, &stats);
            assert_eq!(delay, Duration::from_millis(ms));
            assert!(!s.ready(&stats, false, true));
            tokio::time::advance(delay).await;
        }
        assert!(s.ready(&stats, false, false));
        stats.acked_seq = 1;
        assert_eq!(s.finish(Outcome::Stationary, &stats), Duration::ZERO);
        assert!(s.ready(&stats, false, false));
        assert_eq!(
            s.finish(Outcome::Stationary, &stats),
            Duration::from_millis(5)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn draining_the_queue_clears_all_failure_delays() {
        let mut stats = Stats::default();
        let mut s = Schedule::new(Duration::from_secs(30), true, 0);
        for outcome in [
            Outcome::Invalid,
            Outcome::Stale,
            Outcome::Transport,
            Outcome::Empty,
            Outcome::Journal,
        ] {
            stats.event_seq += 17;
            assert!(s.ready(&stats, false, false));
            assert!((500..600).contains(&s.finish(outcome, &stats).as_millis()));
            assert!(!s.ready(&stats, true, true));
            stats.acked_seq = stats.event_seq;
            assert!(!s.ready(&stats, false, false));
        }
    }
}
