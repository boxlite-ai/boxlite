//! Pure-Rust resident `BoxliteRuntime` A/B benchmark for Linux bwrap vs native Landlock+seccomp.
//!
//! Calls `BoxliteRuntime` APIs directly (no `boxlite serve` or HTTP layer) with
//! production security settings (`jailer_enabled: true`, `seccomp_enabled: true`,
//! `network_enabled: true` unless `--no-net`).
//!
//! Run examples:
//! ```sh
//! # Single security & THP inspection under native Landlock
//! BOXLITE_LINUX_SANDBOX=native BOXLITE_SHIM_TIMING=1 \
//!   cargo run --release -p boxlite --example bwrap_landlock_bench -- \
//!   --mode single --image alpine:latest --net-check --thp-check --sudo-smaps --json
//!
//! # 32-way burst comparison (pin image digest automatically before timing)
//! BOXLITE_LINUX_SANDBOX=bwrap \
//!   cargo run --release -p boxlite --example bwrap_landlock_bench -- \
//!   --mode burst --concurrency 32 --iterations 2 --home /tmp/bench-bwrap --json
//!
//! # Concurrent churn benchmark
//! BOXLITE_LINUX_SANDBOX=native \
//!   cargo run --release -p boxlite --example bwrap_landlock_bench -- \
//!   --mode churn --concurrency 32 --iterations 4 --home /tmp/bench-native --json
//! ```

use boxlite::runtime::advanced_options::{AdvancedBoxOptions, SecurityOptions};
use boxlite::runtime::options::{BoxOptions, BoxliteOptions, NetworkSpec, RootfsSpec};
use boxlite::{BoxCommand, BoxliteError, BoxliteResult, BoxliteRuntime, LiteBox};
use futures::StreamExt;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Barrier;
use tokio::task::JoinSet;
use tracing_subscriber::EnvFilter;

const DEFAULT_IMAGE: &str = "alpine:latest";
const DEFAULT_CONCURRENCY: usize = 32;
const DEFAULT_ITERATIONS: usize = 1;
const DEFAULT_EXEC_CMD: &str = "true";
const DEFAULT_SANDBOX_LABEL: &str = "unset(default)";

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn is_shim_comm(comm: &str) -> bool {
    comm == "boxlite-shim" || comm == "libkrun VM"
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Single,
    Burst,
    Churn,
}

impl Mode {
    fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "single" => Ok(Self::Single),
            "burst" => Ok(Self::Burst),
            "churn" => Ok(Self::Churn),
            other => Err(format!(
                "invalid --mode {other:?}; expected single, burst, or churn"
            )),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Single => "single",
            Self::Burst => "burst",
            Self::Churn => "churn",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Args {
    mode: Mode,
    concurrency: usize,
    iterations: usize,
    image: String,
    pin_digest: bool,
    home: Option<PathBuf>,
    exec_cmd: String,
    net_check: bool,
    no_net: bool,
    thp_check: bool,
    sudo_smaps: bool,
    hold_ms: u64,
    json: bool,
}

fn usage_text() -> &'static str {
    "Usage: bwrap_landlock_bench [OPTIONS]

Options:
  --mode <single|burst|churn>   Benchmark mode (default: single)
  --concurrency <N>             Concurrent workers / burst width (default: 32)
  --iterations <K>              Burst rounds or per-worker churn iterations (default: 1)
  --image <ref>                 OCI image reference (default: alpine:latest)
  --pin-digest [true|false]     Pre-pull and pin image to @sha256:<digest> (default: true)
  --no-pin-digest               Shorthand for --pin-digest false
  --home <dir>                  Reuse/create explicit BOXLITE_HOME (default: isolated temp dir)
  --exec <cmd>                  Command executed inside each box for T_ready (default: \"true\")
  --net-check                   Run guest network check and fail run if not NET_OK (single mode)
  --no-net                      Disable guest and jailer networking (default: net-on)
  --thp-check                   Check /proc/<shim_pid>/smaps_rollup AnonHugePages > 0 (Linux)
  --sudo-smaps                  Fallback to `sudo -n cat /proc/<shim_pid>/smaps_rollup`
  --hold-ms <ms>                Hold each box alive before destroy (default: 0)
  --json                        Emit a concise JSON summary line to stdout
  -h, --help                    Show this help message"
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

fn next_value<I>(flag: &str, iter: &mut I) -> Result<String, String>
where
    I: Iterator<Item = String>,
{
    iter.next()
        .ok_or_else(|| format!("missing value for {flag}"))
}

fn parse_args_from<I>(raw_args: I) -> Result<Args, String>
where
    I: IntoIterator<Item = String>,
{
    let mut mode = Mode::Single;
    let mut concurrency = DEFAULT_CONCURRENCY;
    let mut iterations = DEFAULT_ITERATIONS;
    let mut image = DEFAULT_IMAGE.to_string();
    let mut pin_digest = true;
    let mut home: Option<PathBuf> = None;
    let mut exec_cmd = DEFAULT_EXEC_CMD.to_string();
    let mut net_check = false;
    let mut no_net = false;
    let mut thp_check = false;
    let mut sudo_smaps = false;
    let mut hold_ms = 0u64;
    let mut json = false;

    let mut iter = raw_args.into_iter().peekable();
    while let Some(arg) = iter.next() {
        let (flag, inline_value) = match arg.split_once('=') {
            Some((k, v)) if k.starts_with("--") => (k, Some(v.to_string())),
            _ => (arg.as_str(), None),
        };
        let take_value = |it: &mut _| -> Result<String, String> {
            match inline_value.clone() {
                Some(v) => Ok(v),
                None => next_value(flag, it),
            }
        };

        match flag {
            "-h" | "--help" => return Err(usage_text().to_string()),
            "--mode" => mode = Mode::parse(&take_value(&mut iter)?)?,
            "--concurrency" => {
                concurrency = take_value(&mut iter)?
                    .parse::<usize>()
                    .map_err(|e| format!("invalid --concurrency: {e}"))?;
            }
            "--iterations" => {
                iterations = take_value(&mut iter)?
                    .parse::<usize>()
                    .map_err(|e| format!("invalid --iterations: {e}"))?;
            }
            "--image" => image = take_value(&mut iter)?,
            "--pin-digest" => {
                if let Some(v) = &inline_value {
                    pin_digest = parse_bool("--pin-digest", v)?;
                } else if let Some(next) = iter.peek()
                    && matches!(
                        next.trim().to_ascii_lowercase().as_str(),
                        "true" | "false" | "1" | "0" | "yes" | "no" | "on" | "off"
                    )
                {
                    let v = iter.next().expect("peeked value");
                    pin_digest = parse_bool("--pin-digest", &v)?;
                } else {
                    pin_digest = true;
                }
            }
            "--no-pin-digest" => pin_digest = false,
            "--home" => home = Some(PathBuf::from(take_value(&mut iter)?)),
            "--exec" => exec_cmd = take_value(&mut iter)?,
            "--net-check" => net_check = true,
            "--no-net" => no_net = true,
            "--thp-check" => thp_check = true,
            "--sudo-smaps" => sudo_smaps = true,
            "--hold-ms" => {
                hold_ms = take_value(&mut iter)?
                    .parse::<u64>()
                    .map_err(|e| format!("invalid --hold-ms: {e}"))?;
            }
            "--json" => json = true,
            other => return Err(format!("unknown argument {other:?}\n\n{}", usage_text())),
        }
    }

    if image.trim().is_empty() {
        return Err("--image must not be empty".into());
    }
    if concurrency == 0 {
        return Err("--concurrency must be >= 1".into());
    }
    if iterations == 0 {
        return Err("--iterations must be >= 1".into());
    }
    if exec_cmd.trim().is_empty() {
        return Err("--exec must not be empty".into());
    }
    if home.as_ref().is_some_and(|p| p.as_os_str().is_empty()) {
        return Err("--home path must not be empty".into());
    }

    Ok(Args {
        mode,
        concurrency,
        iterations,
        image,
        pin_digest,
        home,
        exec_cmd,
        net_check,
        no_net,
        thp_check,
        sudo_smaps,
        hold_ms,
        json,
    })
}

fn sandbox_backend_name() -> String {
    match std::env::var("BOXLITE_LINUX_SANDBOX") {
        Ok(v) if !v.trim().is_empty() => v,
        _ => DEFAULT_SANDBOX_LABEL.to_string(),
    }
}

struct BenchHome {
    path: PathBuf,
    source: &'static str,
    _temp_guard: Option<tempfile::TempDir>,
}

fn resolve_home_dir(cli_home: Option<&Path>) -> BoxliteResult<BenchHome> {
    if let Some(path) = cli_home {
        std::fs::create_dir_all(path)?;
        return Ok(BenchHome {
            path: path.to_path_buf(),
            source: "cli",
            _temp_guard: None,
        });
    }
    let temp = tempfile::Builder::new()
        .prefix("boxlite-bench-")
        .tempdir()?;
    let path = temp.path().to_path_buf();
    Ok(BenchHome {
        path,
        source: "temp",
        _temp_guard: Some(temp),
    })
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
        if existing.to_ascii_lowercase() != digest {
            return Err(format!(
                "image digest mismatch for {trimmed:?}: resolved {digest}"
            ));
        }
        return Ok(format!("{repo}@{digest}"));
    }

    let repo = match trimmed.rsplit_once(':') {
        Some((name, tag)) if !tag.contains('/') && !tag.is_empty() => name,
        _ => trimmed,
    };
    Ok(format!("{repo}@{digest}"))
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
        "pre_pull: elapsed_ms={:.1} requested={image_ref} manifest_digest={digest} pinned={pinned}",
        t0.elapsed().as_secs_f64() * 1000.0
    );
    Ok(pinned)
}

fn box_options(image: &str, no_net: bool) -> BoxOptions {
    let network_enabled = !no_net;
    let mut advanced = AdvancedBoxOptions::default();
    advanced.security = SecurityOptions {
        jailer_enabled: true,
        seccomp_enabled: true,
        network_enabled,
        ..SecurityOptions::default()
    };
    let network = if no_net {
        NetworkSpec::Disabled
    } else {
        NetworkSpec::Enabled { allow_net: vec![] }
    };
    BoxOptions {
        network,
        rootfs: RootfsSpec::Image(image.to_string()),
        cmd: Some(vec!["sleep".into(), "120".into()]),
        auto_delete: Some(0),
        advanced,
        ..Default::default()
    }
}

fn parse_shim_timing_marker_ms(stderr_text: &str, marker: &str) -> Option<u64> {
    for line in stderr_text.lines() {
        if line.contains(marker)
            && let Some(pos) = line.find("T+")
            && let Some(ms_end) = line[pos + 2..].find("ms:")
        {
            return line[pos + 2..pos + 2 + ms_end].parse().ok();
        }
    }
    None
}

fn parse_shim_config_parsed_ms(stderr_text: &str) -> Option<u64> {
    parse_shim_timing_marker_ms(stderr_text, "config parsed")
}

fn parse_shim_main_entered_ms(stderr_text: &str) -> Option<u64> {
    parse_shim_timing_marker_ms(stderr_text, "main() entered")
}

fn evaluate_net_check(exit_code: i32, stdout: &str, stderr: &str) -> Result<(), String> {
    if exit_code != 0 {
        return Err(format!(
            "net_check exit_code={exit_code} stderr={}",
            stderr.trim()
        ));
    }
    if stdout.lines().any(|line| line.trim() == "NET_OK") {
        Ok(())
    } else {
        Err("net_check failed: NET_OK not reported".into())
    }
}

fn append_err(slot: &mut Option<String>, msg: String) {
    match slot {
        Some(existing) => {
            existing.push_str("; ");
            existing.push_str(&msg);
        }
        None => *slot = Some(msg),
    }
}

fn extract_shim_timing_lines(stderr_text: &str) -> Vec<String> {
    stderr_text
        .lines()
        .filter(|line| line.contains("T+") && line.contains("ms:"))
        .map(|line| line.trim().to_string())
        .collect()
}

fn read_shim_stderr(box_dir: &Path) -> Option<String> {
    std::fs::read_to_string(box_dir.join("shim.stderr")).ok()
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn parse_first_pid(raw: &str) -> Option<u32> {
    raw.trim()
        .split(|c: char| !c.is_ascii_digit())
        .find(|s| !s.is_empty())
        .and_then(|s| s.parse::<u32>().ok())
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct ProcStatus {
    name: Option<String>,
    ppid: Option<u32>,
    threads: Option<u32>,
    no_new_privs: Option<String>,
    seccomp: Option<String>,
    seccomp_filters: Option<String>,
    cap_inh: Option<String>,
    cap_prm: Option<String>,
    cap_eff: Option<String>,
    cap_bnd: Option<String>,
    cap_amb: Option<String>,
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn parse_proc_status(content: &str) -> ProcStatus {
    let mut status = ProcStatus::default();
    for line in content.lines() {
        let Some((key, raw_val)) = line.split_once(':') else {
            continue;
        };
        let val = raw_val.trim();
        match key {
            "Name" => status.name = Some(val.to_string()),
            "PPid" => status.ppid = val.parse::<u32>().ok(),
            "Threads" => status.threads = val.parse::<u32>().ok(),
            "NoNewPrivs" => status.no_new_privs = Some(val.to_string()),
            "Seccomp" => status.seccomp = Some(val.to_string()),
            "Seccomp_filters" => status.seccomp_filters = Some(val.to_string()),
            "CapInh" => status.cap_inh = Some(val.to_string()),
            "CapPrm" => status.cap_prm = Some(val.to_string()),
            "CapEff" => status.cap_eff = Some(val.to_string()),
            "CapBnd" => status.cap_bnd = Some(val.to_string()),
            "CapAmb" => status.cap_amb = Some(val.to_string()),
            _ => {}
        }
    }
    status
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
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
        let Some(val_str) = parts.next() else {
            continue;
        };
        let Ok(val_kb) = val_str.parse::<u64>() else {
            continue;
        };
        match key {
            "Rss:" => {
                rollup.rss_kb = val_kb;
                saw_any = true;
            }
            "Pss:" => {
                rollup.pss_kb = val_kb;
                saw_any = true;
            }
            "Private_Clean:" => {
                rollup.private_clean_kb = val_kb;
                saw_any = true;
            }
            "Private_Dirty:" => {
                rollup.private_dirty_kb = val_kb;
                saw_any = true;
            }
            "AnonHugePages:" => {
                rollup.anon_huge_pages_kb = val_kb;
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

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn resolve_shim_pid_with(
    root_pid: u32,
    read_comm: impl FnOnce(u32) -> Option<String>,
    find_shim: impl FnOnce(u32) -> Option<u32>,
) -> Option<u32> {
    if read_comm(root_pid).as_deref() != Some("bwrap") {
        return Some(root_pid);
    }
    find_shim(root_pid)
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn find_shim_descendant_in_map(
    root_pid: u32,
    children_by_ppid: &std::collections::HashMap<u32, Vec<(u32, String)>>,
) -> Option<u32> {
    use std::collections::{HashSet, VecDeque};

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
            if is_shim_comm(comm) {
                return Some(*child_pid);
            }
            queue.push_back(*child_pid);
        }
    }
    None
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SmapsSource {
    Direct,
    Sudo,
    Unavailable,
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
impl SmapsSource {
    fn as_str(self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::Sudo => "sudo-n",
            Self::Unavailable => "unavailable",
        }
    }
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Clone, Debug, Default)]
struct ShimInspection {
    requested_backend: String,
    via_bwrap: Option<bool>,
    raw_pid: Option<u32>,
    shim_pid: Option<u32>,
    parent_comm: Option<String>,
    status: Option<ProcStatus>,
    smaps: Option<SmapsRollup>,
    smaps_source: Option<SmapsSource>,
    smaps_note: Option<String>,
}

fn classify_observed_backend(
    via_bwrap: Option<bool>,
    status: Option<&ProcStatus>,
    requested_sandbox: Option<&str>,
) -> Option<&'static str> {
    match via_bwrap {
        Some(true) => Some("bwrap"),
        Some(false) => {
            let has_nnp = status
                .and_then(|s| s.no_new_privs.as_deref())
                .is_some_and(|v| v == "1");
            // `/proc/<pid>/status` cannot distinguish native Landlock from an
            // unsandboxed direct spawn whose seccomp filter also sets NoNewPrivs=1.
            if has_nnp && matches!(requested_sandbox, Some("native" | "landlock")) {
                Some("native")
            } else {
                Some("unverified")
            }
        }
        None => None,
    }
}

impl ShimInspection {
    fn observed_backend(&self) -> Option<&'static str> {
        let requested = if self.requested_backend.is_empty()
            || self.requested_backend == DEFAULT_SANDBOX_LABEL
        {
            None
        } else {
            Some(self.requested_backend.as_str())
        };
        classify_observed_backend(self.via_bwrap, self.status.as_ref(), requested)
    }
}

#[cfg(target_os = "linux")]
fn read_proc_comm(pid: u32) -> Option<String> {
    std::fs::read_to_string(format!("/proc/{pid}/comm"))
        .ok()
        .map(|s| s.trim().to_string())
}

#[cfg(target_os = "linux")]
fn find_shim_descendant_via_children(root_pid: u32) -> Option<u32> {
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
            let Ok(content) = std::fs::read_to_string(task.path().join("children")) else {
                continue;
            };
            for child in parse_proc_children(&content) {
                if !visited.insert(child) {
                    continue;
                }
                if let Some(comm) = read_proc_comm(child)
                    && is_shim_comm(&comm)
                {
                    return Some(child);
                }
                queue.push_back(child);
            }
        }
    }
    None
}

#[cfg(target_os = "linux")]
fn find_shim_descendant_via_stat(root_pid: u32) -> Option<u32> {
    use std::collections::HashMap;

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

    find_shim_descendant_in_map(root_pid, &children_by_ppid)
}

#[cfg(target_os = "linux")]
fn resolve_shim_pid(root_pid: u32) -> (Option<u32>, Option<bool>) {
    let root_comm = read_proc_comm(root_pid);
    let via_bwrap = match root_comm.as_deref() {
        Some("bwrap") => Some(true),
        Some(_) => Some(false),
        None => None,
    };
    let shim_pid = resolve_shim_pid_with(
        root_pid,
        |_| root_comm,
        |pid| find_shim_descendant_via_children(pid).or_else(|| find_shim_descendant_via_stat(pid)),
    );
    (shim_pid, via_bwrap)
}

#[cfg(target_os = "linux")]
fn read_smaps_rollup_for_pid(
    shim_pid: u32,
    sudo_smaps: bool,
) -> (Option<SmapsRollup>, SmapsSource, Option<String>) {
    let path = format!("/proc/{shim_pid}/smaps_rollup");
    match std::fs::read_to_string(&path) {
        Ok(content) => match parse_smaps_rollup(&content) {
            Some(rollup) => (Some(rollup), SmapsSource::Direct, None),
            None => (
                None,
                SmapsSource::Unavailable,
                Some(format!("{path} contained no recognized metrics")),
            ),
        },
        Err(direct_err) => {
            if sudo_smaps {
                match std::process::Command::new("sudo")
                    .args(["-n", "cat", &path])
                    .output()
                {
                    Ok(out) if out.status.success() => {
                        let content = String::from_utf8_lossy(&out.stdout);
                        match parse_smaps_rollup(&content) {
                            Some(rollup) => (Some(rollup), SmapsSource::Sudo, None),
                            None => (
                                None,
                                SmapsSource::Unavailable,
                                Some(format!("sudo -n cat {path} returned no recognized metrics")),
                            ),
                        }
                    }
                    Ok(out) => {
                        let stderr = String::from_utf8_lossy(&out.stderr);
                        (
                            None,
                            SmapsSource::Unavailable,
                            Some(format!(
                                "direct read failed ({direct_err}); sudo -n cat {path} failed (status={}): {}",
                                out.status,
                                stderr.trim()
                            )),
                        )
                    }
                    Err(sudo_err) => (
                        None,
                        SmapsSource::Unavailable,
                        Some(format!(
                            "direct read failed ({direct_err}); failed to execute sudo: {sudo_err}"
                        )),
                    ),
                }
            } else {
                (
                    None,
                    SmapsSource::Unavailable,
                    Some(format!(
                        "cannot read {path} ({direct_err}); PR_SET_DUMPABLE(0) blocks non-root reads — rerun with --sudo-smaps"
                    )),
                )
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn inspect_shim(
    raw_pid: Option<u32>,
    box_dir: &Path,
    requested_backend: &str,
    read_smaps: bool,
    sudo_smaps: bool,
) -> ShimInspection {
    let mut info = ShimInspection {
        requested_backend: requested_backend.to_string(),
        raw_pid,
        ..Default::default()
    };
    if info.raw_pid.is_none() {
        info.raw_pid = std::fs::read_to_string(box_dir.join("shim.pid"))
            .ok()
            .and_then(|s| parse_first_pid(&s));
    }
    let Some(root_pid) = info.raw_pid else {
        return info;
    };
    let (shim_pid, via_bwrap) = resolve_shim_pid(root_pid);
    info.via_bwrap = via_bwrap;
    let Some(shim_pid) = shim_pid else {
        return info;
    };
    info.shim_pid = Some(shim_pid);

    let status_path = format!("/proc/{shim_pid}/status");
    if let Ok(content) = std::fs::read_to_string(&status_path) {
        let status = parse_proc_status(&content);
        if let Some(ppid) = status.ppid {
            info.parent_comm = read_proc_comm(ppid);
            if info.parent_comm.as_deref() == Some("bwrap") {
                info.via_bwrap = Some(true);
            }
        }
        info.status = Some(status);
    }

    if read_smaps {
        let (smaps, source, note) = read_smaps_rollup_for_pid(shim_pid, sudo_smaps);
        info.smaps = smaps;
        info.smaps_source = Some(source);
        info.smaps_note = note;
    }

    info
}

#[cfg(not(target_os = "linux"))]
fn inspect_shim(
    raw_pid: Option<u32>,
    _box_dir: &Path,
    requested_backend: &str,
    _read_smaps: bool,
    _sudo_smaps: bool,
) -> ShimInspection {
    ShimInspection {
        requested_backend: requested_backend.to_string(),
        via_bwrap: None,
        raw_pid,
        shim_pid: raw_pid,
        ..Default::default()
    }
}

fn print_inspection(info: &ShimInspection) {
    println!(
        "inspect: requested_sandbox={} observed_sandbox={} via_bwrap={}",
        info.requested_backend,
        info.observed_backend().unwrap_or("unresolved"),
        info.via_bwrap
            .map_or_else(|| "unknown".into(), |v| v.to_string())
    );
    match (info.raw_pid, info.shim_pid) {
        (Some(raw), Some(shim)) if raw != shim => {
            println!("inspect: raw_shim_pid={raw} shim_pid={shim} (skipped bwrap parent)");
        }
        (_, Some(shim)) => println!("inspect: shim_pid={shim}"),
        (Some(raw), None) => {
            println!("inspect: raw_shim_pid={raw} shim_pid=unresolved");
            return;
        }
        (None, None) => {
            println!("inspect: shim_pid=unavailable");
            return;
        }
    }

    #[cfg(target_os = "linux")]
    {
        if let Some(status) = &info.status {
            println!(
                "inspect: parent_pid={} parent_comm={} name={} threads={}",
                status.ppid.map_or_else(|| "?".into(), |p| p.to_string()),
                info.parent_comm.as_deref().unwrap_or("?"),
                status.name.as_deref().unwrap_or("?"),
                status.threads.map_or_else(|| "?".into(), |t| t.to_string()),
            );
            println!(
                "inspect: NoNewPrivs={} Seccomp={} Seccomp_filters={}",
                status.no_new_privs.as_deref().unwrap_or("?"),
                status.seccomp.as_deref().unwrap_or("?"),
                status.seccomp_filters.as_deref().unwrap_or("?"),
            );
            println!(
                "inspect: CapEff={} CapPrm={} CapInh={} CapAmb={} CapBnd={}",
                status.cap_eff.as_deref().unwrap_or("?"),
                status.cap_prm.as_deref().unwrap_or("?"),
                status.cap_inh.as_deref().unwrap_or("?"),
                status.cap_amb.as_deref().unwrap_or("?"),
                status.cap_bnd.as_deref().unwrap_or("?"),
            );
        } else {
            println!("inspect: /proc/<shim_pid>/status unavailable");
        }

        if let Some(smaps) = &info.smaps {
            println!(
                "inspect: smaps_rollup source={} AnonHugePages={} kB Rss={} kB Pss={} kB Private_Clean={} kB Private_Dirty={} kB",
                info.smaps_source.map_or("?", SmapsSource::as_str),
                smaps.anon_huge_pages_kb,
                smaps.rss_kb,
                smaps.pss_kb,
                smaps.private_clean_kb,
                smaps.private_dirty_kb,
            );
        } else if let Some(note) = &info.smaps_note {
            println!("inspect: smaps_rollup unavailable ({note})");
        }
    }

    #[cfg(not(target_os = "linux"))]
    {
        println!("inspect: /proc security and smaps_rollup checks skipped (non-Linux host)");
    }
}

async fn drain_stream<S>(stream: Option<S>) -> String
where
    S: futures::Stream<Item = String>,
{
    let mut out = String::new();
    if let Some(s) = stream {
        let mut s = std::pin::pin!(s);
        while let Some(chunk) = s.next().await {
            out.push_str(&chunk);
        }
    }
    out
}

async fn exec_shell(bx: &LiteBox, cmd: &str) -> Result<(i32, String, String), String> {
    let mut exec = bx
        .exec(BoxCommand::new("sh").args(["-c", cmd]))
        .await
        .map_err(|e| format!("exec error: {e}"))?;
    let stdout_stream = exec.stdout();
    let stderr_stream = exec.stderr();
    let (stdout, stderr, wait_res) = tokio::join!(
        drain_stream(stdout_stream),
        drain_stream(stderr_stream),
        exec.wait()
    );
    let res = wait_res.map_err(|e| format!("wait error: {e}"))?;
    Ok((res.exit_code, stdout, stderr))
}

#[derive(Debug, Default)]
struct Sample {
    id: String,
    create_ms: f64,
    start_ms: f64,
    /// Combined `create + start` latency in milliseconds (not isolated jailer spawn cost).
    spawn_ms: f64,
    ready_ms: f64,
    destroy_ms: f64,
    /// Elapsed ms from `main() entered` until `config parsed` in `shim.stderr`.
    config_parsed_ms: Option<u64>,
    /// Elapsed ms logged on `main() entered` in `shim.stderr`.
    shim_main_ms: Option<u64>,
    anon_huge_pages_kb: Option<u64>,
    observed_via_bwrap: Option<bool>,
    observed_backend: Option<&'static str>,
    inspection: Option<ShimInspection>,
    ok: bool,
    err: Option<String>,
}

struct RunCtx {
    runtime: Arc<BoxliteRuntime>,
    home_dir: PathBuf,
    image: String,
    backend: String,
    args: Arc<Args>,
}

async fn run_one(
    ctx: Arc<RunCtx>,
    single_inspect: bool,
    start_barrier: Option<Arc<Barrier>>,
) -> Sample {
    if let Some(barrier) = start_barrier {
        barrier.wait().await;
    }

    let mut sample = Sample::default();
    let t_total = Instant::now();
    let t_create = Instant::now();
    let bx = match ctx
        .runtime
        .create(box_options(&ctx.image, ctx.args.no_net), None)
        .await
    {
        Ok(b) => b,
        Err(e) => {
            sample.err = Some(format!("create: {e}"));
            return sample;
        }
    };
    sample.id = bx.id().to_string();
    sample.create_ms = t_create.elapsed().as_secs_f64() * 1000.0;

    let t_start = Instant::now();
    if let Err(e) = bx.start().await {
        sample.err = Some(format!("start: {e}"));
        if let Err(stop_err) = bx.stop().await
            && !matches!(
                stop_err,
                BoxliteError::NotFound(_) | BoxliteError::Stopped(_)
            )
        {
            append_err(&mut sample.err, format!("stop: {stop_err}"));
        }
        if let Err(rm_err) = ctx.runtime.remove(bx.id().as_str(), true).await
            && !matches!(rm_err, BoxliteError::NotFound(_))
        {
            append_err(&mut sample.err, format!("remove: {rm_err}"));
        }
        return sample;
    }
    sample.start_ms = t_start.elapsed().as_secs_f64() * 1000.0;
    sample.spawn_ms = t_total.elapsed().as_secs_f64() * 1000.0;

    let cmd = ctx.args.exec_cmd.as_str();
    match exec_shell(&bx, cmd).await {
        Ok((code, out, err)) => {
            sample.ready_ms = t_total.elapsed().as_secs_f64() * 1000.0;
            if single_inspect {
                println!(
                    "exec_cmd={cmd:?} exit_code={code} stdout={:?} stderr={:?}",
                    out.trim(),
                    err.trim()
                );
            }
            if code != 0 {
                append_err(
                    &mut sample.err,
                    format!("exec exit_code={code} stderr={}", err.trim()),
                );
            }
        }
        Err(e) => append_err(&mut sample.err, e),
    }

    // Collect stderr timing and proc/THP inspection strictly after T_ready is recorded.
    let box_dir = ctx.home_dir.join("boxes").join(bx.id().as_str());
    if let Some(stderr_text) = read_shim_stderr(&box_dir) {
        sample.config_parsed_ms = parse_shim_config_parsed_ms(&stderr_text);
        sample.shim_main_ms = parse_shim_main_entered_ms(&stderr_text);
        if single_inspect {
            let lines = extract_shim_timing_lines(&stderr_text);
            for line in lines.iter().take(12) {
                println!("shim_timing: {line}");
            }
        }
    }

    if single_inspect && ctx.args.net_check && sample.err.is_none() {
        let net_cmd = "ip addr show eth0; echo ---; (wget -qO- --timeout=5 http://example.com >/dev/null 2>&1 || nc -zw5 1.1.1.1 80 >/dev/null 2>&1) && echo NET_OK || echo NET_FAIL";
        match exec_shell(&bx, net_cmd).await {
            Ok((code, out, err)) => {
                println!(
                    "net_check exit_code={code}\nstdout:\n{}\nstderr:\n{}",
                    out.trim(),
                    err.trim()
                );
                if let Err(reason) = evaluate_net_check(code, &out, &err) {
                    append_err(&mut sample.err, reason);
                }
            }
            Err(e) => {
                println!("net_check_error: {e}");
                append_err(&mut sample.err, format!("net_check: {e}"));
            }
        }
    }

    let need_smaps = ctx.args.thp_check || (single_inspect && cfg!(target_os = "linux"));
    if single_inspect || need_smaps {
        let raw_pid = bx.info().await.ok().and_then(|i| i.pid);
        let inspection = inspect_shim(
            raw_pid,
            &box_dir,
            &ctx.backend,
            need_smaps,
            ctx.args.sudo_smaps,
        );
        sample.observed_via_bwrap = inspection.via_bwrap;
        sample.observed_backend = inspection.observed_backend();
        if let Some(smaps) = &inspection.smaps {
            sample.anon_huge_pages_kb = Some(smaps.anon_huge_pages_kb);
        }
        if single_inspect {
            print_inspection(&inspection);
            sample.inspection = Some(inspection);
        }
    }

    if ctx.args.hold_ms > 0 {
        tokio::time::sleep(Duration::from_millis(ctx.args.hold_ms)).await;
    }

    let t_destroy = Instant::now();
    if let Err(e) = bx.stop().await {
        append_err(&mut sample.err, format!("stop: {e}"));
    }
    if let Err(e) = ctx.runtime.remove(bx.id().as_str(), true).await {
        append_err(&mut sample.err, format!("remove: {e}"));
    }
    sample.destroy_ms = t_destroy.elapsed().as_secs_f64() * 1000.0;
    sample.ok = sample.err.is_none();
    sample
}

fn percentile_sorted(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    if sorted.len() == 1 {
        return sorted[0];
    }
    let rank = p.clamp(0.0, 1.0) * (sorted.len() - 1) as f64;
    let lo = rank.floor() as usize;
    let hi = rank.ceil() as usize;
    sorted[lo] + (rank - lo as f64) * (sorted[hi] - sorted[lo])
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

fn sorted_values(samples: &[Sample], f: impl Fn(&Sample) -> Option<f64>) -> Vec<f64> {
    let mut vals: Vec<f64> = samples.iter().filter(|s| s.ok).filter_map(f).collect();
    vals.sort_by(f64::total_cmp);
    vals
}

struct ThpSummary {
    readable: usize,
    unreadable: usize,
    nonzero: usize,
    max_kb: u64,
    avg_kb: f64,
    passed: bool,
}

fn evaluate_thp(samples: &[Sample], thp_check: bool) -> ThpSummary {
    let ok_samples: Vec<&Sample> = samples.iter().filter(|s| s.ok).collect();
    let readable: Vec<u64> = ok_samples
        .iter()
        .filter_map(|s| s.anon_huge_pages_kb)
        .collect();
    let unreadable = ok_samples.len().saturating_sub(readable.len());
    let nonzero = readable.iter().filter(|&&kb| kb > 0).count();
    let max_kb = readable.iter().copied().max().unwrap_or(0);
    let avg_kb = if readable.is_empty() {
        0.0
    } else {
        readable.iter().sum::<u64>() as f64 / readable.len() as f64
    };
    let passed = if !thp_check || !cfg!(target_os = "linux") {
        true
    } else {
        !readable.is_empty() && nonzero > 0
    };
    ThpSummary {
        readable: readable.len(),
        unreadable,
        nonzero,
        max_kb,
        avg_kb,
        passed,
    }
}

async fn run(args: Args) -> BoxliteResult<i32> {
    let bench_home = resolve_home_dir(args.home.as_deref())?;
    let home_dir = bench_home.path.clone();
    let home_source = bench_home.source;
    let requested_sandbox = sandbox_backend_name();
    let args = Arc::new(args);

    println!(
        "bench_config: sandbox_requested={requested_sandbox} mode={} concurrency={} iterations={} net={} image={} pin_digest={} thp_check={} sudo_smaps={} home_source={home_source} home={}",
        args.mode.as_str(),
        args.concurrency,
        args.iterations,
        if args.no_net { "off" } else { "on" },
        args.image,
        args.pin_digest,
        args.thp_check,
        args.sudo_smaps,
        home_dir.display()
    );

    let runtime = Arc::new(BoxliteRuntime::new(BoxliteOptions {
        home_dir: home_dir.clone(),
        ..Default::default()
    })?);

    // Pre-pull and pin digest strictly before benchmark wall timing begins.
    let pinned_image = pre_pull_and_pin(&runtime, &args.image, args.pin_digest).await?;
    let ctx = Arc::new(RunCtx {
        runtime: Arc::clone(&runtime),
        home_dir,
        image: pinned_image.clone(),
        backend: requested_sandbox.clone(),
        args: Arc::clone(&args),
    });

    let wall_start = Instant::now();
    let mut samples = Vec::new();
    match args.mode {
        Mode::Single => {
            let s = run_one(Arc::clone(&ctx), true, None).await;
            println!(
                "sample: id={} ok={} create_ms={:.1} start_ms={:.1} T_spawn(create+start)={:.1}ms T_config_parsed={:?} T_shim_main={:?} T_ready={:.1}ms T_destroy={:.1}ms AnonHugePages_kb={:?} err={:?}",
                s.id,
                s.ok,
                s.create_ms,
                s.start_ms,
                s.spawn_ms,
                s.config_parsed_ms,
                s.shim_main_ms,
                s.ready_ms,
                s.destroy_ms,
                s.anon_huge_pages_kb,
                s.err
            );
            samples.push(s);
        }
        Mode::Burst => {
            for iter in 0..args.iterations {
                let barrier = Arc::new(Barrier::new(args.concurrency));
                let mut set = JoinSet::new();
                for _ in 0..args.concurrency {
                    let c = Arc::clone(&ctx);
                    let b = Arc::clone(&barrier);
                    set.spawn(async move { run_one(c, false, Some(b)).await });
                }
                while let Some(res) = set.join_next().await {
                    let s = res.map_err(|e| BoxliteError::Internal(format!("task join: {e}")))?;
                    println!(
                        "iter={iter} id={} ok={} T_spawn(create+start)={:.1}ms T_config_parsed={:?} T_ready={:.1}ms T_destroy={:.1}ms AnonHugePages_kb={:?} err={:?}",
                        s.id,
                        s.ok,
                        s.spawn_ms,
                        s.config_parsed_ms,
                        s.ready_ms,
                        s.destroy_ms,
                        s.anon_huge_pages_kb,
                        s.err
                    );
                    samples.push(s);
                }
            }
        }
        Mode::Churn => {
            let mut set = JoinSet::new();
            for worker in 0..args.concurrency {
                let c = Arc::clone(&ctx);
                set.spawn(async move {
                    let mut out = Vec::with_capacity(c.args.iterations);
                    for iter in 0..c.args.iterations {
                        let s = run_one(Arc::clone(&c), false, None).await;
                        println!(
                            "worker={worker} iter={iter} id={} ok={} T_spawn(create+start)={:.1}ms T_config_parsed={:?} T_ready={:.1}ms T_destroy={:.1}ms AnonHugePages_kb={:?} err={:?}",
                            s.id,
                            s.ok,
                            s.spawn_ms,
                            s.config_parsed_ms,
                            s.ready_ms,
                            s.destroy_ms,
                            s.anon_huge_pages_kb,
                            s.err
                        );
                        out.push(s);
                    }
                    out
                });
            }
            while let Some(res) = set.join_next().await {
                let out = res.map_err(|e| BoxliteError::Internal(format!("worker join: {e}")))?;
                samples.extend(out);
            }
        }
    }

    let wall_s = wall_start.elapsed().as_secs_f64();
    let total = samples.len();
    let ok_count = samples.iter().filter(|s| s.ok).count();
    let fail_count = total - ok_count;
    let throughput = ok_count as f64 / wall_s.max(0.001);

    let spawns = sorted_values(&samples, |s| Some(s.spawn_ms));
    let readys = sorted_values(&samples, |s| Some(s.ready_ms));
    let destroys = sorted_values(&samples, |s| Some(s.destroy_ms));
    let config_parsed = sorted_values(&samples, |s| s.config_parsed_ms.map(|v| v as f64));
    let shim_mains = sorted_values(&samples, |s| s.shim_main_ms.map(|v| v as f64));

    let observed_via_bwrap = samples.iter().find_map(|s| s.observed_via_bwrap);
    let observed_sandbox = samples.iter().find_map(|s| s.observed_backend);

    let spawn_p50 = percentile_sorted(&spawns, 0.50);
    let spawn_p95 = percentile_sorted(&spawns, 0.95);
    let spawn_max = percentile_sorted(&spawns, 1.0);
    let ready_p50 = percentile_sorted(&readys, 0.50);
    let ready_p95 = percentile_sorted(&readys, 0.95);
    let ready_max = percentile_sorted(&readys, 1.0);
    let destroy_p50 = percentile_sorted(&destroys, 0.50);
    let destroy_p95 = percentile_sorted(&destroys, 0.95);

    println!(
        "summary: sandbox_requested={requested_sandbox} sandbox_observed={} total={total} ok={ok_count} fail={fail_count} wall_s={wall_s:.3} throughput={throughput:.2} boxes/s T_spawn(create+start)_p50={spawn_p50:.1}ms T_spawn(create+start)_p95={spawn_p95:.1}ms T_spawn(create+start)_max={spawn_max:.1}ms T_ready_p50={ready_p50:.1}ms T_ready_p95={ready_p95:.1}ms T_ready_max={ready_max:.1}ms T_destroy_p50={destroy_p50:.1}ms T_destroy_p95={destroy_p95:.1}ms",
        observed_sandbox.unwrap_or("not_sampled"),
    );

    if !config_parsed.is_empty() {
        println!(
            "config_parsed (relative to main() entered): n={} p50={:.1}ms p95={:.1}ms max={:.1}ms",
            config_parsed.len(),
            percentile_sorted(&config_parsed, 0.50),
            percentile_sorted(&config_parsed, 0.95),
            percentile_sorted(&config_parsed, 1.0),
        );
    }

    let thp = evaluate_thp(&samples, args.thp_check);

    if args.thp_check {
        #[cfg(target_os = "linux")]
        {
            if thp.readable == 0 {
                println!(
                    "thp_check: FAIL (readable=0 unreadable={}; PR_SET_DUMPABLE(0) blocks non-root smaps_rollup reads — rerun with --sudo-smaps)",
                    thp.unreadable
                );
            } else if thp.nonzero > 0 {
                println!(
                    "thp_check: PASS (AnonHugePages > 0 in {}/{} samples, unreadable={}, avg={:.0} kB, max={} kB)",
                    thp.nonzero, thp.readable, thp.unreadable, thp.avg_kb, thp.max_kb
                );
            } else {
                println!(
                    "thp_check: FAIL (AnonHugePages == 0 in all {} readable samples, unreadable={}; check host THP policy and BOXLITE_VMM_USE_THP/KRUN_USE_THP)",
                    thp.readable, thp.unreadable
                );
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            println!("thp_check: SKIPPED (non-Linux host)");
        }
    }

    let shutdown_err = runtime.shutdown(None).await.err().map(|e| e.to_string());
    if let Some(ref e) = shutdown_err {
        eprintln!("shutdown_error: {e}");
    }

    if args.json {
        let config_parsed_json = if config_parsed.is_empty() {
            serde_json::Value::Null
        } else {
            json!({
                "n": config_parsed.len(),
                "p50_ms": round1(percentile_sorted(&config_parsed, 0.50)),
                "p95_ms": round1(percentile_sorted(&config_parsed, 0.95)),
                "max_ms": round1(percentile_sorted(&config_parsed, 1.0)),
            })
        };
        let shim_main_json = if shim_mains.is_empty() {
            serde_json::Value::Null
        } else {
            json!({
                "n": shim_mains.len(),
                "p50_ms": round1(percentile_sorted(&shim_mains, 0.50)),
                "p95_ms": round1(percentile_sorted(&shim_mains, 0.95)),
                "max_ms": round1(percentile_sorted(&shim_mains, 1.0)),
            })
        };
        let thp_json = if args.thp_check {
            json!({
                "checked": cfg!(target_os = "linux"),
                "passed": thp.passed,
                "readable": thp.readable,
                "unreadable": thp.unreadable,
                "nonzero": thp.nonzero,
                "anon_huge_pages_kb_avg": round1(thp.avg_kb),
                "anon_huge_pages_kb_max": thp.max_kb,
            })
        } else {
            serde_json::Value::Null
        };
        let inspect_json = samples
            .first()
            .and_then(|s| s.inspection.as_ref())
            .map(|info| {
                let st = info.status.as_ref();
                json!({
                    "sandbox_requested": info.requested_backend,
                    "sandbox_observed": info.observed_backend(),
                    "via_bwrap": info.via_bwrap,
                    "raw_shim_pid": info.raw_pid,
                    "shim_pid": info.shim_pid,
                    "parent_pid": st.and_then(|s| s.ppid),
                    "parent_comm": info.parent_comm,
                    "no_new_privs": st.and_then(|s| s.no_new_privs.as_deref()),
                    "seccomp": st.and_then(|s| s.seccomp.as_deref()),
                    "seccomp_filters": st.and_then(|s| s.seccomp_filters.as_deref()),
                    "cap_eff": st.and_then(|s| s.cap_eff.as_deref()),
                    "cap_prm": st.and_then(|s| s.cap_prm.as_deref()),
                    "cap_inh": st.and_then(|s| s.cap_inh.as_deref()),
                    "cap_amb": st.and_then(|s| s.cap_amb.as_deref()),
                    "cap_bnd": st.and_then(|s| s.cap_bnd.as_deref()),
                    "anon_huge_pages_kb": info.smaps.as_ref().map(|r| r.anon_huge_pages_kb),
                    "smaps_source": info.smaps_source.map(SmapsSource::as_str),
                })
            });

        let doc = json!({
            "sandbox_requested": requested_sandbox,
            "sandbox_observed": observed_sandbox,
            "via_bwrap": observed_via_bwrap,
            "mode": args.mode.as_str(),
            "concurrency": args.concurrency,
            "iterations": args.iterations,
            "net": if args.no_net { "off" } else { "on" },
            "image": pinned_image,
            "total": total,
            "ok": ok_count,
            "fail": fail_count,
            "shutdown_error": shutdown_err,
            "wall_s": round3(wall_s),
            "throughput_boxes_per_s": round3(throughput),
            "t_spawn_scope": "create+start",
            "t_spawn_ms": {
                "p50": round1(spawn_p50),
                "p95": round1(spawn_p95),
                "max": round1(spawn_max),
            },
            "t_ready_ms": {
                "p50": round1(ready_p50),
                "p95": round1(ready_p95),
                "max": round1(ready_max),
            },
            "t_destroy_ms": {
                "p50": round1(destroy_p50),
                "p95": round1(destroy_p95),
            },
            "t_config_parsed_ms": config_parsed_json,
            "t_shim_main_ms": shim_main_json,
            "thp": thp_json,
            "inspect": inspect_json,
        });
        println!("{doc}");
    }

    if fail_count > 0 || !thp.passed || shutdown_err.is_some() {
        Ok(1)
    } else {
        Ok(0)
    }
}

#[tokio::main(flavor = "multi_thread")]
async fn main() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn")),
        )
        .with_writer(std::io::stderr)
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

    match run(args).await {
        Ok(code) => {
            if code != 0 {
                std::process::exit(code);
            }
        }
        Err(err) => {
            eprintln!("fatal: {err}");
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_args_defaults_and_overrides() {
        let defaults = parse_args_from(std::iter::empty::<String>()).expect("defaults");
        assert_eq!(defaults.mode, Mode::Single);
        assert_eq!(defaults.concurrency, 32);
        assert_eq!(defaults.iterations, 1);
        assert_eq!(defaults.image, "alpine:latest");
        assert!(defaults.pin_digest);
        assert!(defaults.home.is_none());
        assert_eq!(defaults.exec_cmd, "true");
        assert!(!defaults.net_check);
        assert!(!defaults.no_net);
        assert!(!defaults.thp_check);
        assert!(!defaults.sudo_smaps);
        assert_eq!(defaults.hold_ms, 0);
        assert!(!defaults.json);

        let custom = parse_args_from(
            [
                "--mode=burst",
                "--concurrency",
                "16",
                "--iterations",
                "3",
                "--image",
                "debian:bookworm-slim",
                "--no-pin-digest",
                "--home",
                "/tmp/boxlite-bench",
                "--exec",
                "echo hi",
                "--net-check",
                "--no-net",
                "--thp-check",
                "--sudo-smaps",
                "--hold-ms",
                "50",
                "--json",
            ]
            .into_iter()
            .map(String::from),
        )
        .expect("custom args");
        assert_eq!(custom.mode, Mode::Burst);
        assert_eq!(custom.concurrency, 16);
        assert_eq!(custom.iterations, 3);
        assert_eq!(custom.image, "debian:bookworm-slim");
        assert!(!custom.pin_digest);
        assert_eq!(custom.home, Some(PathBuf::from("/tmp/boxlite-bench")));
        assert_eq!(custom.exec_cmd, "echo hi");
        assert!(custom.net_check);
        assert!(custom.no_net);
        assert!(custom.thp_check);
        assert!(custom.sudo_smaps);
        assert_eq!(custom.hold_ms, 50);
        assert!(custom.json);
    }

    #[test]
    fn parse_args_pin_digest_forms() {
        let bare = parse_args_from(
            ["--pin-digest", "--mode", "churn"]
                .into_iter()
                .map(String::from),
        )
        .expect("bare --pin-digest");
        assert!(bare.pin_digest);
        assert_eq!(bare.mode, Mode::Churn);

        let explicit_false =
            parse_args_from(["--pin-digest", "false"].into_iter().map(String::from))
                .expect("--pin-digest false");
        assert!(!explicit_false.pin_digest);

        let inline_false = parse_args_from(["--pin-digest=0"].into_iter().map(String::from))
            .expect("--pin-digest=0");
        assert!(!inline_false.pin_digest);

        assert!(parse_args_from(["--concurrency", "0"].into_iter().map(String::from)).is_err());
        assert!(parse_args_from(["--iterations", "0"].into_iter().map(String::from)).is_err());
        assert!(parse_args_from(["--mode", "invalid"].into_iter().map(String::from)).is_err());
    }

    #[test]
    fn pin_image_ref_handles_tags_ports_and_digests() {
        let digest = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let other = "sha256:fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";

        assert_eq!(
            pin_image_ref("alpine:latest", digest).unwrap(),
            format!("alpine@{digest}")
        );
        assert_eq!(
            pin_image_ref("localhost:5000/org/app:v1", digest).unwrap(),
            format!("localhost:5000/org/app@{digest}")
        );
        assert_eq!(
            pin_image_ref("localhost:5000/org/app", digest).unwrap(),
            format!("localhost:5000/org/app@{digest}")
        );
        assert_eq!(
            pin_image_ref(&format!("alpine@{digest}"), digest).unwrap(),
            format!("alpine@{digest}")
        );
        assert!(pin_image_ref(&format!("alpine@{other}"), digest).is_err());
        assert!(pin_image_ref("alpine:latest", "bad-digest").is_err());
    }

    #[test]
    fn parse_shim_timing_markers_and_lines() {
        let stderr = "\
[shim] 00:00:00.001 T+0ms: main() entered
[shim] 00:00:00.005 T+12ms: config parsed
noise line
[shim] 00:00:00.020 T+25ms: ready
";
        assert_eq!(parse_shim_main_entered_ms(stderr), Some(0));
        assert_eq!(parse_shim_config_parsed_ms(stderr), Some(12));
        assert_eq!(extract_shim_timing_lines(stderr).len(), 3);
        assert_eq!(parse_shim_config_parsed_ms("no match"), None);
        assert_eq!(parse_shim_main_entered_ms("no match"), None);
    }

    #[test]
    fn evaluate_net_check_rejects_failures() {
        assert!(evaluate_net_check(0, "eth0\nNET_OK\n", "").is_ok());
        assert!(evaluate_net_check(0, "eth0\nNET_FAIL\n", "").is_err());
        assert!(evaluate_net_check(1, "NET_OK\n", "boom").is_err());
        assert!(evaluate_net_check(0, "", "").is_err());
    }

    #[test]
    fn parse_proc_status_extracts_security_fields() {
        let content = "\
Name:\tboxlite-shim
PPid:\t1000
Threads:\t7
NoNewPrivs:\t1
Seccomp:\t2
Seccomp_filters:\t1
CapInh:\t0000000000000000
CapPrm:\t0000000000000000
CapEff:\t0000000000000000
CapBnd:\t0000000000000000
CapAmb:\t0000000000000000
";
        let st = parse_proc_status(content);
        assert_eq!(st.name.as_deref(), Some("boxlite-shim"));
        assert_eq!(st.ppid, Some(1000));
        assert_eq!(st.threads, Some(7));
        assert_eq!(st.no_new_privs.as_deref(), Some("1"));
        assert_eq!(st.seccomp.as_deref(), Some("2"));
        assert_eq!(st.seccomp_filters.as_deref(), Some("1"));
        assert_eq!(st.cap_eff.as_deref(), Some("0000000000000000"));
        assert_eq!(st.cap_prm.as_deref(), Some("0000000000000000"));
        assert_eq!(st.cap_inh.as_deref(), Some("0000000000000000"));
        assert_eq!(st.cap_amb.as_deref(), Some("0000000000000000"));
        assert_eq!(st.cap_bnd.as_deref(), Some("0000000000000000"));
    }

    #[test]
    fn parse_smaps_rollup_and_proc_helpers() {
        let smaps = "\
55f00000-55f10000 ---p 00000000 00:00 0 [rollup]
Rss:              131072 kB
Pss:               24576 kB
Private_Clean:      4096 kB
Private_Dirty:      8192 kB
AnonHugePages:      2048 kB
";
        assert_eq!(
            parse_smaps_rollup(smaps),
            Some(SmapsRollup {
                rss_kb: 131072,
                pss_kb: 24576,
                private_clean_kb: 4096,
                private_dirty_kb: 8192,
                anon_huge_pages_kb: 2048,
            })
        );
        assert!(parse_smaps_rollup("").is_none());

        assert_eq!(parse_first_pid(" 4242\n"), Some(4242));
        assert_eq!(parse_proc_children("12 34\n56"), vec![12, 34, 56]);
        assert_eq!(
            parse_proc_stat_ppid("55 (weird (name)) R 4242 4242 1 0 -1 0"),
            Some((55, "weird (name)", 4242))
        );
    }

    #[test]
    fn resolve_shim_pid_skips_nested_bwrap_and_matches_libkrun() {
        use std::collections::HashMap;

        assert_eq!(
            resolve_shim_pid_with(
                100,
                |_| Some("boxlite-shim".into()),
                |_| panic!("native shim must not walk descendants")
            ),
            Some(100)
        );
        assert_eq!(
            resolve_shim_pid_with(200, |_| Some("bwrap".into()), |_| Some(201)),
            Some(201)
        );
        assert_eq!(
            resolve_shim_pid_with(300, |_| Some("bwrap".into()), |_| None),
            None
        );

        let mut tree: HashMap<u32, Vec<(u32, String)>> = HashMap::new();
        tree.insert(10, vec![(11, "bwrap".into())]);
        tree.insert(11, vec![(12, "libkrun VM".into())]);
        assert_eq!(find_shim_descendant_in_map(10, &tree), Some(12));

        let mut shim_tree: HashMap<u32, Vec<(u32, String)>> = HashMap::new();
        shim_tree.insert(20, vec![(21, "bwrap".into())]);
        shim_tree.insert(21, vec![(22, "boxlite-shim".into())]);
        assert_eq!(find_shim_descendant_in_map(20, &shim_tree), Some(22));

        // Cycle safety: never loops when graph contains a back-edge.
        let mut cyclic: HashMap<u32, Vec<(u32, String)>> = HashMap::new();
        cyclic.insert(30, vec![(31, "bwrap".into())]);
        cyclic.insert(31, vec![(30, "bwrap".into())]);
        assert_eq!(find_shim_descendant_in_map(30, &cyclic), None);
    }

    #[test]
    fn resolve_home_dir_uses_isolated_temp_dir_by_default() {
        let path;
        {
            let home = resolve_home_dir(None).expect("temp home");
            assert_eq!(home.source, "temp");
            assert!(home.path.starts_with(std::env::temp_dir()));
            assert!(home.path.is_dir());
            path = home.path.clone();
        }
        assert!(!path.exists(), "temp home dir should be cleaned up on drop");

        let explicit_parent = tempfile::tempdir().expect("explicit parent");
        let explicit_path = explicit_parent.path().join("user-home");
        {
            let home = resolve_home_dir(Some(&explicit_path)).expect("cli home");
            assert_eq!(home.source, "cli");
            assert_eq!(home.path, explicit_path);
            assert!(home.path.is_dir());
        }
        assert!(
            explicit_path.is_dir(),
            "explicit --home dir must not be deleted on drop"
        );
    }

    #[test]
    fn classify_observed_backend_requires_nnp_and_native_request() {
        let nnp_on = ProcStatus {
            no_new_privs: Some("1".into()),
            ..Default::default()
        };
        let nnp_off = ProcStatus {
            no_new_privs: Some("0".into()),
            ..Default::default()
        };
        assert_eq!(
            classify_observed_backend(Some(true), None, None),
            Some("bwrap")
        );
        assert_eq!(
            classify_observed_backend(Some(true), Some(&nnp_on), Some("native")),
            Some("bwrap")
        );
        assert_eq!(
            classify_observed_backend(Some(false), Some(&nnp_on), Some("native")),
            Some("native")
        );
        assert_eq!(
            classify_observed_backend(Some(false), Some(&nnp_on), Some("landlock")),
            Some("native")
        );
        assert_eq!(
            classify_observed_backend(Some(false), Some(&nnp_on), None),
            Some("unverified")
        );
        assert_eq!(
            classify_observed_backend(Some(false), Some(&nnp_on), Some("auto")),
            Some("unverified")
        );
        assert_eq!(
            classify_observed_backend(Some(false), Some(&nnp_on), Some("bwrap")),
            Some("unverified")
        );
        assert_eq!(
            classify_observed_backend(Some(false), Some(&nnp_off), Some("native")),
            Some("unverified")
        );
        assert_eq!(
            classify_observed_backend(Some(false), None, Some("native")),
            Some("unverified")
        );
        assert_eq!(
            classify_observed_backend(None, Some(&nnp_on), Some("native")),
            None
        );
    }

    #[test]
    fn percentile_sorted_interpolates() {
        assert_eq!(percentile_sorted(&[], 0.50), 0.0);
        assert_eq!(percentile_sorted(&[42.0], 0.95), 42.0);
        let vals = [10.0, 20.0, 30.0, 40.0];
        assert!((percentile_sorted(&vals, 0.50) - 25.0).abs() < 1e-9);
        assert!((percentile_sorted(&vals, 0.95) - 38.5).abs() < 1e-9);
        assert!((percentile_sorted(&vals, 1.0) - 40.0).abs() < 1e-9);
    }
}
