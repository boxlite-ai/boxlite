//! CPU accounting for one container lifetime.

#[derive(Debug)]
struct CpuSample {
    window: u64,
    usage_usec: u64,
    monotonic_ns: u64,
}

#[derive(Debug, Default)]
pub(crate) struct CpuSampler {
    configured_cores: Option<f64>,
    previous: Option<CpuSample>,
}

fn quota_cores((quota, period): (i64, u64)) -> Option<f64> {
    (quota > 0 && period > 0).then(|| quota as f64 / period as f64)
}

impl CpuSampler {
    pub(crate) fn new(limits: Option<(i64, u64)>) -> Self {
        Self {
            configured_cores: limits.and_then(quota_cores),
            previous: None,
        }
    }

    pub(crate) fn observe(
        &mut self,
        window: u64,
        usage_usec: Option<u64>,
        monotonic_ns: u64,
        (quota, period): (Option<i64>, Option<u64>),
        online_cpus: u32,
    ) -> Option<f32> {
        let usage_usec = usage_usec?;
        if monotonic_ns == 0
            || self
                .previous
                .as_ref()
                .is_some_and(|p| monotonic_ns <= p.monotonic_ns)
        {
            return None;
        }
        let cores = quota
            .zip(period)
            .and_then(quota_cores)
            .or(self.configured_cores)
            .or_else(|| (online_cpus > 0).then_some(f64::from(online_cpus)))?;
        // A new window or a counter reset establishes a baseline without reporting a rate.
        let previous = self.previous.replace(CpuSample {
            window,
            usage_usec,
            monotonic_ns,
        })?;
        if previous.window != window {
            return None;
        }
        let used_ns = usage_usec.checked_sub(previous.usage_usec)? as f64 * 1_000.0;
        let available_ns = (monotonic_ns - previous.monotonic_ns) as f64 * cores;
        Some((100.0 * used_ns / available_ns).min(100.0) as f32)
    }
}

#[cfg(test)]
#[path = "tests/cpu_metrics.rs"]
mod tests;
