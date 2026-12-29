//! Pure-Rust resident `BoxliteRuntime` ComputeSDK Burst TTI benchmark.
//!
//! Compares Cold boot vs Warm app-snapshot restore (`MAP_PRIVATE` file-backed
//! by default, or sparse anon-THP when `BOXLITE_VMM_USE_THP=1` and host THP is
//! active)
//! with zero HTTP / `boxlite serve` overhead, aligned with production defaults:
//! `NetworkSpec::Enabled { allow_net: [] }`, `SecurityOptions::default()`
//! (`jailer_enabled: true`), `disk_size_gb: None`, and no container overrides.
//!
//! Build & run on Linux x86_64 with KVM and `native` feature:
//! ```sh
//! cargo build --release -p boxlite --features native,krun,gvproxy --example app_snapshot_burst_tti
//! ./target/release/examples/app_snapshot_burst_tti \
//!   --mode ab \
//!   --vmm native \
//!   --cold-vmm native \
//!   --kernel /path/to/vmlinux \
//!   --home /tmp/boxlite-burst-tti \
//!   --concurrency 32 \
//!   --rounds 2
//! ```
//!
//! To compare Libkrun Cold (e.g. `KRUN_USE_THP=1`) against Native Warm:
//! ```sh
//! KRUN_USE_THP=1 ./target/release/examples/app_snapshot_burst_tti \
//!   --mode ab \
//!   --vmm native \
//!   --cold-vmm libkrun \
//!   --kernel /path/to/vmlinux \
//!   --home /tmp/boxlite-burst-tti \
//!   --concurrency 32 \
//!   --rounds 2
//! ```

use boxlite::experimental::custom_kernel::{self, KernelFormat, KernelOptions};
use boxlite::experimental::{ExperimentalFeature, RuntimeBuilder};
use boxlite::runtime::options::{BoxOptions, BoxliteOptions, NetworkSpec, RootfsSpec};
use boxlite::{
    AppSnapshotConfig, AppSnapshotProfile, BoxCommand, BoxMetrics, BoxliteError, BoxliteResult,
    BoxliteRuntime, LiteBox, PrepareAppSnapshotsOptions, PreparedAppSnapshot, SecurityOptions,
    VmmKind,
};
use futures::StreamExt;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::Barrier;
use tokio::task::JoinSet;
use tracing_subscriber::EnvFilter;

const DEFAULT_IMAGE: &str = "ghcr.io/boxlite-ai/boxlite-agent-node:v0.1.0";
const DEFAULT_CPUS: u8 = 1;
const DEFAULT_MEMORY_MIB: u32 = 256;
const DEFAULT_CONCURRENCY: usize = 32;
const DEFAULT_ROUNDS: usize = 2;
const DEFAULT_CMD: &str = "node -v";
const WARMUP_TIMEOUT_SECS: u64 = 60;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Cold,
    Warm,
    Ab,
}

impl Mode {
    fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "cold" => Ok(Self::Cold),
            "warm" => Ok(Self::Warm),
            "ab" => Ok(Self::Ab),
            other => Err(format!(
                "invalid --mode {other:?}; expected cold, warm, or ab"
            )),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Cold => "cold",
            Self::Warm => "warm",
            Self::Ab => "ab",
        }
    }

    fn includes_warm(self) -> bool {
        matches!(self, Self::Warm | Self::Ab)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Group {
    Cold,
    Warm,
}

impl Group {
    fn label(self) -> &'static str {
        match self {
            Self::Cold => "COLD",
            Self::Warm => "WARM",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CliArgs {
    mode: Mode,
    vmm: VmmKind,
    cold_vmm: VmmKind,
    kernel: Option<PathBuf>,
    home: Option<PathBuf>,
    image: String,
    pin_digest: bool,
    cpus: u8,
    memory_mib: u32,
    concurrency: usize,
    rounds: usize,
    cmd: String,
    cmd_vec: Vec<String>,
    serial_baseline: bool,
    sample_smaps: bool,
}

fn parse_bool(flag: &str, raw: &str) -> Result<bool, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Ok(true),
        "false" | "0" | "no" | "off" => Ok(false),
        other => Err(format!(
            "invalid {flag} value {other:?}; expected true or false"
        )),
    }
}

fn parse_vmm(flag: &str, raw: &str) -> Result<VmmKind, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "native" => Ok(VmmKind::Native),
        "libkrun" => Ok(VmmKind::Libkrun),
        other => Err(format!(
            "invalid {flag} value {other:?}; expected native or libkrun"
        )),
    }
}

fn split_command_line(input: &str) -> Result<Vec<String>, String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut chars = input.chars().peekable();
    let mut in_single = false;
    let mut in_double = false;
    let mut token_started = false;

    while let Some(ch) = chars.next() {
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                current.push(ch);
            }
            continue;
        }
        if in_double {
            match ch {
                '"' => in_double = false,
                '\\' => {
                    let Some(next) = chars.next() else {
                        return Err("trailing backslash in --cmd".into());
                    };
                    if matches!(next, '$' | '`' | '"' | '\\') {
                        current.push(next);
                    } else {
                        current.push('\\');
                        current.push(next);
                    }
                }
                other => current.push(other),
            }
            continue;
        }
        match ch {
            '\'' => {
                in_single = true;
                token_started = true;
            }
            '"' => {
                in_double = true;
                token_started = true;
            }
            '\\' => {
                let Some(next) = chars.next() else {
                    return Err("trailing backslash in --cmd".into());
                };
                current.push(next);
                token_started = true;
            }
            c if c.is_whitespace() => {
                if token_started {
                    args.push(std::mem::take(&mut current));
                    token_started = false;
                }
            }
            other => {
                current.push(other);
                token_started = true;
            }
        }
    }

    if in_single || in_double {
        return Err("unterminated quote in --cmd".into());
    }
    if token_started {
        args.push(current);
    }
    if args.is_empty() {
        return Err("--cmd must not be empty".into());
    }
    Ok(args)
}

fn next_flag_value<I>(flag: &str, iter: &mut I) -> Result<String, String>
where
    I: Iterator<Item = String>,
{
    iter.next()
        .ok_or_else(|| format!("missing value for {flag}"))
}

fn parse_args_from<I>(args: I) -> Result<CliArgs, String>
where
    I: IntoIterator<Item = String>,
{
    let mut mode = Mode::Ab;
    let mut vmm = VmmKind::Native;
    let mut cold_vmm: Option<VmmKind> = None;
    let mut kernel: Option<PathBuf> = None;
    let mut home: Option<PathBuf> = None;
    let mut image = DEFAULT_IMAGE.to_string();
    let mut pin_digest = true;
    let mut cpus = DEFAULT_CPUS;
    let mut memory_mib = DEFAULT_MEMORY_MIB;
    let mut concurrency = DEFAULT_CONCURRENCY;
    let mut rounds = DEFAULT_ROUNDS;
    let mut cmd = DEFAULT_CMD.to_string();
    let mut serial_baseline = true;
    let mut sample_smaps = true;

    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        let (flag, inline_value) = match arg.split_once('=') {
            Some((k, v)) if k.starts_with("--") => (k, Some(v.to_string())),
            _ => (arg.as_str(), None),
        };
        let take_value = |iter: &mut _| -> Result<String, String> {
            match inline_value.clone() {
                Some(v) => Ok(v),
                None => next_flag_value(flag, iter),
            }
        };

        match flag {
            "-h" | "--help" => return Err(usage_text().to_string()),
            "--mode" => mode = Mode::parse(&take_value(&mut iter)?)?,
            "--vmm" => vmm = parse_vmm("--vmm", &take_value(&mut iter)?)?,
            "--cold-vmm" => cold_vmm = Some(parse_vmm("--cold-vmm", &take_value(&mut iter)?)?),
            "--kernel" => kernel = Some(PathBuf::from(take_value(&mut iter)?)),
            "--home" => home = Some(PathBuf::from(take_value(&mut iter)?)),
            "--image" => image = take_value(&mut iter)?,
            "--pin-digest" => pin_digest = parse_bool("--pin-digest", &take_value(&mut iter)?)?,
            "--cpus" => {
                cpus = take_value(&mut iter)?
                    .parse::<u8>()
                    .map_err(|e| format!("invalid --cpus: {e}"))?;
            }
            "--memory" => {
                memory_mib = take_value(&mut iter)?
                    .parse::<u32>()
                    .map_err(|e| format!("invalid --memory: {e}"))?;
            }
            "--concurrency" => {
                concurrency = take_value(&mut iter)?
                    .parse::<usize>()
                    .map_err(|e| format!("invalid --concurrency: {e}"))?;
            }
            "--rounds" => {
                rounds = take_value(&mut iter)?
                    .parse::<usize>()
                    .map_err(|e| format!("invalid --rounds: {e}"))?;
            }
            "--cmd" => cmd = take_value(&mut iter)?,
            "--serial-baseline" => {
                serial_baseline = parse_bool("--serial-baseline", &take_value(&mut iter)?)?;
            }
            "--sample-smaps" => {
                sample_smaps = parse_bool("--sample-smaps", &take_value(&mut iter)?)?;
            }
            other => return Err(format!("unknown argument {other:?}\n\n{}", usage_text())),
        }
    }

    if image.trim().is_empty() {
        return Err("--image must not be empty".into());
    }
    if cpus == 0 {
        return Err("--cpus must be >= 1".into());
    }
    if memory_mib == 0 {
        return Err("--memory must be >= 1".into());
    }
    if concurrency == 0 {
        return Err("--concurrency must be >= 1".into());
    }
    if rounds == 0 {
        return Err("--rounds must be >= 1".into());
    }
    let cmd_vec = split_command_line(&cmd)?;
    let cold_vmm = cold_vmm.unwrap_or(vmm);

    if mode.includes_warm() && vmm != VmmKind::Native {
        return Err(
            "warm app-snapshot mode requires --vmm native (use --cold-vmm libkrun for Libkrun cold vs Native warm)"
                .into(),
        );
    }

    let parsed = CliArgs {
        mode,
        vmm,
        cold_vmm,
        kernel,
        home,
        image,
        pin_digest,
        cpus,
        memory_mib,
        concurrency,
        rounds,
        cmd,
        cmd_vec,
        serial_baseline,
        sample_smaps,
    };

    if parsed
        .kernel
        .as_ref()
        .is_some_and(|p| p.as_os_str().is_empty())
    {
        return Err("--kernel path must not be empty".into());
    }

    Ok(parsed)
}

fn usage_text() -> &'static str {
    "Usage: app_snapshot_burst_tti [OPTIONS]

Options:
  --mode <cold|warm|ab>          Benchmark mode (default: ab)
  --vmm <native|libkrun>         Primary / warm VMM engine (default: native)
  --cold-vmm <native|libkrun>    Cold group VMM engine (default: same as --vmm)
  --kernel <path>                Optional ELF guest kernel override (defaults to built-in native kernel)
  --home <dir>                   Isolated BOXLITE_HOME directory
  --image <ref>                  OCI image reference (default: ghcr.io/boxlite-ai/boxlite-agent-node:v0.1.0)
  --pin-digest <true|false>      Pre-pull and pin image to @sha256:<digest> (default: true)
  --cpus <u8>                    vCPU count per box (default: 1)
  --memory <u32>                 Memory per box in MiB (default: 256)
  --concurrency <usize>          Concurrent burst size per round (default: 32)
  --rounds <usize>               Number of rounds (default: 2)
  --cmd <str>                    Command to execute inside each box (default: \"node -v\")
  --serial-baseline <true|false> Run 1c serial check before each burst (default: true)
  --sample-smaps <true|false>    Read /proc/<pid>/smaps_rollup on Linux before stop (default: true)
  -h, --help                     Show this help message"
}

fn is_valid_sha256_digest(digest: &str) -> bool {
    matches!(
        digest.strip_prefix("sha256:"),
        Some(hex) if hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit())
    )
}

fn pin_image_ref(image_ref: &str, manifest_digest: &str) -> Result<String, String> {
    let trimmed = image_ref.trim();
    if trimmed.is_empty() {
        return Err("image reference must not be empty".into());
    }
    let digest = manifest_digest.trim().to_ascii_lowercase();
    if !is_valid_sha256_digest(&digest) {
        return Err(format!(
            "invalid manifest digest {manifest_digest:?}; expected sha256:<64 hex chars>"
        ));
    }
    if let Some((repo, existing)) = trimmed.split_once('@') {
        if repo.is_empty() {
            return Err(format!("image reference {trimmed:?} is missing repository"));
        }
        let existing_lower = existing.to_ascii_lowercase();
        if !is_valid_sha256_digest(&existing_lower) {
            return Err(format!(
                "invalid image digest {existing:?} in {trimmed:?}; expected sha256:<64 hex chars>"
            ));
        }
        if existing_lower != digest {
            eprintln!(
                "[pre-pull] note: requested digest {existing_lower} differs from resolved platform manifest digest {digest} for {repo}; pinning to resolved manifest digest"
            );
        }
        return Ok(format!("{repo}@{digest}"));
    }

    let repo = match trimmed.rsplit_once(':') {
        Some((name, tag)) if !tag.contains('/') && !tag.is_empty() => name,
        _ => trimmed,
    };
    Ok(format!("{repo}@{digest}"))
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct SmapsRollup {
    rss_kb: u64,
    pss_kb: u64,
    private_clean_kb: u64,
    private_dirty_kb: u64,
    anon_huge_pages_kb: u64,
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn parse_smaps_rollup(content: &str) -> Option<SmapsRollup> {
    let mut rollup = SmapsRollup::default();
    let mut saw_any = false;
    for line in content.lines() {
        let mut parts = line.split_whitespace();
        let Some(key) = parts.next() else {
            continue;
        };
        let Some(value_str) = parts.next() else {
            continue;
        };
        let Ok(value_kb) = value_str.parse::<u64>() else {
            continue;
        };
        match key {
            "Rss:" => {
                rollup.rss_kb = value_kb;
                saw_any = true;
            }
            "Pss:" => {
                rollup.pss_kb = value_kb;
                saw_any = true;
            }
            "Private_Clean:" => {
                rollup.private_clean_kb = value_kb;
                saw_any = true;
            }
            "Private_Dirty:" => {
                rollup.private_dirty_kb = value_kb;
                saw_any = true;
            }
            "AnonHugePages:" => {
                rollup.anon_huge_pages_kb = value_kb;
                saw_any = true;
            }
            _ => {}
        }
    }
    saw_any.then_some(rollup)
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn parse_proc_children(content: &str) -> Vec<u32> {
    content
        .split_whitespace()
        .filter_map(|tok| tok.parse::<u32>().ok())
        .collect()
}

/// Parses `(pid, comm, ppid)` from a `/proc/<pid>/stat` line.
/// Handles spaces and nested parentheses inside `(<comm>)`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn parse_proc_stat_ppid(content: &str) -> Option<(u32, &str, u32)> {
    let open = content.find('(')?;
    let close = content.rfind(')')?;
    if close <= open {
        return None;
    }
    let pid = content[..open].trim().parse::<u32>().ok()?;
    let comm = &content[open + 1..close];
    let mut rest = content[close + 1..].split_whitespace();
    let _state = rest.next()?;
    let ppid = rest.next()?.parse::<u32>().ok()?;
    Some((pid, comm, ppid))
}

#[cfg(target_os = "linux")]
fn read_proc_comm(pid: u32) -> Option<String> {
    let content = std::fs::read_to_string(format!("/proc/{pid}/comm")).ok()?;
    Some(content.trim().to_string())
}

#[cfg(target_os = "linux")]
fn find_descendant_comm_via_children(root_pid: u32, target_comm: &str) -> Option<u32> {
    use std::collections::{HashSet, VecDeque};

    let mut visited = HashSet::new();
    let mut queue = VecDeque::new();
    visited.insert(root_pid);
    queue.push_back(root_pid);

    while let Some(pid) = queue.pop_front() {
        let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
            continue;
        };
        for task in tasks.flatten() {
            let children_path = task.path().join("children");
            let Ok(content) = std::fs::read_to_string(children_path) else {
                continue;
            };
            for child in parse_proc_children(&content) {
                if !visited.insert(child) {
                    continue;
                }
                if read_proc_comm(child).as_deref() == Some(target_comm) {
                    return Some(child);
                }
                queue.push_back(child);
            }
        }
    }
    None
}

#[cfg(target_os = "linux")]
fn find_descendant_comm_via_stat(root_pid: u32, target_comm: &str) -> Option<u32> {
    use std::collections::{HashMap, HashSet, VecDeque};

    let mut children_by_ppid: HashMap<u32, Vec<(u32, String)>> = HashMap::new();
    let entries = std::fs::read_dir("/proc").ok()?;
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        if let Some((parsed_pid, comm, ppid)) = parse_proc_stat_ppid(&stat)
            && parsed_pid == pid
        {
            children_by_ppid
                .entry(ppid)
                .or_default()
                .push((pid, comm.to_string()));
        }
    }

    let mut visited = HashSet::new();
    let mut queue = VecDeque::new();
    visited.insert(root_pid);
    queue.push_back(root_pid);

    while let Some(pid) = queue.pop_front() {
        let Some(children) = children_by_ppid.get(&pid) else {
            continue;
        };
        for (child_pid, comm) in children {
            if !visited.insert(*child_pid) {
                continue;
            }
            if comm == target_comm {
                return Some(*child_pid);
            }
            queue.push_back(*child_pid);
        }
    }
    None
}

#[cfg(any(test, target_os = "linux"))]
fn resolve_smaps_pid_with(
    root_pid: u32,
    read_comm: impl FnOnce(u32) -> Option<String>,
    find_shim: impl FnOnce(u32) -> Option<u32>,
) -> Option<u32> {
    if read_comm(root_pid).as_deref() != Some("bwrap") {
        return Some(root_pid);
    }
    find_shim(root_pid)
}

#[cfg(target_os = "linux")]
fn resolve_smaps_pid(root_pid: u32) -> Option<u32> {
    resolve_smaps_pid_with(root_pid, read_proc_comm, |pid| {
        find_descendant_comm_via_children(pid, "boxlite-shim")
            .or_else(|| find_descendant_comm_via_stat(pid, "boxlite-shim"))
    })
}

#[cfg(target_os = "linux")]
fn read_smaps_rollup(pid: u32) -> Option<SmapsRollup> {
    let target_pid = resolve_smaps_pid(pid)?;
    let path = format!("/proc/{target_pid}/smaps_rollup");
    let content = std::fs::read_to_string(path).ok()?;
    parse_smaps_rollup(&content)
}

#[cfg(not(target_os = "linux"))]
fn read_smaps_rollup(_pid: u32) -> Option<SmapsRollup> {
    None
}

#[derive(Clone, Debug, Default)]
struct BoxMetricsSnapshot {
    image_prepare_ms: Option<f64>,
    filesystem_setup_ms: Option<f64>,
    box_spawn_ms: Option<f64>,
    guest_boot_ms: Option<f64>,
    container_init_ms: Option<f64>,
    total_create_ms: Option<f64>,
}

impl From<BoxMetrics> for BoxMetricsSnapshot {
    fn from(m: BoxMetrics) -> Self {
        Self {
            image_prepare_ms: m.stage_image_prepare_ms().map(|v| v as f64),
            filesystem_setup_ms: m.stage_filesystem_setup_ms().map(|v| v as f64),
            box_spawn_ms: m.stage_box_spawn_ms().map(|v| v as f64),
            guest_boot_ms: m.guest_boot_duration_ms().map(|v| v as f64),
            container_init_ms: m.stage_container_init_ms().map(|v| v as f64),
            total_create_ms: m.total_create_duration_ms().map(|v| v as f64),
        }
    }
}

#[derive(Clone, Debug)]
struct Sample {
    create_ms: f64,
    start_ms: f64,
    exec_ms: f64,
    tti_ms: f64,
    metrics: BoxMetricsSnapshot,
    smaps: Option<SmapsRollup>,
}

#[derive(Clone, Debug)]
struct Stats {
    count: usize,
    p50: f64,
    p95: f64,
    p99: f64,
    min: f64,
    max: f64,
    mean: f64,
}

fn percentile_sorted(sorted: &[f64], p: f64) -> f64 {
    debug_assert!(!sorted.is_empty());
    if sorted.len() == 1 {
        return sorted[0];
    }
    let rank = (p / 100.0).clamp(0.0, 1.0) * (sorted.len() - 1) as f64;
    let lo = rank.floor() as usize;
    let hi = rank.ceil() as usize;
    let frac = rank - lo as f64;
    sorted[lo] + frac * (sorted[hi] - sorted[lo])
}

fn compute_stats(values: &[f64]) -> Option<Stats> {
    if values.is_empty() {
        return None;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let sum: f64 = sorted.iter().sum();
    Some(Stats {
        count: sorted.len(),
        p50: percentile_sorted(&sorted, 50.0),
        p95: percentile_sorted(&sorted, 95.0),
        p99: percentile_sorted(&sorted, 99.0),
        min: sorted[0],
        max: sorted[sorted.len() - 1],
        mean: sum / sorted.len() as f64,
    })
}

fn trim5_by_tti(samples: &[Sample]) -> Vec<&Sample> {
    if samples.is_empty() {
        return Vec::new();
    }
    let mut sorted: Vec<&Sample> = samples.iter().collect();
    sorted.sort_by(|a, b| a.tti_ms.total_cmp(&b.tti_ms));
    let n = sorted.len();
    let target = (0.9 * n as f64).round() as usize;
    let drop = n.saturating_sub(target) / 2;
    if drop * 2 >= n {
        return sorted;
    }
    sorted[drop..n - drop].to_vec()
}

fn compute_score(p50: f64, p95: f64, p99: f64, success_rate: f64) -> f64 {
    100.0 * (1.0 - (0.60 * p50 + 0.25 * p95 + 0.15 * p99) / 10_000.0) * success_rate
}

#[derive(Clone, Debug)]
struct PhaseSummary {
    label: String,
    group: Group,
    vmm: VmmKind,
    wall_ms: f64,
    total_attempts: usize,
    ok_count: usize,
    failures: Vec<String>,
    samples: Vec<Sample>,
}

impl PhaseSummary {
    fn success_rate(&self) -> f64 {
        if self.total_attempts == 0 {
            0.0
        } else {
            self.ok_count as f64 / self.total_attempts as f64
        }
    }
}

fn build_runtime(
    home_dir: &Path,
    app_snapshots: AppSnapshotConfig,
    enable_custom_kernel: bool,
) -> BoxliteResult<BoxliteRuntime> {
    let options = BoxliteOptions {
        home_dir: home_dir.to_path_buf(),
        app_snapshots: Some(app_snapshots),
        ..Default::default()
    };
    let mut builder = RuntimeBuilder::new(options);
    if enable_custom_kernel {
        builder = builder.enable(ExperimentalFeature::CustomKernel);
    }
    builder.build()
}

fn cold_snapshot_config() -> AppSnapshotConfig {
    AppSnapshotConfig {
        enabled: false,
        dir: None,
        profiles: Vec::new(),
    }
}

fn warm_snapshot_config(pinned_image: &str, args: &CliArgs) -> AppSnapshotConfig {
    AppSnapshotConfig {
        enabled: true,
        dir: None,
        profiles: vec![AppSnapshotProfile {
            image: pinned_image.to_string(),
            cpus: f64::from(args.cpus),
            memory_mib: args.memory_mib,
            disk_size_gb: None,
            network_enabled: true,
            nested_virtualization: false,
            warmup_cmd: Some(args.cmd_vec.clone()),
            warmup_timeout_secs: Some(WARMUP_TIMEOUT_SECS),
        }],
    }
}

fn build_box_options(
    pinned_image: &str,
    vmm: VmmKind,
    kernel: Option<&Path>,
    cpus: u8,
    memory_mib: u32,
) -> BoxOptions {
    let mut options = BoxOptions {
        cpus: Some(f64::from(cpus)),
        memory_mib: Some(memory_mib),
        disk_size_gb: None,
        rootfs: RootfsSpec::Image(pinned_image.to_string()),
        network: NetworkSpec::Enabled {
            allow_net: Vec::new(),
        },
        inbound_network: NetworkSpec::Disabled,
        auto_delete: Some(0),
        detach: false,
        ..Default::default()
    };
    options.advanced.vmm = Some(vmm);
    options.advanced.security = SecurityOptions::default();
    if vmm == VmmKind::Native
        && let Some(kernel_path) = kernel
    {
        custom_kernel::configure(
            &mut options,
            KernelOptions::new(kernel_path).with_format(KernelFormat::Elf),
        );
    }
    options
}

fn make_box_command(cmd_vec: &[String]) -> BoxCommand {
    let mut command = BoxCommand::new(&cmd_vec[0]);
    if cmd_vec.len() > 1 {
        command = command.args(&cmd_vec[1..]);
    }
    command
}

async fn drain_stdout(stdout: Option<boxlite::ExecStdout>) -> String {
    let mut out = String::new();
    if let Some(mut stream) = stdout {
        while let Some(chunk) = stream.next().await {
            out.push_str(&chunk);
        }
    }
    out
}

async fn drain_stderr(stderr: Option<boxlite::ExecStderr>) -> String {
    let mut out = String::new();
    if let Some(mut stream) = stderr {
        while let Some(chunk) = stream.next().await {
            out.push_str(&chunk);
        }
    }
    out
}

struct BoxRunOutcome {
    result: Result<Sample, String>,
    bx: Option<LiteBox>,
}

async fn sample_box_smaps(bx: &LiteBox) -> Option<SmapsRollup> {
    let pid = bx.info().await.ok()?.pid?;
    tokio::task::spawn_blocking(move || read_smaps_rollup(pid))
        .await
        .ok()
        .flatten()
}

async fn run_single_box(
    runtime: Arc<BoxliteRuntime>,
    options: BoxOptions,
    cmd_vec: Vec<String>,
    name: String,
    start_barrier: Option<Arc<Barrier>>,
) -> BoxRunOutcome {
    if let Some(barrier) = start_barrier {
        barrier.wait().await;
    }

    let t0 = Instant::now();
    let bx = match runtime.create(options, Some(name.clone())).await {
        Ok(bx) => bx,
        Err(err) => {
            return BoxRunOutcome {
                result: Err(format!("{name}: create failed: {err}")),
                bx: None,
            };
        }
    };
    let create_ms = t0.elapsed().as_secs_f64() * 1000.0;

    let t_start = Instant::now();
    if let Err(err) = bx.start().await {
        return BoxRunOutcome {
            result: Err(format!("{name} ({}): start failed: {err}", bx.id())),
            bx: Some(bx),
        };
    }
    let start_ms = t_start.elapsed().as_secs_f64() * 1000.0;

    let t_exec = Instant::now();
    let mut execution = match bx.exec(make_box_command(&cmd_vec)).await {
        Ok(execution) => execution,
        Err(err) => {
            return BoxRunOutcome {
                result: Err(format!("{name} ({}): exec failed: {err}", bx.id())),
                bx: Some(bx),
            };
        }
    };
    let stdout_stream = execution.stdout();
    let stderr_stream = execution.stderr();
    let (stdout, stderr, wait_res) = tokio::join!(
        drain_stdout(stdout_stream),
        drain_stderr(stderr_stream),
        execution.wait()
    );
    let exec_res = match wait_res {
        Ok(res) => res,
        Err(err) => {
            return BoxRunOutcome {
                result: Err(format!("{name} ({}): wait failed: {err}", bx.id())),
                bx: Some(bx),
            };
        }
    };
    let exec_ms = t_exec.elapsed().as_secs_f64() * 1000.0;
    let tti_ms = t0.elapsed().as_secs_f64() * 1000.0;

    if exec_res.exit_code != 0 {
        let _ = stdout;
        let err_snippet = stderr.trim();
        let err_display = if err_snippet.is_empty() {
            "(empty stderr)".to_string()
        } else {
            err_snippet.chars().take(200).collect()
        };
        return BoxRunOutcome {
            result: Err(format!(
                "{name} ({}): exit_code={} stderr={err_display}",
                bx.id(),
                exec_res.exit_code
            )),
            bx: Some(bx),
        };
    }

    // Metrics are sampled strictly after tti_ms is recorded; smaps_rollup is
    // sampled after the burst wall timer stops so /proc reads never perturb timing.
    let metrics = bx
        .metrics()
        .await
        .map(BoxMetricsSnapshot::from)
        .unwrap_or_default();

    BoxRunOutcome {
        result: Ok(Sample {
            create_ms,
            start_ms,
            exec_ms,
            tti_ms,
            metrics,
            smaps: None,
        }),
        bx: Some(bx),
    }
}

async fn cleanup_boxes(runtime: &BoxliteRuntime, boxes: Vec<LiteBox>) {
    let mut tasks = JoinSet::new();
    for bx in boxes {
        let rt = runtime.clone();
        tasks.spawn(async move {
            let id = bx.id().as_str().to_string();
            if let Err(err) = bx.stop().await
                && !matches!(err, BoxliteError::NotFound(_) | BoxliteError::Stopped(_))
            {
                eprintln!("[cleanup] stop {id} failed: {err}");
            }
            if let Err(err) = rt.remove(&id, true).await
                && !matches!(err, BoxliteError::NotFound(_))
            {
                eprintln!("[cleanup] remove {id} failed: {err}");
            }
        });
    }
    while tasks.join_next().await.is_some() {}
}

fn print_smaps_line(prefix: &str, s: &SmapsRollup) {
    println!(
        "  {prefix} Rss={} kB Pss={} kB Private_Clean={} kB Private_Dirty={} kB AnonHugePages={} kB",
        s.rss_kb, s.pss_kb, s.private_clean_kb, s.private_dirty_kb, s.anon_huge_pages_kb
    );
}

fn format_stats_row(label: &str, stats: Option<&Stats>) -> String {
    match stats {
        Some(s) => format!(
            "  {label:<10} n={:<3} p50={:>8.1} p95={:>8.1} p99={:>8.1} min={:>8.1} max={:>8.1} mean={:>8.1} ms",
            s.count, s.p50, s.p95, s.p99, s.min, s.max, s.mean
        ),
        None => format!("  {label:<10} n=0   (no samples)"),
    }
}

fn print_metric_stats(label: &str, values: &[Option<f64>]) {
    let present: Vec<f64> = values.iter().copied().flatten().collect();
    match compute_stats(&present) {
        Some(s) => println!(
            "  {label:<20} {}/{:<3} p50={:>7.1} p95={:>7.1} max={:>7.1} ms",
            present.len(),
            values.len(),
            s.p50,
            s.p95,
            s.max
        ),
        None => println!("  {label:<20} 0/{:<3} (none)", values.len()),
    }
}

fn warm_smaps_check_label(thp_nonzero: usize, use_thp: bool) -> &'static str {
    if use_thp {
        if thp_nonzero > 0 {
            "OK (AnonHugePages > 0 expected with BOXLITE_VMM_USE_THP=1)"
        } else {
            "INFO (AnonHugePages == 0; host THP may be [never] or pages uncollapsed)"
        }
    } else if thp_nonzero == 0 {
        "OK (AnonHugePages == 0 on all samples)"
    } else {
        "WARNING (AnonHugePages > 0 detected!)"
    }
}

fn print_smaps_summary(group: Group, samples: &[Sample]) {
    let rollups: Vec<&SmapsRollup> = samples.iter().filter_map(|s| s.smaps.as_ref()).collect();
    if rollups.is_empty() {
        #[cfg(target_os = "linux")]
        println!("  smaps_rollup: (no samples collected)");
        #[cfg(not(target_os = "linux"))]
        println!("  smaps_rollup: skipped (non-Linux host)");
        return;
    }

    let avg = |f: fn(&SmapsRollup) -> u64| -> f64 {
        rollups.iter().map(|r| f(r) as f64).sum::<f64>() / rollups.len() as f64
    };
    let thp_nonzero = rollups.iter().filter(|r| r.anon_huge_pages_kb > 0).count();
    let thp_max = rollups
        .iter()
        .map(|r| r.anon_huge_pages_kb)
        .max()
        .unwrap_or(0);
    let use_thp =
        std::env::var_os("BOXLITE_VMM_USE_THP").as_deref() == Some(std::ffi::OsStr::new("1"));
    let check = match group {
        Group::Cold => {
            if thp_nonzero > 0 {
                "AnonHugePages > 0 observed"
            } else {
                "AnonHugePages == 0"
            }
        }
        Group::Warm => warm_smaps_check_label(thp_nonzero, use_thp),
    };
    println!(
        "  smaps_rollup (n={}): avg Rss={:.0} kB Pss={:.0} kB Private_Clean={:.0} kB Private_Dirty={:.0} kB AnonHugePages={:.0} kB (max={} kB, >0: {}/{}) [{}]",
        rollups.len(),
        avg(|r| r.rss_kb),
        avg(|r| r.pss_kb),
        avg(|r| r.private_clean_kb),
        avg(|r| r.private_dirty_kb),
        avg(|r| r.anon_huge_pages_kb),
        thp_max,
        thp_nonzero,
        rollups.len(),
        check
    );
}

fn print_phase_report(summary: &PhaseSummary) {
    let success_rate = summary.success_rate();
    println!(
        "\n--- {} [{} / {}] ---",
        summary.label,
        summary.group.label(),
        summary.vmm.as_str()
    );
    println!(
        "  ok={}/{} ({:.1}%)  wall={:.1} ms",
        summary.ok_count,
        summary.total_attempts,
        success_rate * 100.0,
        summary.wall_ms
    );

    if !summary.samples.is_empty() {
        let create_raw: Vec<f64> = summary.samples.iter().map(|s| s.create_ms).collect();
        let start_raw: Vec<f64> = summary.samples.iter().map(|s| s.start_ms).collect();
        let exec_raw: Vec<f64> = summary.samples.iter().map(|s| s.exec_ms).collect();
        let tti_raw: Vec<f64> = summary.samples.iter().map(|s| s.tti_ms).collect();

        let create_s = compute_stats(&create_raw);
        let start_s = compute_stats(&start_raw);
        let exec_s = compute_stats(&exec_raw);
        let tti_s = compute_stats(&tti_raw);

        println!("  [Raw]");
        println!("{}", format_stats_row("Create", create_s.as_ref()));
        println!("{}", format_stats_row("Start", start_s.as_ref()));
        println!("{}", format_stats_row("Exec", exec_s.as_ref()));
        println!("{}", format_stats_row("TTI", tti_s.as_ref()));
        if let Some(s) = &tti_s {
            println!(
                "  SCORE (Raw):     {:.2}",
                compute_score(s.p50, s.p95, s.p99, success_rate)
            );
        }

        let trimmed = trim5_by_tti(&summary.samples);
        let create_t: Vec<f64> = trimmed.iter().map(|s| s.create_ms).collect();
        let start_t: Vec<f64> = trimmed.iter().map(|s| s.start_ms).collect();
        let exec_t: Vec<f64> = trimmed.iter().map(|s| s.exec_ms).collect();
        let tti_t: Vec<f64> = trimmed.iter().map(|s| s.tti_ms).collect();

        let create_ts = compute_stats(&create_t);
        let start_ts = compute_stats(&start_t);
        let exec_ts = compute_stats(&exec_t);
        let tti_ts = compute_stats(&tti_t);

        println!(
            "  [Trim 5% by TTI: kept {}/{}]",
            trimmed.len(),
            summary.samples.len()
        );
        println!("{}", format_stats_row("Create", create_ts.as_ref()));
        println!("{}", format_stats_row("Start", start_ts.as_ref()));
        println!("{}", format_stats_row("Exec", exec_ts.as_ref()));
        println!("{}", format_stats_row("TTI", tti_ts.as_ref()));
        if let Some(s) = &tti_ts {
            println!(
                "  SCORE (Trim 5%): {:.2}",
                compute_score(s.p50, s.p95, s.p99, success_rate)
            );
        }

        println!("  [BoxMetrics stages]");
        let ms = &summary.samples;
        print_metric_stats(
            "image_prepare_ms",
            &ms.iter()
                .map(|s| s.metrics.image_prepare_ms)
                .collect::<Vec<_>>(),
        );
        print_metric_stats(
            "filesystem_setup_ms",
            &ms.iter()
                .map(|s| s.metrics.filesystem_setup_ms)
                .collect::<Vec<_>>(),
        );
        print_metric_stats(
            "box_spawn_ms",
            &ms.iter()
                .map(|s| s.metrics.box_spawn_ms)
                .collect::<Vec<_>>(),
        );
        print_metric_stats(
            "guest_boot_ms",
            &ms.iter()
                .map(|s| s.metrics.guest_boot_ms)
                .collect::<Vec<_>>(),
        );
        print_metric_stats(
            "container_init_ms",
            &ms.iter()
                .map(|s| s.metrics.container_init_ms)
                .collect::<Vec<_>>(),
        );
        print_metric_stats(
            "total_create_ms",
            &ms.iter()
                .map(|s| s.metrics.total_create_ms)
                .collect::<Vec<_>>(),
        );

        print_smaps_summary(summary.group, &summary.samples);
    } else {
        println!("  SCORE (Raw):     0.00");
        println!("  SCORE (Trim 5%): 0.00");
    }

    if !summary.failures.is_empty() {
        println!(
            "  [Failures (showing up to 5 of {})]",
            summary.failures.len()
        );
        for err in summary.failures.iter().take(5) {
            println!("    - {err}");
        }
    }
}

fn pool_summaries(
    label: &str,
    group: Group,
    vmm: VmmKind,
    phases: &[PhaseSummary],
) -> PhaseSummary {
    let mut pooled = PhaseSummary {
        label: label.to_string(),
        group,
        vmm,
        wall_ms: 0.0,
        total_attempts: 0,
        ok_count: 0,
        failures: Vec::new(),
        samples: Vec::new(),
    };
    for p in phases {
        pooled.wall_ms += p.wall_ms;
        pooled.total_attempts += p.total_attempts;
        pooled.ok_count += p.ok_count;
        pooled.failures.extend(p.failures.iter().cloned());
        pooled.samples.extend(p.samples.iter().cloned());
    }
    pooled
}

fn print_comparison(cold: &PhaseSummary, warm: &PhaseSummary) {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "\n=== COLD ({}) vs WARM ({}) COMPARISON ===",
        cold.vmm.as_str(),
        warm.vmm.as_str()
    );
    let _ = writeln!(
        out,
        "  {:<18} {:>10} {:>10} {:>10} {:>9}",
        "Metric", "Cold", "Warm", "Delta", "Speedup"
    );

    let cold_sr = cold.success_rate();
    let warm_sr = warm.success_rate();
    let compare_ms = |buf: &mut String, name: &str, c: f64, w: f64| {
        let speedup = if w > 0.0 {
            format!("{:.2}x", c / w)
        } else {
            "n/a".into()
        };
        let _ = writeln!(
            buf,
            "  {name:<18} {:>10.1} {:>10.1} {:>+10.1} {:>9}",
            c,
            w,
            w - c,
            speedup
        );
    };

    let cold_tti_raw: Vec<f64> = cold.samples.iter().map(|s| s.tti_ms).collect();
    let warm_tti_raw: Vec<f64> = warm.samples.iter().map(|s| s.tti_ms).collect();
    if let (Some(cs), Some(ws)) = (compute_stats(&cold_tti_raw), compute_stats(&warm_tti_raw)) {
        compare_ms(&mut out, "TTI Raw p50", cs.p50, ws.p50);
        compare_ms(&mut out, "TTI Raw p95", cs.p95, ws.p95);
        compare_ms(&mut out, "TTI Raw p99", cs.p99, ws.p99);
        compare_ms(&mut out, "TTI Raw mean", cs.mean, ws.mean);
        let c_score = compute_score(cs.p50, cs.p95, cs.p99, cold_sr);
        let w_score = compute_score(ws.p50, ws.p95, ws.p99, warm_sr);
        let _ = writeln!(
            out,
            "  {:<18} {:>10.2} {:>10.2} {:>+10.2} {:>9}",
            "SCORE Raw",
            c_score,
            w_score,
            w_score - c_score,
            "-"
        );
    }

    let cold_trim: Vec<f64> = trim5_by_tti(&cold.samples)
        .into_iter()
        .map(|s| s.tti_ms)
        .collect();
    let warm_trim: Vec<f64> = trim5_by_tti(&warm.samples)
        .into_iter()
        .map(|s| s.tti_ms)
        .collect();
    if let (Some(cs), Some(ws)) = (compute_stats(&cold_trim), compute_stats(&warm_trim)) {
        compare_ms(&mut out, "TTI Trim5 p50", cs.p50, ws.p50);
        compare_ms(&mut out, "TTI Trim5 p95", cs.p95, ws.p95);
        compare_ms(&mut out, "TTI Trim5 p99", cs.p99, ws.p99);
        compare_ms(&mut out, "TTI Trim5 mean", cs.mean, ws.mean);
        let c_score = compute_score(cs.p50, cs.p95, cs.p99, cold_sr);
        let w_score = compute_score(ws.p50, ws.p95, ws.p99, warm_sr);
        let _ = writeln!(
            out,
            "  {:<18} {:>10.2} {:>10.2} {:>+10.2} {:>9}",
            "SCORE Trim5",
            c_score,
            w_score,
            w_score - c_score,
            "-"
        );
    }
    print!("{out}");
}

fn print_prepared_snapshots(elapsed_ms: f64, prepared: &[PreparedAppSnapshot]) {
    println!(
        "[prepare_app_snapshots] elapsed={:.1} ms count={}",
        elapsed_ms,
        prepared.len()
    );
    for item in prepared {
        println!(
            "  image={} key={} reused={} template_dir={}",
            item.image,
            item.key,
            item.reused,
            item.template_dir.display()
        );
    }
}

async fn run_phase(
    runtime: Arc<BoxliteRuntime>,
    args: &CliArgs,
    pinned_image: &str,
    group: Group,
    vmm: VmmKind,
    round: usize,
) -> PhaseSummary {
    let label = format!("{group_lbl} R{round}", group_lbl = group.label());
    let kernel = if vmm == VmmKind::Native {
        args.kernel.as_deref()
    } else {
        None
    };
    let box_opts = build_box_options(pinned_image, vmm, kernel, args.cpus, args.memory_mib);

    if args.serial_baseline {
        let name = format!("tti-{}-r{round}-1c", group.label().to_ascii_lowercase());
        let outcome = run_single_box(
            Arc::clone(&runtime),
            box_opts.clone(),
            args.cmd_vec.clone(),
            name,
            None,
        )
        .await;
        match outcome.result {
            Ok(mut sample) => {
                if args.sample_smaps
                    && let Some(bx) = outcome.bx.as_ref()
                {
                    sample.smaps = sample_box_smaps(bx).await;
                }
                println!(
                    "[{label} 1c serial] create={:.1} start={:.1} exec={:.1} tti={:.1} ms (img_prep={:?} fs={:?} spawn={:?} guest_boot={:?} ctr_init={:?} total_create={:?})",
                    sample.create_ms,
                    sample.start_ms,
                    sample.exec_ms,
                    sample.tti_ms,
                    sample.metrics.image_prepare_ms,
                    sample.metrics.filesystem_setup_ms,
                    sample.metrics.box_spawn_ms,
                    sample.metrics.guest_boot_ms,
                    sample.metrics.container_init_ms,
                    sample.metrics.total_create_ms
                );
                if let Some(smaps) = &sample.smaps {
                    print_smaps_line(&format!("[{label} 1c]"), smaps);
                }
            }
            Err(err) => {
                eprintln!("[{label} 1c serial] FAILED: {err}");
            }
        }
        if let Some(bx) = outcome.bx {
            cleanup_boxes(&runtime, vec![bx]).await;
        }
    }

    let barrier = Arc::new(Barrier::new(args.concurrency));
    let mut set = JoinSet::new();
    let wall_begin = Instant::now();
    for idx in 0..args.concurrency {
        let rt = Arc::clone(&runtime);
        let opts = box_opts.clone();
        let cmd_vec = args.cmd_vec.clone();
        let name = format!(
            "tti-{}-r{round}-{idx:02}",
            group.label().to_ascii_lowercase()
        );
        let b = Arc::clone(&barrier);
        set.spawn(async move { run_single_box(rt, opts, cmd_vec, name, Some(b)).await });
    }

    let mut samples = Vec::with_capacity(args.concurrency);
    let mut failures = Vec::new();
    let mut box_entries: Vec<(Option<usize>, LiteBox)> = Vec::with_capacity(args.concurrency);
    while let Some(joined) = set.join_next().await {
        match joined {
            Ok(outcome) => {
                let sample_idx = match outcome.result {
                    Ok(sample) => {
                        let idx = samples.len();
                        samples.push(sample);
                        Some(idx)
                    }
                    Err(err) => {
                        failures.push(err);
                        None
                    }
                };
                if let Some(bx) = outcome.bx {
                    box_entries.push((sample_idx, bx));
                }
            }
            Err(join_err) => {
                failures.push(format!("burst task join error: {join_err}"));
            }
        }
    }
    let wall_ms = wall_begin.elapsed().as_secs_f64() * 1000.0;

    if args.sample_smaps {
        for (sample_idx, bx) in &box_entries {
            if let Some(idx) = sample_idx {
                samples[*idx].smaps = sample_box_smaps(bx).await;
            }
        }
    }

    let boxes_to_cleanup: Vec<LiteBox> = box_entries.into_iter().map(|(_, bx)| bx).collect();
    // Cleanup happens strictly after all burst tasks and smaps sampling finish (excluded from TTI and wall time).
    cleanup_boxes(&runtime, boxes_to_cleanup).await;

    let ok_count = samples.len();
    PhaseSummary {
        label,
        group,
        vmm,
        wall_ms,
        total_attempts: args.concurrency,
        ok_count,
        failures,
        samples,
    }
}

async fn prepare_warm_templates(
    runtime: &BoxliteRuntime,
    args: &CliArgs,
) -> BoxliteResult<Vec<PreparedAppSnapshot>> {
    let mut prep_opts =
        PrepareAppSnapshotsOptions::default().with_security(SecurityOptions::default());
    if let Some(kernel) = args.kernel.as_deref() {
        prep_opts = prep_opts.with_kernel(kernel);
    }
    let t0 = Instant::now();
    let prepared = runtime
        .prepare_app_snapshots_with_options(prep_opts)
        .await?;
    print_prepared_snapshots(t0.elapsed().as_secs_f64() * 1000.0, &prepared);
    Ok(prepared)
}

async fn pre_pull_and_pin(
    runtime: &BoxliteRuntime,
    image_ref: &str,
    pin_digest: bool,
) -> BoxliteResult<String> {
    if !pin_digest {
        return Ok(image_ref.to_string());
    }
    let t0 = Instant::now();
    let pulled = runtime.images()?.pull(image_ref).await?;
    let digest = pulled.manifest_digest();
    let pinned = pin_image_ref(image_ref, digest).map_err(BoxliteError::InvalidArgument)?;
    println!(
        "[pre-pull] elapsed={:.1} ms requested={} manifest_digest={} pinned={}",
        t0.elapsed().as_secs_f64() * 1000.0,
        image_ref,
        digest,
        pinned
    );
    Ok(pinned)
}

async fn run(args: CliArgs) -> BoxliteResult<()> {
    if let Some(kernel) = args.kernel.as_deref()
        && !kernel.is_file()
    {
        return Err(BoxliteError::Config(format!(
            "--kernel path does not exist or is not a regular file: {}",
            kernel.display()
        )));
    }

    let home_dir = match &args.home {
        Some(path) => {
            std::fs::create_dir_all(path)?;
            path.clone()
        }
        None => BoxliteOptions::default().home_dir,
    };
    let security = SecurityOptions::default();
    let enable_custom_kernel = args.kernel.is_some();

    println!("=== app_snapshot_burst_tti ===");
    println!("  home_dir:         {}", home_dir.display());
    println!("  mode:             {}", args.mode.as_str());
    println!("  warm_vmm:         {}", args.vmm.as_str());
    println!("  cold_vmm:         {}", args.cold_vmm.as_str());
    println!(
        "  kernel:           {}",
        args.kernel.as_ref().map_or_else(
            || "builtin (embedded in boxlite-shim)".into(),
            |p| p.display().to_string()
        )
    );
    println!("  image_requested:  {}", args.image);
    println!("  pin_digest:       {}", args.pin_digest);
    println!("  cpus:             {}", args.cpus);
    println!("  memory_mib:       {}", args.memory_mib);
    println!("  disk_size_gb:     None");
    println!("  network:          Enabled {{ allow_net: [] }}");
    println!(
        "  security:         SecurityOptions::default() (jailer_enabled={}, seccomp_enabled={}, chroot_enabled={}, network_enabled={})",
        security.jailer_enabled,
        security.seccomp_enabled,
        security.chroot_enabled,
        security.network_enabled
    );
    println!("  concurrency:      {}", args.concurrency);
    println!("  rounds:           {}", args.rounds);
    println!("  cmd:              {:?} ({:?})", args.cmd, args.cmd_vec);
    println!("  serial_baseline:  {}", args.serial_baseline);
    println!("  sample_smaps:     {}", args.sample_smaps);

    // Pre-pull once on the shared home_dir so Cold and Warm both use the exact same hot image.
    let pinned_image = if args.pin_digest {
        let bootstrap_rt = build_runtime(&home_dir, cold_snapshot_config(), enable_custom_kernel)?;
        let pinned = pre_pull_and_pin(&bootstrap_rt, &args.image, true).await;
        let _ = bootstrap_rt.shutdown(None).await;
        drop(bootstrap_rt);
        pinned?
    } else {
        args.image.clone()
    };
    println!("  image_pinned:     {pinned_image}");

    let mut cold_phases = Vec::new();
    let mut warm_phases = Vec::new();

    match args.mode {
        Mode::Cold => {
            let rt = Arc::new(build_runtime(
                &home_dir,
                cold_snapshot_config(),
                enable_custom_kernel,
            )?);
            for round in 1..=args.rounds {
                let summary = run_phase(
                    Arc::clone(&rt),
                    &args,
                    &pinned_image,
                    Group::Cold,
                    args.cold_vmm,
                    round,
                )
                .await;
                print_phase_report(&summary);
                cold_phases.push(summary);
            }
            let _ = rt.shutdown(None).await;
        }
        Mode::Warm => {
            let rt = Arc::new(build_runtime(
                &home_dir,
                warm_snapshot_config(&pinned_image, &args),
                enable_custom_kernel,
            )?);
            prepare_warm_templates(&rt, &args).await?;
            for round in 1..=args.rounds {
                let summary = run_phase(
                    Arc::clone(&rt),
                    &args,
                    &pinned_image,
                    Group::Warm,
                    args.vmm,
                    round,
                )
                .await;
                print_phase_report(&summary);
                warm_phases.push(summary);
            }
            let _ = rt.shutdown(None).await;
        }
        Mode::Ab => {
            // Interleave A1/B1/A2/B2 while honoring Boxlite's exclusive RuntimeLock on home_dir.
            for round in 1..=args.rounds {
                let cold_rt = Arc::new(build_runtime(
                    &home_dir,
                    cold_snapshot_config(),
                    enable_custom_kernel,
                )?);
                let cold_summary = run_phase(
                    Arc::clone(&cold_rt),
                    &args,
                    &pinned_image,
                    Group::Cold,
                    args.cold_vmm,
                    round,
                )
                .await;
                print_phase_report(&cold_summary);
                cold_phases.push(cold_summary);
                let _ = cold_rt.shutdown(None).await;
                drop(cold_rt);

                let warm_rt = Arc::new(build_runtime(
                    &home_dir,
                    warm_snapshot_config(&pinned_image, &args),
                    enable_custom_kernel,
                )?);
                prepare_warm_templates(&warm_rt, &args).await?;
                let warm_summary = run_phase(
                    Arc::clone(&warm_rt),
                    &args,
                    &pinned_image,
                    Group::Warm,
                    args.vmm,
                    round,
                )
                .await;
                print_phase_report(&warm_summary);
                warm_phases.push(warm_summary);
                let _ = warm_rt.shutdown(None).await;
                drop(warm_rt);
            }
        }
    }

    if args.rounds > 1 {
        if !cold_phases.is_empty() {
            let pooled = pool_summaries("COLD POOLED", Group::Cold, args.cold_vmm, &cold_phases);
            print_phase_report(&pooled);
        }
        if !warm_phases.is_empty() {
            let pooled = pool_summaries("WARM POOLED", Group::Warm, args.vmm, &warm_phases);
            print_phase_report(&pooled);
        }
    }

    if !cold_phases.is_empty() && !warm_phases.is_empty() {
        let cold_all = pool_summaries("COLD", Group::Cold, args.cold_vmm, &cold_phases);
        let warm_all = pool_summaries("WARM", Group::Warm, args.vmm, &warm_phases);
        print_comparison(&cold_all, &warm_all);
    }

    Ok(())
}

#[tokio::main(flavor = "multi_thread")]
async fn main() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn")),
        )
        .with_ansi(false)
        .try_init();

    let args = match parse_args_from(std::env::args().skip(1)) {
        Ok(args) => args,
        Err(msg) => {
            if msg.starts_with("Usage:") {
                println!("{msg}");
                std::process::exit(0);
            }
            eprintln!("error: {msg}");
            std::process::exit(2);
        }
    };

    if let Err(err) = run(args).await {
        eprintln!("fatal: {err}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_with_tti(tti_ms: f64) -> Sample {
        Sample {
            create_ms: tti_ms * 0.2,
            start_ms: tti_ms * 0.6,
            exec_ms: tti_ms * 0.2,
            tti_ms,
            metrics: BoxMetricsSnapshot::default(),
            smaps: None,
        }
    }

    #[test]
    fn percentile_linear_interpolation() {
        assert_eq!(percentile_sorted(&[42.0], 50.0), 42.0);
        assert_eq!(percentile_sorted(&[42.0], 99.0), 42.0);

        let vals = [10.0, 20.0, 30.0, 40.0];
        assert!((percentile_sorted(&vals, 0.0) - 10.0).abs() < 1e-9);
        assert!((percentile_sorted(&vals, 50.0) - 25.0).abs() < 1e-9);
        assert!((percentile_sorted(&vals, 95.0) - 38.5).abs() < 1e-9);
        assert!((percentile_sorted(&vals, 100.0) - 40.0).abs() < 1e-9);
    }

    #[test]
    fn trim5_sorts_by_tti_and_trims_both_sides() {
        // 32 samples -> round(0.9 * 32) = 29 -> drop = (32 - 29) / 2 = 1 -> keep 30
        let mut samples: Vec<Sample> = (1..=32).rev().map(|i| sample_with_tti(i as f64)).collect();
        let trimmed = trim5_by_tti(&samples);
        assert_eq!(trimmed.len(), 30);
        assert_eq!(trimmed.first().unwrap().tti_ms, 2.0);
        assert_eq!(trimmed.last().unwrap().tti_ms, 31.0);

        // 20 samples -> round(0.9 * 20) = 18 -> drop = 1 -> keep 18
        samples.truncate(20);
        let trimmed_20 = trim5_by_tti(&samples);
        assert_eq!(trimmed_20.len(), 18);

        // Edge cases
        assert!(trim5_by_tti(&[]).is_empty());
        assert_eq!(trim5_by_tti(&[sample_with_tti(5.0)]).len(), 1);
        assert_eq!(
            trim5_by_tti(&[sample_with_tti(1.0), sample_with_tti(2.0)]).len(),
            2
        );
    }

    #[test]
    fn compute_score_matches_computesdk_formula() {
        let s = compute_score(1000.0, 2000.0, 3000.0, 1.0);
        // weighted = 600 + 500 + 450 = 1550 -> 100 * (1 - 0.155) = 84.5
        assert!((s - 84.5).abs() < 1e-9);

        let partial = compute_score(1000.0, 2000.0, 3000.0, 0.5);
        assert!((partial - 42.25).abs() < 1e-9);
    }

    #[test]
    fn pin_image_ref_handles_tags_ports_and_digests() {
        let digest = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let other_digest =
            "sha256:fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";

        assert_eq!(
            pin_image_ref("ghcr.io/boxlite-ai/boxlite-agent-node:v0.1.0", digest).unwrap(),
            format!("ghcr.io/boxlite-ai/boxlite-agent-node@{digest}")
        );
        assert_eq!(
            pin_image_ref("alpine", digest).unwrap(),
            format!("alpine@{digest}")
        );
        assert_eq!(
            pin_image_ref("localhost:5000/org/app:v1.2", digest).unwrap(),
            format!("localhost:5000/org/app@{digest}")
        );
        assert_eq!(
            pin_image_ref("localhost:5000/org/app", digest).unwrap(),
            format!("localhost:5000/org/app@{digest}")
        );
        assert_eq!(
            pin_image_ref(
                &format!("ghcr.io/boxlite-ai/boxlite-agent-node@{digest}"),
                digest
            )
            .unwrap(),
            format!("ghcr.io/boxlite-ai/boxlite-agent-node@{digest}")
        );
        assert_eq!(
            pin_image_ref(
                &format!("ghcr.io/boxlite-ai/boxlite-agent-node@{other_digest}"),
                digest
            )
            .unwrap(),
            format!("ghcr.io/boxlite-ai/boxlite-agent-node@{digest}")
        );
        assert!(
            pin_image_ref(
                "ghcr.io/boxlite-ai/boxlite-agent-node@sha256:nothex",
                digest
            )
            .is_err()
        );
        assert!(pin_image_ref("alpine:latest", "not-a-digest").is_err());
    }

    #[test]
    fn parse_args_validates_defaults_and_overrides() {
        let defaults = parse_args_from(["--kernel", "/tmp/vmlinux"].into_iter().map(String::from))
            .expect("defaults with kernel");
        assert_eq!(defaults.mode, Mode::Ab);
        assert_eq!(defaults.vmm, VmmKind::Native);
        assert_eq!(defaults.cold_vmm, VmmKind::Native);
        assert_eq!(defaults.kernel, Some(PathBuf::from("/tmp/vmlinux")));
        assert_eq!(defaults.image, DEFAULT_IMAGE);
        assert!(defaults.pin_digest);
        assert_eq!(defaults.cpus, 1);
        assert_eq!(defaults.memory_mib, 256);
        assert_eq!(defaults.concurrency, 32);
        assert_eq!(defaults.rounds, 2);
        assert_eq!(defaults.cmd_vec, vec!["node", "-v"]);
        assert!(defaults.serial_baseline);
        assert!(defaults.sample_smaps);

        let mixed = parse_args_from(
            [
                "--mode=ab",
                "--vmm",
                "native",
                "--cold-vmm",
                "libkrun",
                "--kernel",
                "/boot/vmlinux",
                "--home",
                "/tmp/home",
                "--pin-digest",
                "false",
                "--cpus",
                "2",
                "--memory",
                "512",
                "--concurrency",
                "16",
                "--rounds",
                "3",
                "--cmd",
                "node -e 'console.log(1)'",
                "--serial-baseline",
                "false",
                "--sample-smaps",
                "false",
            ]
            .into_iter()
            .map(String::from),
        )
        .expect("mixed ab args");
        assert_eq!(mixed.cold_vmm, VmmKind::Libkrun);
        assert_eq!(mixed.vmm, VmmKind::Native);
        assert!(!mixed.pin_digest);
        assert_eq!(mixed.cpus, 2);
        assert_eq!(mixed.memory_mib, 512);
        assert_eq!(mixed.concurrency, 16);
        assert_eq!(mixed.rounds, 3);
        assert_eq!(mixed.cmd_vec, vec!["node", "-e", "console.log(1)"]);
        assert!(!mixed.serial_baseline);
        assert!(!mixed.sample_smaps);

        // Cold libkrun does not require --kernel
        let libkrun_cold = parse_args_from(
            ["--mode", "cold", "--vmm", "libkrun"]
                .into_iter()
                .map(String::from),
        )
        .expect("cold libkrun without kernel");
        assert_eq!(libkrun_cold.cold_vmm, VmmKind::Libkrun);
        assert!(libkrun_cold.kernel.is_none());

        // Native defaults to built-in kernel + initramfs when --kernel is omitted
        let native_default =
            parse_args_from(std::iter::empty::<String>()).expect("native defaults without kernel");
        assert_eq!(native_default.vmm, VmmKind::Native);
        assert!(native_default.kernel.is_none());
        // Warm requires native
        assert!(
            parse_args_from(
                ["--mode", "warm", "--vmm", "libkrun"]
                    .into_iter()
                    .map(String::from)
            )
            .is_err()
        );
        // Invalid values
        assert!(
            parse_args_from(
                ["--mode", "bogus", "--kernel", "/tmp/k"]
                    .into_iter()
                    .map(String::from)
            )
            .is_err()
        );
        assert!(
            parse_args_from(
                ["--concurrency", "0", "--kernel", "/tmp/k"]
                    .into_iter()
                    .map(String::from)
            )
            .is_err()
        );
    }

    #[test]
    fn parse_smaps_rollup_extracts_target_fields() {
        let content = "\
55f00000-55f10000 ---p 00000000 00:00 0 [rollup]
Rss:              131072 kB
Pss:               24576 kB
Private_Clean:      4096 kB
Private_Dirty:      8192 kB
AnonHugePages:      2048 kB
";
        let parsed = parse_smaps_rollup(content).expect("parsed smaps_rollup");
        assert_eq!(
            parsed,
            SmapsRollup {
                rss_kb: 131072,
                pss_kb: 24576,
                private_clean_kb: 4096,
                private_dirty_kb: 8192,
                anon_huge_pages_kb: 2048,
            }
        );
        assert!(parse_smaps_rollup("").is_none());
    }

    #[test]
    fn parse_proc_children_and_stat_ppid_extract_descendant_metadata() {
        assert_eq!(parse_proc_children("123 456\n789 "), vec![123, 456, 789]);
        assert!(parse_proc_children("").is_empty());

        let normal = "4242 (boxlite-shim) S 1000 1000 1000 0 -1 4194560 123 0";
        assert_eq!(
            parse_proc_stat_ppid(normal),
            Some((4242, "boxlite-shim", 1000))
        );

        let tricky = "55 (weird (name)) R 4242 4242 1 0 -1 0";
        assert_eq!(
            parse_proc_stat_ppid(tricky),
            Some((55, "weird (name)", 4242))
        );
        assert_eq!(parse_proc_stat_ppid("invalid"), None);
    }

    #[test]
    fn resolve_smaps_pid_skips_bwrap_without_shim() {
        assert_eq!(
            resolve_smaps_pid_with(
                100,
                |_| Some("boxlite-shim".into()),
                |_| { panic!("non-bwrap root must not search for shim descendant") }
            ),
            Some(100)
        );
        assert_eq!(
            resolve_smaps_pid_with(200, |_| Some("bwrap".into()), |_| Some(201)),
            Some(201)
        );
        assert_eq!(
            resolve_smaps_pid_with(300, |_| Some("bwrap".into()), |_| None),
            None
        );
    }

    #[test]
    fn warm_smaps_check_label_respects_vmm_use_thp() {
        assert!(warm_smaps_check_label(0, false).starts_with("OK"));
        assert!(warm_smaps_check_label(2, false).starts_with("WARNING"));
        assert!(warm_smaps_check_label(2, true).starts_with("OK"));
        assert!(warm_smaps_check_label(0, true).starts_with("INFO"));
    }
}
