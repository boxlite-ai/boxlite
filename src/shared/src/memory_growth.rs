//! Guest memory-growth policy shared by the observer and its tests.

use std::time::Duration;

pub const MIB: u64 = 1024 * 1024;

/// Host-owned settings for turning the first threshold crossing into one request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemoryGrowthPolicy {
    pub trigger_percent: u8,
    pub growth_percent: u8,
    pub sample_interval: Duration,
    pub increment_mib: u32,
}

impl MemoryGrowthPolicy {
    pub fn validate(self) -> Result<Self, &'static str> {
        if !(50..=95).contains(&self.trigger_percent) {
            return Err("trigger_percent must be between 50 and 95");
        }
        if !(1..=100).contains(&self.growth_percent) {
            return Err("growth_percent must be between 1 and 100");
        }
        if !(Duration::from_millis(100)..=Duration::from_secs(60)).contains(&self.sample_interval) {
            return Err("sample_interval must be between 100 ms and 60 s");
        }
        if self.increment_mib == 0 || self.increment_mib > 4096 {
            return Err("increment_mib must be between 1 and 4096");
        }
        Ok(self)
    }
}

/// Translates a guest's absolute size hint into the host's valid targets. The
/// increment is relative to boot RAM because that is the virtio-mem base.
pub fn align_growth_target_mib(
    boot_mib: u64,
    requested_mib: u64,
    increment_mib: u64,
) -> Option<u64> {
    if increment_mib == 0 || requested_mib <= boot_mib {
        return Some(boot_mib);
    }
    requested_mib
        .checked_sub(boot_mib)?
        .div_ceil(increment_mib)
        .checked_mul(increment_mib)?
        .checked_add(boot_mib)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemoryObservation {
    pub working_set_bytes: u64,
    pub total_bytes: u64,
}

const SHRINK_LOW_USAGE_PERCENT: u128 = 35;
const SHRINK_SAMPLE_STREAK_LIMIT: u8 = 10;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MemoryShrinkDecision {
    Continue,
    StartShrink,
    CancelMonitoring,
}

/// Tracks consecutive one-second samples used to decide whether low-memory
/// monitoring should shrink memory or stop without resizing.
#[derive(Debug, Default)]
pub struct MemoryShrinkTracker {
    below_streak: u8,
    above_streak: u8,
}

impl MemoryShrinkTracker {
    pub fn observe(&mut self, sample: MemoryObservation) -> MemoryShrinkDecision {
        let used = u128::from(sample.working_set_bytes) * 100;
        let capacity = u128::from(sample.total_bytes);
        if sample.total_bytes == 0 {
            self.reset();
            return MemoryShrinkDecision::Continue;
        }
        if used < capacity * SHRINK_LOW_USAGE_PERCENT {
            self.below_streak = self.below_streak.saturating_add(1);
            self.above_streak = 0;
            if self.below_streak >= SHRINK_SAMPLE_STREAK_LIMIT {
                self.reset();
                return MemoryShrinkDecision::StartShrink;
            }
        } else if used > capacity * SHRINK_LOW_USAGE_PERCENT {
            self.below_streak = 0;
            self.above_streak = self.above_streak.saturating_add(1);
            if self.above_streak >= SHRINK_SAMPLE_STREAK_LIMIT {
                self.reset();
                return MemoryShrinkDecision::CancelMonitoring;
            }
        } else {
            self.reset();
        }
        MemoryShrinkDecision::Continue
    }

    pub fn reset(&mut self) {
        self.below_streak = 0;
        self.above_streak = 0;
    }
}

/// Computes `ceil(max(M_min, U / 0.40))` in MiB and rounds up to the
/// supplied memory hotplug increment.
pub fn memory_shrink_target_mib(
    sample: MemoryObservation,
    min_memory_mib: u64,
    increment_mib: u64,
) -> u64 {
    if sample.total_bytes == 0 || increment_mib == 0 {
        return min_memory_mib;
    }
    let needed_bytes = (u128::from(sample.working_set_bytes) * 5).div_ceil(2);
    let needed_mib = u64::try_from(needed_bytes.div_ceil(u128::from(MIB))).unwrap_or(u64::MAX);
    align_growth_target_mib(min_memory_mib, needed_mib, increment_mib).unwrap_or(u64::MAX)
}

/// Parses the two Linux `/proc/meminfo` fields that define reclaim-resistant
/// guest pressure. Unknown and malformed lines do not discard usable fields.
pub fn parse_proc_meminfo(input: &str) -> Option<MemoryObservation> {
    let mut total_kib = None;
    let mut available_kib = None;
    for line in input.lines() {
        let mut fields = line.split_whitespace();
        let (Some(name), Some(value)) = (fields.next(), fields.next()) else {
            continue;
        };
        match name {
            "MemTotal:" => total_kib = value.parse::<u64>().ok(),
            "MemAvailable:" => available_kib = value.parse::<u64>().ok(),
            _ => {}
        }
    }
    let total_bytes = total_kib?.checked_mul(1024)?;
    let available_bytes = available_kib?.checked_mul(1024)?;
    Some(MemoryObservation {
        working_set_bytes: total_bytes.saturating_sub(available_bytes),
        total_bytes,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemoryGrowthDemand {
    pub working_set_bytes: u64,
    pub total_bytes: u64,
    pub requested_memory_mib: u64,
}

/// Turns the first threshold crossing into one capacity increase. Another
/// request is allowed only after pressure falls below the trigger and crosses
/// the threshold again.
#[derive(Debug)]
pub struct MemoryGrowthTracker {
    policy: MemoryGrowthPolicy,
    awaiting_rearm: bool,
}

impl MemoryGrowthTracker {
    pub fn new(policy: MemoryGrowthPolicy) -> Result<Self, &'static str> {
        Ok(Self {
            policy: policy.validate()?,
            awaiting_rearm: false,
        })
    }

    pub fn policy(&self) -> MemoryGrowthPolicy {
        self.policy
    }

    pub fn observe(&mut self, sample: MemoryObservation) -> Option<MemoryGrowthDemand> {
        if sample.total_bytes == 0 || sample.working_set_bytes == 0 {
            return None;
        }
        let high = u128::from(sample.working_set_bytes) * 100
            >= u128::from(sample.total_bytes) * u128::from(self.policy.trigger_percent);
        if !high {
            self.awaiting_rearm = false;
            return None;
        }
        if self.awaiting_rearm {
            return None;
        }

        let expanded_mib = u64::try_from(
            u128::from(sample.total_bytes)
                .checked_mul(u128::from(100 + self.policy.growth_percent))?
                .div_ceil(u128::from(100 * MIB)),
        )
        .ok()?;
        let increment = u64::from(self.policy.increment_mib);
        let requested_memory_mib = expanded_mib.div_ceil(increment).checked_mul(increment)?;
        self.awaiting_rearm = true;
        Some(MemoryGrowthDemand {
            working_set_bytes: sample.working_set_bytes,
            total_bytes: sample.total_bytes,
            requested_memory_mib,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_percent(percent: u64) -> MemoryObservation {
        MemoryObservation {
            working_set_bytes: percent,
            total_bytes: 100,
        }
    }

    fn policy() -> MemoryGrowthPolicy {
        MemoryGrowthPolicy {
            trigger_percent: 80,
            growth_percent: 50,
            sample_interval: Duration::from_secs(1),
            increment_mib: 128,
        }
    }

    #[test]
    fn first_crossing_grows_capacity_by_half_and_waits_for_rearm() {
        let mut tracker = MemoryGrowthTracker::new(policy()).unwrap();
        let sample = MemoryObservation {
            working_set_bytes: 3_300 * MIB,
            total_bytes: 4_096 * MIB,
        };
        let demand = tracker.observe(sample).unwrap();
        assert_eq!(demand.requested_memory_mib, 6_144);
        assert_eq!(tracker.observe(sample), None);
        assert_eq!(tracker.observe(sample), None);
    }

    #[test]
    fn dropping_below_the_trigger_rearms_the_next_crossing() {
        let mut tracker = MemoryGrowthTracker::new(policy()).unwrap();
        let high = MemoryObservation {
            working_set_bytes: 900 * MIB,
            total_bytes: 1_024 * MIB,
        };
        let low = MemoryObservation {
            working_set_bytes: 500 * MIB,
            total_bytes: 1_024 * MIB,
        };
        assert!(tracker.observe(high).is_some());
        assert_eq!(tracker.observe(low), None);
        assert!(tracker.observe(high).is_some());
    }

    #[test]
    fn meminfo_uses_available_memory_as_the_reclaimable_credit() {
        let sample = parse_proc_meminfo(
            "MemTotal:        4194304 kB\nMemFree:          100000 kB\nMemAvailable:    786432 kB\n",
        )
        .unwrap();
        assert_eq!(sample.total_bytes, 4 * 1024 * MIB);
        assert_eq!(sample.working_set_bytes, 3_328 * MIB);
        assert!(parse_proc_meminfo("MemTotal: nope kB\nMemAvailable: 1 kB\n").is_none());
    }

    #[test]
    fn host_alignment_is_relative_to_non_incremental_boot_ram() {
        assert_eq!(align_growth_target_mib(1_000, 1_152, 128), Some(1_256));
        assert_eq!(align_growth_target_mib(1_000, 1_000, 128), Some(1_000));
        assert_eq!(
            align_growth_target_mib(u64::MAX, u64::MAX, 128),
            Some(u64::MAX)
        );
    }

    #[test]
    fn shrink_starts_after_ten_consecutive_samples_below_thirty_five_percent() {
        let mut tracker = MemoryShrinkTracker::default();
        for _ in 0..9 {
            assert_eq!(
                tracker.observe(sample_percent(34)),
                MemoryShrinkDecision::Continue
            );
        }
        assert_eq!(
            tracker.observe(sample_percent(34)),
            MemoryShrinkDecision::StartShrink
        );
    }

    #[test]
    fn shrink_monitoring_cancels_after_ten_consecutive_samples_above_thirty_five_percent() {
        let mut tracker = MemoryShrinkTracker::default();
        for _ in 0..5 {
            assert_eq!(
                tracker.observe(sample_percent(34)),
                MemoryShrinkDecision::Continue
            );
        }
        for _ in 0..9 {
            assert_eq!(
                tracker.observe(sample_percent(36)),
                MemoryShrinkDecision::Continue
            );
        }
        assert_eq!(
            tracker.observe(sample_percent(36)),
            MemoryShrinkDecision::CancelMonitoring
        );
    }

    #[test]
    fn mixed_low_and_high_samples_keep_monitoring_and_restart_consecutive_count() {
        let mut tracker = MemoryShrinkTracker::default();
        for _ in 0..5 {
            assert_eq!(
                tracker.observe(sample_percent(34)),
                MemoryShrinkDecision::Continue
            );
        }
        for _ in 0..2 {
            assert_eq!(
                tracker.observe(sample_percent(36)),
                MemoryShrinkDecision::Continue
            );
        }
        for _ in 0..9 {
            assert_eq!(
                tracker.observe(sample_percent(34)),
                MemoryShrinkDecision::Continue
            );
        }
        assert_eq!(
            tracker.observe(sample_percent(34)),
            MemoryShrinkDecision::StartShrink
        );
    }

    #[test]
    fn exact_threshold_resets_streaks_but_keeps_monitoring() {
        let mut tracker = MemoryShrinkTracker::default();
        for _ in 0..5 {
            tracker.observe(sample_percent(34));
        }
        assert_eq!(
            tracker.observe(sample_percent(35)),
            MemoryShrinkDecision::Continue
        );
        for _ in 0..9 {
            assert_eq!(
                tracker.observe(sample_percent(34)),
                MemoryShrinkDecision::Continue
            );
        }
        assert_eq!(
            tracker.observe(sample_percent(34)),
            MemoryShrinkDecision::StartShrink
        );
    }

    #[test]
    fn shrink_target_uses_boot_floor_and_rounds_up_to_hotplug_increment() {
        let at_floor = MemoryObservation {
            working_set_bytes: 200 * MIB,
            total_bytes: 1_024 * MIB,
        };
        assert_eq!(memory_shrink_target_mib(at_floor, 512, 128), 512);
        assert_eq!(memory_shrink_target_mib(at_floor, 600, 128), 600);

        let aligned_up = MemoryObservation {
            working_set_bytes: 700 * MIB,
            total_bytes: 2_048 * MIB,
        };
        assert_eq!(memory_shrink_target_mib(aligned_up, 512, 128), 1_792);
        assert_eq!(memory_shrink_target_mib(aligned_up, 600, 128), 1_752);
    }
}
