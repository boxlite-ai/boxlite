use super::*;
use std::{fs, os::unix::ffi::OsStrExt, time::Instant};

#[derive(Clone, Copy, Debug, Default)]
pub struct Load {
    pub cpu_milli: u64,
    pub memory_mib: u64,
    pub usage_cpu_milli: u64,
    pub usage_mem_mib: u64,
    pub cpu_util_pct: u64,
    pub mem_util_pct: u64,
}

#[derive(Default, Debug)]
pub struct HostSample {
    pub host_overhead_cpu_milli: u64,
    pub host_overhead_mem_mib: u64,
    pub cpu_load_avg: u64,
    pub disk_used_bytes: u64,
    pub disk_total_bytes: u64,
    pub cpu_psi_some: u64,
    pub mem_psi_some: u64,
}

pub trait SampleSource: Send + Sync {
    /// None establishes a baseline without publishing a utilization value.
    fn load(&self) -> BoxFuture<'_, io::Result<Option<Load>>>;
    fn read(&self, load: Load) -> BoxFuture<'_, io::Result<HostSample>>;
}

#[derive(Clone)]
pub struct LinuxSampler {
    data: PathBuf,
    parent: PathBuf,
    counters: Arc<Mutex<Counters>>,
}
#[derive(Default)]
struct Counters {
    previous: Option<Cpu>,
    overhead: Option<(Cpu, u64)>,
    last_overhead: Option<u64>,
}

#[derive(Clone, Copy)]
struct Cpu {
    total: u64,
    busy: u64,
    cores: u64,
    at: Instant,
}

fn number(s: Option<&str>) -> io::Result<u64> {
    s.and_then(|s| s.parse().ok())
        .ok_or(invalid("invalid kernel counter"))
}
fn rate(s: Option<&str>) -> io::Result<f64> {
    s.and_then(|s| s.parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v >= 0.)
        .ok_or(invalid("invalid rate"))
}
fn psi(path: &str) -> io::Result<u64> {
    let data = fs::read_to_string(path)?;
    Ok((rate(
        data.split_whitespace()
            .nth(1)
            .and_then(|v| v.strip_prefix("avg10=")),
    )? * 100.)
        .round() as u64)
}

impl Cpu {
    fn parse(stat: &str) -> io::Result<Self> {
        let mut rows = stat.lines();
        let mut row = rows.next().unwrap_or_default().split_whitespace();
        if row.next() != Some("cpu") {
            return Err(invalid("missing aggregate CPU counters"));
        }
        // guest and guest_nice are included in user and nice.
        let mut ticks = [0; 8];
        for tick in &mut ticks {
            *tick = number(row.next())?;
        }
        let cores = rows
            .take_while(|s| {
                s.strip_prefix("cpu")
                    .is_some_and(|id| id.starts_with(|c: char| c.is_ascii_digit()))
            })
            .count() as u64;
        if cores == 0 {
            return Err(invalid("missing online CPU count"));
        }
        let total = ticks
            .iter()
            .try_fold(0u64, |n, t| n.checked_add(*t))
            .ok_or(invalid("CPU overflow"))?;
        Ok(Self {
            total,
            busy: total - ticks[3] - ticks[4],
            cores,
            at: Instant::now(),
        })
    }
    fn usage(self, prior: Self) -> Option<u64> {
        let total = self.total.checked_sub(prior.total)?;
        let busy = self.busy.checked_sub(prior.busy)?;
        if total == 0 || busy > total || self.cores != prior.cores {
            return None;
        }
        Some((u128::from(busy) * u128::from(self.cores * 1000) / u128::from(total)) as u64)
    }
}

impl LinuxSampler {
    pub fn new(data: PathBuf, parent: PathBuf) -> Self {
        Self {
            data,
            parent,
            counters: Arc::default(),
        }
    }
    fn guest_cpu(&self) -> io::Result<u64> {
        let s = fs::read_to_string(self.parent.join("cpu.stat"))?;
        number(s.lines().find_map(|l| l.strip_prefix("usage_usec ")))
    }
    fn measure(&self) -> io::Result<Option<Load>> {
        let cpu = Cpu::parse(&fs::read_to_string("/proc/stat")?)?;
        let mem = fs::read_to_string("/proc/meminfo")?;
        let field = |name| {
            number(
                mem.lines()
                    .find_map(|l| l.strip_prefix(name))
                    .and_then(|v| v.split_whitespace().next()),
            )
        };
        let total = field("MemTotal:")?;
        let used = total
            .checked_sub(field("MemAvailable:")?)
            .ok_or(invalid("invalid memory counters"))?;
        if total < 1024 {
            return Err(invalid("missing physical memory"));
        }
        let previous = self.counters.lock().unwrap().previous.replace(cpu);
        let Some(usage) = previous.and_then(|p| cpu.usage(p)) else {
            let guest = self.guest_cpu();
            let mut counters = self.counters.lock().unwrap();
            counters.last_overhead = None;
            counters.overhead = Some((cpu, guest?));
            return Ok(None);
        };
        Ok(Some(Load {
            cpu_milli: cpu.cores * 1000,
            memory_mib: total / 1024,
            usage_cpu_milli: usage,
            usage_mem_mib: used / 1024,
            cpu_util_pct: usage / (cpu.cores * 10),
            mem_util_pct: used * 100 / total,
        }))
    }
    fn overhead(&self) -> io::Result<u64> {
        let guest = self.guest_cpu()?;
        let mut counters = self.counters.lock().unwrap();
        let cpu = counters.previous.ok_or(invalid("missing CPU baseline"))?;
        // A control change may cause a second heartbeat within the same
        // one-second CPU interval. Keep the previous pair of endpoints.
        if counters
            .overhead
            .is_some_and(|(prior, _)| prior.at == cpu.at)
        {
            return counters
                .last_overhead
                .ok_or(invalid("missing CPU interval"));
        }
        counters.last_overhead = None;
        let (prior, old_guest) = counters
            .overhead
            .replace((cpu, guest))
            .ok_or(invalid("missing cgroup baseline"))?;
        let elapsed = cpu.at.duration_since(prior.at).as_micros();
        let host = cpu.usage(prior).ok_or(invalid("missing CPU interval"))?;
        let guest = guest
            .checked_sub(old_guest)
            .ok_or(invalid("cgroup CPU reset"))?;
        let guest_cpu = (u128::from(guest) * 1000 / elapsed.max(1)) as u64;
        let overhead = host.saturating_sub(guest_cpu);
        counters.last_overhead = Some(overhead);
        Ok(overhead)
    }
    fn collect(&self, load: Load) -> io::Result<HostSample> {
        let host_overhead_cpu_milli = self.overhead()?;
        let guest_mem = fs::read_to_string(self.parent.join("memory.current"))?;
        let guest_mib = number(Some(guest_mem.trim()))? / (1 << 20);
        let data = std::ffi::CString::new(self.data.as_os_str().as_bytes())?;
        let mut stat = std::mem::MaybeUninit::uninit();
        // SAFETY: the path is NUL terminated, and statvfs initializes stat on success.
        let disk = unsafe {
            if libc::statvfs(data.as_ptr(), stat.as_mut_ptr()) != 0 {
                return Err(io::Error::last_os_error());
            }
            stat.assume_init()
        };
        let avg = fs::read_to_string("/proc/loadavg")?;
        Ok(HostSample {
            host_overhead_cpu_milli,
            host_overhead_mem_mib: load.usage_mem_mib.saturating_sub(guest_mib),
            cpu_load_avg: (rate(avg.split_whitespace().nth(2))? * 1_000_000.
                / load.cpu_milli as f64)
                .round() as u64,
            disk_total_bytes: bytes(disk.f_blocks, disk.f_frsize),
            disk_used_bytes: bytes(disk.f_blocks - disk.f_bfree, disk.f_frsize),
            cpu_psi_some: psi("/proc/pressure/cpu")?,
            mem_psi_some: psi("/proc/pressure/memory")?,
        })
    }
}
fn bytes(blocks: impl Into<u64>, size: impl Into<u64>) -> u64 {
    blocks.into() * size.into()
}
impl SampleSource for LinuxSampler {
    fn load(&self) -> BoxFuture<'_, io::Result<Option<Load>>> {
        let this = self.clone();
        Box::pin(async move { tokio::task::spawn_blocking(move || this.measure()).await? })
    }
    fn read(&self, load: Load) -> BoxFuture<'_, io::Result<HostSample>> {
        let this = self.clone();
        Box::pin(async move { tokio::task::spawn_blocking(move || this.collect(load)).await? })
    }
}

#[test]
fn cpu_usage_requires_two_valid_counters_with_the_same_core_count() {
    let start = Cpu::parse("cpu 8 0 2 90 0 0 0 0 0 0\ncpu0\ncpu1").unwrap();
    let end = Cpu::parse("cpu 30 0 5 150 15 0 0 0 9 0\ncpu0\ncpu1").unwrap();
    assert_eq!(end.usage(start), Some(500));
    assert_eq!(start.usage(start), None);
    assert_eq!(start.usage(end), None);
    assert_eq!(Cpu { cores: 3, ..end }.usage(start), None);
    assert!(Cpu::parse("cpu 1 2 3\ncpu0").is_err());
}
