use super::*;
use std::{fs, os::unix::ffi::OsStrExt};

#[derive(Default, Debug)]
pub struct HostSample {
    pub host_overhead_cpu_milli: u64,
    pub host_overhead_mem_mib: u64,
    pub cpu_load_avg: u64,
    pub cpu_util_pct: u64,
    pub mem_util_pct: u64,
    pub disk_used_bytes: u64,
    pub disk_total_bytes: u64,
    pub cpu_psi_some: u64,
    pub mem_psi_some: u64,
}
pub trait SampleSource: Send + Sync {
    fn read(&self) -> BoxFuture<'_, io::Result<HostSample>>;
}
#[derive(Clone)]
pub struct LinuxSampler {
    data: PathBuf,
    parent: PathBuf,
    cores: u64,
    previous: Arc<Mutex<Option<Counters>>>,
}
#[derive(Clone, Copy)]
struct Counters {
    total: u64,
    busy: u64,
    guest: u64,
    at: std::time::Instant,
}

fn number(s: Option<&str>) -> io::Result<u64> {
    s.and_then(|s| s.parse().ok())
        .ok_or(invalid("invalid kernel counter"))
}
fn rate(s: Option<&str>) -> io::Result<f64> {
    s.and_then(|s| s.parse().ok())
        .ok_or(invalid("invalid rate"))
}
fn psi(path: &str) -> io::Result<u64> {
    let data = fs::read_to_string(path)?;
    Ok((rate(
        data.split_whitespace()
            .nth(1)
            .and_then(|v| v.strip_prefix("avg10=")),
    )? * 100.0)
        .round() as u64)
}
impl LinuxSampler {
    pub fn new(data: PathBuf, parent: PathBuf, cores: u64) -> Self {
        Self {
            data,
            parent,
            cores: cores.max(1),
            previous: Arc::default(),
        }
    }
    fn collect(&self) -> io::Result<HostSample> {
        let data = std::ffi::CString::new(self.data.as_os_str().as_bytes())?;
        let mut stat = std::mem::MaybeUninit::uninit();
        // SAFETY: the path is NUL terminated, and statvfs initializes stat on success.
        let disk = unsafe {
            if libc::statvfs(data.as_ptr(), stat.as_mut_ptr()) != 0 {
                return Err(io::Error::last_os_error());
            }
            stat.assume_init()
        };
        let mem = fs::read_to_string("/proc/meminfo")?;
        let field = |name: &str| {
            number(
                mem.lines()
                    .find_map(|l| l.strip_prefix(name))
                    .and_then(|v| v.split_whitespace().next()),
            )
        };
        let total = field("MemTotal:")?;
        let used = total.saturating_sub(field("MemAvailable:")?);
        let guest_mem = fs::read_to_string(self.parent.join("memory.current"))
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or_default();
        let stat = fs::read_to_string("/proc/stat")?;
        let ticks = stat
            .lines()
            .next()
            .unwrap_or_default()
            .split_whitespace()
            .skip(1)
            .take(8)
            .map(|s| number(Some(s)))
            .collect::<io::Result<Vec<_>>>()?;
        if ticks.len() < 5 {
            return Err(invalid("short cpu stats"));
        }
        let sum = ticks.iter().sum::<u64>();
        let guest = fs::read_to_string(self.parent.join("cpu.stat"))
            .ok()
            .and_then(|s| {
                s.lines()
                    .find_map(|l| l.strip_prefix("usage_usec ")?.parse().ok())
            })
            .unwrap_or_default();
        let current = Counters {
            total: sum,
            busy: sum - ticks[3] - ticks[4],
            guest,
            at: std::time::Instant::now(),
        };
        let prior = self.previous.lock().unwrap().replace(current);
        let (cpu, box_cpu) = prior
            .map(|p| {
                let elapsed = current.at.duration_since(p.at).as_micros().max(1) as u64;
                (
                    current.busy.saturating_sub(p.busy) * 1000
                        / current.total.saturating_sub(p.total).max(1),
                    current.guest.saturating_sub(p.guest) * 1000 / elapsed,
                )
            })
            .unwrap_or((current.busy * 1000 / sum.max(1), 0));
        let load = fs::read_to_string("/proc/loadavg")?;
        Ok(HostSample {
            host_overhead_cpu_milli: (cpu * self.cores).saturating_sub(box_cpu),
            host_overhead_mem_mib: used.saturating_sub(guest_mem / 1024) / 1024,
            cpu_load_avg: (rate(load.split_whitespace().nth(2))? * 1000.0 / self.cores as f64)
                .round() as u64,
            cpu_util_pct: (cpu / 10).min(100),
            mem_util_pct: used * 100 / total.max(1),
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
    fn read(&self) -> BoxFuture<'_, io::Result<HostSample>> {
        let this = self.clone();
        Box::pin(async move { tokio::task::spawn_blocking(move || this.collect()).await? })
    }
}
