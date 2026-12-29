//! Integration tests for jailer enforcement.
//!
//! Verifies:
//! 1. Jailer is enabled by default on macOS and Linux
//! 2. Boxes start and execute correctly with jailer enabled (regression guard)
//! 3. Explicitly disabling the jailer still works
//! 4. On Linux: bwrap creates isolated mount/user namespaces
//! 5. On Linux: native Landlock jailer (`BOXLITE_LINUX_SANDBOX=native`) enforces
//!    fail-closed backend selection, seccomp, cap-drop, `PR_SET_DUMPABLE(0)`,
//!    networking, volume mounts, and detach lifecycle

mod common;

use boxlite::runtime::advanced_options::{AdvancedBoxOptions, SecurityOptions};
use boxlite::runtime::options::{BoxOptions, NetworkSpec};
use common::box_test::BoxTestBase;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;

// ============================================================================
// JAILER-SPECIFIC HELPERS
// ============================================================================

#[cfg(target_os = "macos")]
const MACOS_UNIX_SOCKET_PATH_MAX: usize = 104;

fn jailer_test_home_base_dir() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".boxlite-it")
}

#[cfg(target_os = "macos")]
fn assert_macos_socket_path_budget(home_dir: &std::path::Path) {
    let probe = home_dir
        .join("boxes")
        .join("12345678-1234-1234-1234-123456789abc")
        .join("sockets")
        .join("box.sock");
    let probe_len = probe.to_string_lossy().len();
    let budget = MACOS_UNIX_SOCKET_PATH_MAX - 1;
    assert!(
        probe_len <= budget,
        "Jailer test home base is too long for macOS Unix socket paths \
         (probe={}, len={}, budget={}). Use a shorter base path than {}",
        probe.display(),
        probe_len,
        budget,
        home_dir.display()
    );
}

/// Per-test home for jailer tests under `~/.boxlite-it`.
///
/// Uses a short base path to satisfy macOS 104-char Unix socket path limit.
/// Cleanup: `PerTestBoxHome` (owned by `BoxTestBase` after `.home` is moved)
/// handles per-test TempDir removal via Drop. The base dir `~/.boxlite-it`
/// is left in place (shared across test runs).
struct JailerHome {
    home: boxlite_test_utils::home::PerTestBoxHome,
}

impl JailerHome {
    fn new() -> Self {
        let base = jailer_test_home_base_dir();
        std::fs::create_dir_all(&base).expect("create jailer test home base");
        let home = boxlite_test_utils::home::PerTestBoxHome::new_in(
            base.to_str().expect("base path UTF-8"),
        );

        #[cfg(target_os = "macos")]
        assert_macos_socket_path_budget(&home.path);
        #[cfg(target_os = "macos")]
        {
            let canonical = home
                .path
                .canonicalize()
                .unwrap_or_else(|_| home.path.clone());
            assert!(
                !canonical.starts_with("/private/tmp"),
                "jailer tests must not use /private/tmp as home_dir: {}",
                canonical.display()
            );
        }

        Self { home }
    }
}

fn jailer_enabled_options() -> BoxOptions {
    let mut advanced = AdvancedBoxOptions::default();
    advanced.security = SecurityOptions {
        jailer_enabled: true,
        ..SecurityOptions::default()
    };
    BoxOptions {
        advanced,
        ..common::alpine_opts()
    }
}

fn jailer_disabled_options() -> BoxOptions {
    let mut advanced = AdvancedBoxOptions::default();
    advanced.security = SecurityOptions {
        jailer_enabled: false,
        ..SecurityOptions::default()
    };
    BoxOptions {
        advanced,
        ..common::alpine_opts()
    }
}

#[cfg(target_os = "macos")]
fn with_sandbox_profile(mut options: BoxOptions, profile_path: std::path::PathBuf) -> BoxOptions {
    options.advanced.security.sandbox_profile = Some(profile_path);
    options
}

#[cfg(target_os = "macos")]
fn sandbox_exec_available() -> bool {
    std::path::Path::new("/usr/bin/sandbox-exec").exists()
}

#[cfg(target_os = "macos")]
fn sbpl_escape(path: &std::path::Path) -> String {
    path.display()
        .to_string()
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
}

#[cfg(target_os = "macos")]
fn write_deny_boxes_profile(home_dir: &std::path::Path) -> std::path::PathBuf {
    let raw_boxes = home_dir.join("boxes");
    let canonical_boxes = raw_boxes
        .canonicalize()
        .unwrap_or_else(|_| raw_boxes.clone());

    let mut deny_rules = vec![
        format!(
            "(deny file-read* (subpath \"{}\"))",
            sbpl_escape(raw_boxes.as_path())
        ),
        format!(
            "(deny file-write* (subpath \"{}\"))",
            sbpl_escape(raw_boxes.as_path())
        ),
    ];

    if canonical_boxes != raw_boxes {
        deny_rules.push(format!(
            "(deny file-read* (subpath \"{}\"))",
            sbpl_escape(canonical_boxes.as_path())
        ));
        deny_rules.push(format!(
            "(deny file-write* (subpath \"{}\"))",
            sbpl_escape(canonical_boxes.as_path())
        ));
    }

    let profile = format!("(version 1)\n(allow default)\n{}\n", deny_rules.join("\n"));

    let profile_path = home_dir.join("deny-boxes.sbpl");
    std::fs::write(&profile_path, profile).expect("Failed to write deny profile");
    profile_path
}

// ============================================================================
// DEFAULT CONFIGURATION TESTS
// ============================================================================

/// Verify SecurityOptions::default() enables the jailer (secure by default).
///
/// Since #652 the default profile is fully enabled on every supported
/// platform, so `jailer_enabled` is `true` on both macOS and Linux.
#[test]
fn default_security_options_enable_jailer_on_supported_platforms() {
    let opts = SecurityOptions::default();

    assert!(
        opts.jailer_enabled,
        "Jailer should be enabled by default (secure by default)"
    );
}

/// Verify SecurityOptions::disabled() always disables the jailer.
#[test]
fn development_mode_disables_jailer() {
    let opts = SecurityOptions::disabled();
    assert!(
        !opts.jailer_enabled,
        "Development mode must always disable the jailer"
    );
}

/// Verify SecurityOptions::enabled() enables the jailer on Linux/macOS.
#[test]
fn standard_mode_enables_jailer() {
    let opts = SecurityOptions::enabled();

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    assert!(
        opts.jailer_enabled,
        "Standard mode should enable jailer on Linux/macOS"
    );
}

// ============================================================================
// INTEGRATION TESTS: Jailer enabled regression guard
// ============================================================================

#[cfg(target_os = "linux")]
static LINUX_SANDBOX_ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[cfg(target_os = "linux")]
async fn lock_linux_sandbox_env() -> tokio::sync::MutexGuard<'static, ()> {
    LINUX_SANDBOX_ENV_LOCK.lock().await
}

#[cfg(target_os = "linux")]
struct LinuxSandboxEnvGuard {
    prev: Option<std::ffi::OsString>,
    _guard: tokio::sync::MutexGuard<'static, ()>,
}

#[cfg(target_os = "linux")]
impl LinuxSandboxEnvGuard {
    async fn set(value: &str) -> Self {
        let guard = LINUX_SANDBOX_ENV_LOCK.lock().await;
        let prev = std::env::var_os("BOXLITE_LINUX_SANDBOX");
        // SAFETY: Serialized across all tests in this binary via LINUX_SANDBOX_ENV_LOCK.
        unsafe { std::env::set_var("BOXLITE_LINUX_SANDBOX", value) };
        Self {
            prev,
            _guard: guard,
        }
    }

    async fn with_jailer_home(value: &str) -> (JailerHome, Self) {
        let guard = LINUX_SANDBOX_ENV_LOCK.lock().await;
        let prev = std::env::var_os("BOXLITE_LINUX_SANDBOX");
        // Clear BOXLITE_LINUX_SANDBOX while warming the shared cache so neither
        // a caller-supplied value nor the value under test can make
        // SharedResources::global() fail before the test assertion runs.
        // SAFETY: Serialized across all tests in this binary via LINUX_SANDBOX_ENV_LOCK.
        unsafe { std::env::remove_var("BOXLITE_LINUX_SANDBOX") };
        let env_guard = Self {
            prev,
            _guard: guard,
        };
        let jh = JailerHome::new();
        // SAFETY: Serialized across all tests in this binary via LINUX_SANDBOX_ENV_LOCK.
        unsafe { std::env::set_var("BOXLITE_LINUX_SANDBOX", value) };
        (jh, env_guard)
    }
}

#[cfg(target_os = "linux")]
impl Drop for LinuxSandboxEnvGuard {
    fn drop(&mut self) {
        // SAFETY: Restores prior value while holding LINUX_SANDBOX_ENV_LOCK.
        unsafe {
            match &self.prev {
                Some(v) => std::env::set_var("BOXLITE_LINUX_SANDBOX", v),
                None => std::env::remove_var("BOXLITE_LINUX_SANDBOX"),
            }
        }
    }
}

/// Box with jailer enabled starts and executes commands successfully.
#[tokio::test]
async fn jailer_enabled_box_starts_and_executes() {
    #[cfg(target_os = "linux")]
    let _env_guard = lock_linux_sandbox_env().await;

    let jh = JailerHome::new();
    let t = BoxTestBase::with_home(jh.home, jailer_enabled_options()).await;
    t.bx.start().await.unwrap();

    let out = t.exec_stdout("echo", &["jailer-test"]).await;
    assert!(
        out.contains("jailer-test"),
        "Command should succeed with jailer enabled"
    );
}

#[tokio::test]
async fn jailer_shares_single_staged_shim_across_boxes() {
    #[cfg(target_os = "linux")]
    let _env_guard = lock_linux_sandbox_env().await;

    let t = BoxTestBase::with_home(JailerHome::new().home, jailer_enabled_options()).await;
    let second = t
        .runtime
        .create(jailer_enabled_options(), None)
        .await
        .unwrap();
    let box_bin = |bx: &boxlite::LiteBox| {
        t.home_dir()
            .join("boxes")
            .join(bx.id().as_str())
            .join("bin")
    };
    let cache = t.home_dir().join("shims");

    t.bx.start().await.unwrap();
    let generation = fs::read_dir(&cache)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let digest = generation.file_name().unwrap().to_str().unwrap();
    assert_eq!(digest.len(), 16);
    assert!(
        digest
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    );
    let stamp = generation.join(".complete");
    let old = filetime::FileTime::from_unix_time(1, 0);
    filetime::set_file_mtime(&stamp, old).unwrap();
    let shim = generation.join("boxlite-shim");
    let inode = fs::metadata(&shim).unwrap().ino();

    second.start().await.unwrap();
    assert!(filetime::FileTime::from_last_modification_time(&fs::metadata(stamp).unwrap()) > old);
    assert_eq!(fs::read_dir(&cache).unwrap().count(), 1);
    assert_eq!(fs::metadata(&shim).unwrap().ino(), inode);
    let legacy_bin = box_bin(&t.bx);
    assert!(!legacy_bin.exists());
    assert!(!box_bin(&second).exists());

    t.bx.stop().await.unwrap();
    fs::create_dir(&legacy_bin).unwrap();
    fs::write(legacy_bin.join("stale-shim"), b"legacy shim").unwrap();
    let restarted = t.runtime.get(t.bx.id().as_str()).await.unwrap().unwrap();
    restarted.start().await.unwrap();
    assert!(!legacy_bin.exists());
    assert_eq!(fs::read_dir(cache).unwrap().count(), 1);
    assert_eq!(fs::metadata(shim).unwrap().ino(), inode);

    restarted.stop().await.unwrap();
    second.stop().await.unwrap();
    t.runtime.remove(second.id().as_str(), true).await.unwrap();
}

/// #1072: dropping the jailer's own network grants must not take the shim's
/// AF_UNIX control plane with it.
///
/// `security.network_enabled=false` gates host-side grants only, but on macOS
/// those grants carried the profile's sole `network-bind`/`network-outbound`
/// rules — which is how the shim binds `box.sock` and dials `ready.sock`. The
/// box therefore died on `bind: operation not permitted` about a millisecond
/// after start, for any network mode. Paired here with `NetworkSpec::Disabled`
/// because that is the only combination config validation still accepts.
#[tokio::test]
async fn host_network_grants_off_box_starts_and_executes() {
    #[cfg(target_os = "linux")]
    let _env_guard = lock_linux_sandbox_env().await;

    let jh = JailerHome::new();
    let mut advanced = AdvancedBoxOptions::default();
    advanced.security = SecurityOptions {
        jailer_enabled: true,
        network_enabled: false,
        ..SecurityOptions::default()
    };
    let options = BoxOptions {
        advanced,
        network: NetworkSpec::Disabled,
        ..common::alpine_opts()
    };
    let t = BoxTestBase::with_home(jh.home, options).await;
    t.bx.start().await.unwrap();

    let out = t.exec_stdout("echo", &["no-net-grants"]).await;
    assert!(
        out.contains("no-net-grants"),
        "Box must start without the jailer's network grants"
    );
}

/// Box with jailer explicitly disabled still works (development mode).
#[tokio::test]
async fn jailer_disabled_box_starts_and_executes() {
    #[cfg(target_os = "linux")]
    let _env_guard = lock_linux_sandbox_env().await;

    let jh = JailerHome::new();
    let t = BoxTestBase::with_home(jh.home, jailer_disabled_options()).await;
    t.bx.start().await.unwrap();

    let out = t.exec_stdout("echo", &["no-jailer-test"]).await;
    assert!(
        out.contains("no-jailer-test"),
        "Command should succeed with jailer disabled"
    );
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn jailer_enabled_custom_profile_deny_boxes_subpath_blocks_start() {
    if !sandbox_exec_available() {
        eprintln!("Skipping: /usr/bin/sandbox-exec not available");
        return;
    }

    let jh = JailerHome::new();
    let profile_path = write_deny_boxes_profile(&jh.home.path);
    let t = BoxTestBase::with_home(
        jh.home,
        with_sandbox_profile(jailer_enabled_options(), profile_path),
    )
    .await;

    let box_id = t.bx.id().clone();
    let start_result =
        tokio::time::timeout(std::time::Duration::from_secs(600), t.bx.start()).await;

    let start_result = match start_result {
        Ok(result) => result,
        Err(_) => {
            panic!("start() timed out while waiting for sandbox denial");
        }
    };
    assert!(
        start_result.is_err(),
        "Expected start to fail with deny profile for boxes subpath"
    );

    let stderr_path = t
        .home_dir()
        .join("boxes")
        .join(box_id.as_str())
        .join("shim.stderr");
    assert!(
        stderr_path.exists(),
        "shim.stderr should exist after denied startup: {}",
        stderr_path.display()
    );

    let stderr = std::fs::read_to_string(&stderr_path).expect("Should read shim.stderr");
    let stderr_lower = stderr.to_lowercase();
    // "file exists" is valid deny evidence: when the sandbox blocks stat() on a
    // pre-created directory, Rust's create_dir_all can't verify the existing path
    // is a directory and surfaces the original EEXIST from mkdir instead of Ok(()).
    // Without the sandbox, create_dir_all handles existing directories gracefully.
    let has_deny_evidence = stderr_lower.contains("operation not permitted")
        || stderr_lower.contains("sandbox")
        || stderr_lower.contains("deny")
        || stderr_lower.contains("file exists");
    assert!(
        has_deny_evidence,
        "Expected sandbox deny evidence in shim.stderr, got:\n{}",
        stderr
    );
    // Drop: BoxTestBase -> RuntimeImpl::Drop stops non-detached boxes,
    //        PerTestBoxHome -> TempDir cleans up per-test dir.
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn jailer_disabled_with_same_profile_still_starts() {
    if !sandbox_exec_available() {
        eprintln!("Skipping: /usr/bin/sandbox-exec not available");
        return;
    }

    let jh = JailerHome::new();
    let profile_path = write_deny_boxes_profile(&jh.home.path);
    let t = BoxTestBase::with_home(
        jh.home,
        with_sandbox_profile(jailer_disabled_options(), profile_path),
    )
    .await;
    t.bx.start().await.unwrap();

    let out = t
        .exec_stdout("echo", &["profile-ignored-with-jailer-disabled"])
        .await;
    assert!(
        out.contains("profile-ignored-with-jailer-disabled"),
        "Control case should start and execute"
    );
}

// ============================================================================
// LINUX-ONLY: Namespace isolation enforcement
// ============================================================================

/// Find a descendant of `root` whose mount namespace differs from `host`.
///
/// `shim.pid` records the *outer* bwrap launcher, which stays in the host mount
/// namespace. bwrap runs with `--unshare-pid`, so it forks: the sandboxed
/// processes — the inner bwrap and the shim itself (which runs under libkrun,
/// so its `comm` shows as "libkrun VM", not "boxlite-shim") — live in a new
/// namespace below it. Walk `/proc` parent links from `root` and return the
/// first descendant that is actually isolated. Returns `None` only if no
/// descendant left the host namespace, i.e. isolation genuinely failed.
#[cfg(target_os = "linux")]
fn isolated_descendant(root: u32, host: &std::path::Path) -> Option<u32> {
    // A failure to read /proc is a broken test environment, not "no isolation";
    // fail fast with the real cause rather than reporting an isolation failure.
    let procs: Vec<(u32, u32)> = std::fs::read_dir("/proc")
        .expect("read /proc to walk the process tree")
        .flatten()
        .filter_map(|e| {
            let pid = e.file_name().to_str()?.parse::<u32>().ok()?;
            let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
            let ppid = status
                .lines()
                .find_map(|l| l.strip_prefix("PPid:")?.trim().parse::<u32>().ok())?;
            Some((pid, ppid))
        })
        .collect();

    let mut stack = vec![root];
    while let Some(cur) = stack.pop() {
        for (pid, ppid) in &procs {
            if *ppid == cur {
                let isolated = std::fs::read_link(format!("/proc/{pid}/ns/mnt"))
                    .is_ok_and(|ns| ns.as_path() != host);
                if isolated {
                    return Some(*pid);
                }
                stack.push(*pid);
            }
        }
    }
    None
}

/// On Linux, verify bwrap creates an isolated mount namespace for the shim.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn jailer_creates_isolated_mount_namespace() {
    let _env_guard = LinuxSandboxEnvGuard::set("bwrap").await;

    let jh = JailerHome::new();
    let t = BoxTestBase::with_home(jh.home, jailer_enabled_options()).await;
    t.bx.start().await.unwrap();

    // Start a long-running command so the shim stays alive
    let _execution =
        t.bx.exec(boxlite::BoxCommand::new("sleep").arg("30"))
            .await
            .unwrap();

    // Read the shim's PID
    let pid_file = t
        .home_dir()
        .join("boxes")
        .join(t.bx.id().as_str())
        .join("shim.pid");
    let recorded_pid = boxlite::util::PidFileReader::at(&pid_file)
        .read()
        .map(|r| r.pid)
        .expect("Should read shim PID file");

    let self_mnt_ns =
        std::fs::read_link("/proc/self/ns/mnt").expect("Should read own mount namespace");

    // The recorded pid is the outer bwrap launcher, which shares the test's
    // (host) mount namespace; the sandboxed processes are its descendants in a
    // new namespace. Verify at least one descendant is actually isolated.
    let isolated = isolated_descendant(recorded_pid, &self_mnt_ns);

    assert!(
        isolated.is_some(),
        "bwrap should place the sandboxed process tree in a different mount \
         namespace than the test, but recorded pid {recorded_pid} and all of its \
         descendants share the test namespace {self_mnt_ns:?} (bwrap isolation inactive)"
    );
}

// ============================================================================
// LINUX-ONLY: Native Landlock jailer integration tests
// ============================================================================

#[cfg(target_os = "linux")]
mod native_linux_jailer_tests {
    use super::*;
    use boxlite::BoxCommand;
    use boxlite::runtime::options::{PortProtocol, PortSpec, VolumeSpec};
    use std::io::ErrorKind;
    use std::time::{Duration, Instant};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::{TcpListener, TcpStream};

    const ZERO_CAPS: &str = "0000000000000000";
    const CAP_SETPCAP_BIT: u64 = 1u64 << 8;

    fn native_options(network_enabled: bool) -> BoxOptions {
        let mut advanced = AdvancedBoxOptions::default();
        advanced.security = SecurityOptions {
            jailer_enabled: true,
            seccomp_enabled: true,
            network_enabled,
            ..SecurityOptions::default()
        };
        let network = if network_enabled {
            NetworkSpec::Enabled {
                allow_net: Vec::new(),
            }
        } else {
            NetworkSpec::Disabled
        };
        BoxOptions {
            advanced,
            network,
            ..common::alpine_opts()
        }
    }

    fn read_shim_pid(home_dir: &std::path::Path, box_id: &str) -> u32 {
        let pid_file = home_dir.join("boxes").join(box_id).join("shim.pid");
        boxlite::util::PidFileReader::at(&pid_file)
            .read()
            .map(|r| r.pid)
            .expect("Should read shim PID file")
    }

    fn parse_status_field<'a>(status: &'a str, key: &str) -> &'a str {
        status
            .lines()
            .find_map(|line| line.strip_prefix(key).map(str::trim))
            .unwrap_or_else(|| panic!("missing {key} in /proc status:\n{status}"))
    }

    fn parse_seccomp_filters(status: &str) -> u32 {
        status
            .lines()
            .find_map(|line| {
                line.strip_prefix("Seccomp_filters:")
                    .map(|val| val.trim().parse::<u32>().expect("parse Seccomp_filters"))
            })
            .unwrap_or(0)
    }

    fn parent_seccomp_filters() -> u32 {
        let self_status = fs::read_to_string("/proc/self/status").expect("read /proc/self/status");
        parse_seccomp_filters(&self_status)
    }

    async fn assert_native_start_fails_closed(jh: JailerHome, options: BoxOptions) {
        let t = BoxTestBase::with_home(jh.home, options).await;
        let err =
            t.bx.start()
                .await
                .expect_err("BOXLITE_LINUX_SANDBOX=native must fail closed when ABI < 6");
        let msg = err.to_string();
        assert!(
            msg.to_lowercase().contains("landlock") || msg.to_lowercase().contains("abi"),
            "expected Landlock ABI error on unsupported host, got: {msg}"
        );
    }

    fn assert_all_threads_tsync_seccomp(pid: u32, parent_filters: u32) {
        let task_dir = format!("/proc/{pid}/task");
        let entries = fs::read_dir(&task_dir).expect("read shim /proc/<pid>/task");
        let mut checked_threads = 0usize;
        for entry in entries {
            let entry = entry.expect("read /proc/<pid>/task entry");
            let tid = entry.file_name().to_string_lossy().into_owned();
            let status_path = entry.path().join("status");
            let status = match fs::read_to_string(&status_path) {
                Ok(s) => s,
                Err(err) if err.kind() == ErrorKind::NotFound => continue,
                Err(err) => panic!("read {status_path:?}: {err}"),
            };
            assert_eq!(
                parse_status_field(&status, "Seccomp:"),
                "2",
                "thread {tid} of shim {pid} must run in SECCOMP_MODE_FILTER"
            );
            let filters = parse_seccomp_filters(&status);
            assert!(
                filters > parent_filters,
                "thread {tid} of shim {pid} must inherit newly installed TSYNC filter \
                 (thread_filters={filters}, parent_filters={parent_filters})"
            );
            checked_threads += 1;
        }
        assert!(
            checked_threads > 1,
            "expected multi-threaded shim (gvproxy/logging/VMM) to prove TSYNC, saw {checked_threads}"
        );
    }

    fn assert_native_shim_isolation(pid: u32, parent_filters: u32, check_dumpable: bool) {
        let comm = fs::read_to_string(format!("/proc/{pid}/comm"))
            .expect("read shim /proc/<pid>/comm")
            .trim()
            .to_owned();
        assert_ne!(
            comm, "bwrap",
            "native backend must spawn shim directly instead of bwrap (pid={pid})"
        );
        assert!(
            matches!(comm.as_str(), "boxlite-shim" | "libkrun VM"),
            "unexpected native shim comm={comm:?} (pid={pid})"
        );

        let status = fs::read_to_string(format!("/proc/{pid}/status"))
            .expect("read shim /proc/<pid>/status");
        assert_eq!(parse_status_field(&status, "NoNewPrivs:"), "1");
        assert_eq!(parse_status_field(&status, "Seccomp:"), "2");
        let filters = parse_seccomp_filters(&status);
        assert!(
            filters > parent_filters,
            "expected shim Seccomp_filters ({filters}) > parent Seccomp_filters ({parent_filters})"
        );

        assert_eq!(parse_status_field(&status, "CapEff:"), ZERO_CAPS);
        assert_eq!(parse_status_field(&status, "CapPrm:"), ZERO_CAPS);
        assert_eq!(parse_status_field(&status, "CapInh:"), ZERO_CAPS);
        assert_eq!(parse_status_field(&status, "CapAmb:"), ZERO_CAPS);

        let self_status = fs::read_to_string("/proc/self/status").expect("read /proc/self/status");
        let self_cap_eff = u64::from_str_radix(parse_status_field(&self_status, "CapEff:"), 16)
            .expect("parse self CapEff");
        if (self_cap_eff & CAP_SETPCAP_BIT) != 0 {
            assert_eq!(
                parse_status_field(&status, "CapBnd:"),
                ZERO_CAPS,
                "CapBnd must be cleared when parent holds CAP_SETPCAP"
            );
        }

        if check_dumpable {
            let environ_path = format!("/proc/{pid}/environ");
            let meta = fs::metadata(&environ_path).expect("stat shim /proc/<pid>/environ");
            assert_eq!(
                meta.uid(),
                0,
                "PR_SET_DUMPABLE(0) must mark /proc/<pid>/environ owned by uid 0"
            );
            assert_eq!(
                meta.gid(),
                0,
                "PR_SET_DUMPABLE(0) must mark /proc/<pid>/environ owned by gid 0"
            );
            // SAFETY: geteuid takes no arguments and has no preconditions.
            if unsafe { libc::geteuid() } != 0 {
                let err = fs::File::open(&environ_path)
                    .expect_err("non-root must not read /proc/<pid>/environ when dumpable=0");
                assert_eq!(
                    err.kind(),
                    ErrorKind::PermissionDenied,
                    "expected EACCES reading /proc/<pid>/environ, got {err}"
                );
            }
        }
    }

    async fn read_tcp_line_with_retry(port: u16, expected: &str, timeout: Duration) -> String {
        let deadline = Instant::now() + timeout;
        loop {
            let last_err = match tokio::time::timeout(Duration::from_secs(2), async {
                let mut stream = TcpStream::connect(("127.0.0.1", port)).await?;
                let mut buf = Vec::new();
                stream.read_to_end(&mut buf).await?;
                Ok::<_, std::io::Error>(String::from_utf8_lossy(&buf).trim().to_string())
            })
            .await
            {
                Ok(Ok(reply)) if reply == expected => return reply,
                Ok(Ok(reply)) => format!("unexpected reply: {reply:?}"),
                Ok(Err(err)) => err.to_string(),
                Err(_) => "timed out reading TCP reply".to_string(),
            };
            assert!(
                Instant::now() < deadline,
                "TCP forward on 127.0.0.1:{port} did not return {expected:?}: {last_err}"
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    #[tokio::test]
    async fn test_native_linux_jailer_invalid_backend_fails_closed() {
        let (jh, _env_guard) = LinuxSandboxEnvGuard::with_jailer_home("invalid_backend").await;
        let t = BoxTestBase::with_home(jh.home, native_options(false)).await;
        let err =
            t.bx.start()
                .await
                .expect_err("invalid BOXLITE_LINUX_SANDBOX must fail closed");
        let msg = err.to_string();
        assert!(
            msg.contains("BOXLITE_LINUX_SANDBOX") || msg.contains("invalid_backend"),
            "unexpected error for invalid backend: {msg}"
        );
    }

    #[tokio::test]
    async fn test_native_linux_jailer_net_on_seccomp_caps_and_dumpable() {
        let (jh, _env_guard) = LinuxSandboxEnvGuard::with_jailer_home("native").await;
        if !boxlite::jailer::landlock::is_native_landlock_supported() {
            assert_native_start_fails_closed(jh, native_options(true)).await;
            return;
        }
        let parent_filters = parent_seccomp_filters();

        // Local host TCP echo server reachable from the guest via gvproxy gateway
        // (192.168.127.254), avoiding any external internet dependency.
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind ephemeral host listener");
        let host_port = listener.local_addr().expect("listener local addr").port();
        let echo_task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let (reader, mut writer) = stream.into_split();
                    let mut line = String::new();
                    let mut reader = BufReader::new(reader);
                    if reader.read_line(&mut line).await.is_ok() {
                        let reply = format!("host-ack:{}\n", line.trim());
                        let _ = writer.write_all(reply.as_bytes()).await;
                        let _ = writer.flush().await;
                        let _ = writer.shutdown().await;
                    }
                });
            }
        });

        let mut options = native_options(true);
        options.ports = vec![PortSpec {
            host_port: None,
            guest_port: 18080,
            protocol: PortProtocol::Tcp,
            host_ip: Some("127.0.0.1".to_string()),
        }];

        let t = BoxTestBase::with_home(jh.home, options).await;
        t.bx.start().await.unwrap();

        let _keepalive = t.bx.exec(BoxCommand::new("sleep").arg("30")).await.unwrap();
        let pid = read_shim_pid(t.home_dir(), t.bx.id().as_str());
        assert_native_shim_isolation(pid, parent_filters, true);
        assert_all_threads_tsync_seccomp(pid, parent_filters);

        let ifconfig = t.exec_stdout("ip", &["link", "show", "eth0"]).await;
        assert!(
            ifconfig.contains("eth0"),
            "expected guest eth0 interface, got: {ifconfig}"
        );

        let _ = t
            .exec_stdout(
                "sh",
                &[
                    "-c",
                    "sh -c 'while true; do (printf \"guest-ok:native\\n\"; sleep 0.2) | nc -l -p 18080 >/dev/null 2>&1; done' </dev/null >/dev/null 2>&1 &",
                ],
            )
            .await;

        let info = t.bx.info().await.expect("get box info");
        let ports = info
            .network
            .as_ref()
            .and_then(|n| n.published_ports.as_deref())
            .expect("published_ports must be present");
        assert_eq!(ports.len(), 1, "expected 1 published port, got {ports:?}");
        let published_port = ports[0].host_port;

        assert_eq!(
            read_tcp_line_with_retry(published_port, "guest-ok:native", Duration::from_secs(10))
                .await,
            "guest-ok:native"
        );

        let guest_to_host = t
            .exec_stdout(
                "sh",
                &[
                    "-c",
                    &format!(
                        "(printf 'hello-native\\n'; sleep 0.5) | nc -w 5 192.168.127.254 {host_port}"
                    ),
                ],
            )
            .await;
        assert!(
            guest_to_host.contains("host-ack:hello-native"),
            "expected guest->host echo via gvproxy, got: {guest_to_host:?}"
        );

        drop(_keepalive);
        echo_task.abort();
        t.bx.stop().await.unwrap();
    }

    #[tokio::test]
    async fn test_native_linux_jailer_net_off_and_volume_mount() {
        let (jh, _env_guard) = LinuxSandboxEnvGuard::with_jailer_home("native").await;
        if !boxlite::jailer::landlock::is_native_landlock_supported() {
            assert_native_start_fails_closed(jh, native_options(false)).await;
            return;
        }
        let parent_filters = parent_seccomp_filters();

        let vol_dir = jh.home.path.join("vol");
        fs::create_dir_all(&vol_dir).expect("create test volume dir");
        fs::write(vol_dir.join("seed.txt"), b"from-host").expect("write seed file");

        let mut options = native_options(false);
        options.volumes = vec![VolumeSpec::bind_mount(
            vol_dir.to_str().expect("volume path UTF-8"),
            "/mnt/data",
        )];

        let t = BoxTestBase::with_home(jh.home, options).await;
        t.bx.start().await.unwrap();

        let _keepalive = t.bx.exec(BoxCommand::new("sleep").arg("30")).await.unwrap();
        let pid = read_shim_pid(t.home_dir(), t.bx.id().as_str());
        assert_native_shim_isolation(pid, parent_filters, false);

        let seed = t.exec_stdout("cat", &["/mnt/data/seed.txt"]).await;
        assert_eq!(seed.trim(), "from-host");

        let _ = t
            .exec_stdout("sh", &["-c", "printf 'from-guest' > /mnt/data/written.txt"])
            .await;
        let host_read = fs::read_to_string(vol_dir.join("written.txt"))
            .expect("host should read file written by guest");
        assert_eq!(host_read, "from-guest");

        drop(_keepalive);
        t.bx.stop().await.unwrap();
    }

    #[tokio::test]
    async fn test_native_linux_jailer_detach_starts_and_stops() {
        let (jh, _env_guard) = LinuxSandboxEnvGuard::with_jailer_home("native").await;

        let mut options = native_options(false);
        options.detach = true;

        if !boxlite::jailer::landlock::is_native_landlock_supported() {
            assert_native_start_fails_closed(jh, options).await;
            return;
        }
        let parent_filters = parent_seccomp_filters();

        let t = BoxTestBase::with_home(jh.home, options).await;
        t.bx.start().await.unwrap();

        let out = t.exec_stdout("echo", &["native-detach-ok"]).await;
        assert!(out.contains("native-detach-ok"));

        let pid = read_shim_pid(t.home_dir(), t.bx.id().as_str());
        assert_native_shim_isolation(pid, parent_filters, true);

        t.bx.stop().await.unwrap();
    }
}
