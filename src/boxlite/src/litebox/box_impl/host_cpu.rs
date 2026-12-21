//! CPU time charged to one live Box on the host.
use std::time::{Duration, Instant};

use crate::BoxID;
use crate::runtime::constants::vm_defaults::DEFAULT_CPUS;
use crate::runtime::options::BoxOptions;
use crate::vmm::VmHandle;

#[derive(Default)]
pub(super) struct CpuSampler {
    pub(super) window: u64,
    previous: Option<CpuSample>,
}

pub(super) struct CpuSample {
    at: Instant,
    usage: Duration,
    cores: f64,
}

impl CpuSampler {
    pub(super) fn reset(&mut self) {
        self.window = self.window.wrapping_add(1);
        self.previous = None;
    }

    pub(super) fn observe(&mut self, window: u64, sample: CpuSample) -> Option<f32> {
        // A request can outlive a pause or finish after a newer sample.
        if window != self.window || self.previous.as_ref().is_some_and(|p| p.at >= sample.at) {
            return None;
        }
        let previous = self.previous.replace(sample)?;
        let current = self.previous.as_ref()?;
        if previous.cores != current.cores {
            return None;
        }
        let used = current.usage.checked_sub(previous.usage)?.as_secs_f64();
        let budget = current.at.duration_since(previous.at).as_secs_f64() * current.cores;
        Some((100.0 * used / budget).min(100.0) as f32)
    }
}

pub(super) async fn sample(vm: &VmHandle, id: &BoxID, options: &BoxOptions) -> Option<CpuSample> {
    let cores = options.cpus.unwrap_or(f64::from(DEFAULT_CPUS));
    let vm = vm.clone();
    #[cfg(target_os = "linux")]
    let id = id.clone();
    #[cfg(not(target_os = "linux"))]
    let _ = id;
    tokio::task::spawn_blocking(move || {
        #[cfg(target_os = "linux")]
        {
            let path = crate::jailer::cgroup::cgroup_path(id.as_str());
            read_cgroup(&path, vm.pid(), cores)
        }
        #[cfg(target_os = "macos")]
        {
            let usage = process_cpu_time(vm.pid())?;
            vm.is_running().then(|| CpuSample {
                at: Instant::now(),
                usage,
                cores,
            })
        }
    })
    .await
    .ok()
    .flatten()
}

#[cfg(any(target_os = "linux", test))]
fn read_cgroup(path: &std::path::Path, pid: u32, configured: f64) -> Option<CpuSample> {
    let read = |file: &str| std::fs::read_to_string(path.join(file)).ok();
    if !read("cgroup.procs")?.lines().any(|s| s.parse() == Ok(pid)) {
        return None;
    }
    let cores = match read("cpu.max") {
        None => configured,
        Some(limit) => {
            let mut fields = limit.split_ascii_whitespace();
            match fields.next()? {
                "max" => configured,
                quota => {
                    let period = fields.next()?.parse::<u64>().ok()?;
                    if period == 0 {
                        return None;
                    }
                    quota.parse::<u64>().ok()? as f64 / period as f64
                }
            }
        }
    };
    if cores <= 0.0 {
        return None;
    }
    let micros = read("cpu.stat")?.lines().find_map(|line| {
        let mut fields = line.split_ascii_whitespace();
        if fields.next()? != "usage_usec" {
            return None;
        }
        fields.next()?.parse().ok()
    })?;
    Some(CpuSample {
        at: Instant::now(),
        usage: Duration::from_micros(micros),
        cores,
    })
}

#[cfg(target_os = "macos")]
#[allow(deprecated)] // libc exposes the Mach timebase on Darwin.
fn process_cpu_time(pid: u32) -> Option<Duration> {
    let mut task = std::mem::MaybeUninit::<libc::proc_taskinfo>::uninit();
    let size = std::mem::size_of::<libc::proc_taskinfo>() as i32;
    let mut scale = libc::mach_timebase_info { numer: 0, denom: 0 };
    // SAFETY: the buffers have the exact Darwin ABI types and are read only on success.
    let task = unsafe {
        if libc::proc_pidinfo(
            pid as i32,
            libc::PROC_PIDTASKINFO,
            0,
            task.as_mut_ptr().cast(),
            size,
        ) != size
            || libc::mach_timebase_info(&mut scale) != 0
        {
            return None;
        }
        task.assume_init()
    };
    let ticks = task.pti_total_user.checked_add(task.pti_total_system)?;
    let ns = u128::from(ticks) * u128::from(scale.numer) / u128::from(scale.denom);
    Some(Duration::from_nanos(ns.try_into().ok()?))
}

#[cfg(test)]
#[path = "tests/host_cpu.rs"]
mod tests;
