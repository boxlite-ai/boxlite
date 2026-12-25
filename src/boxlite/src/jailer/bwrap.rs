//! Bubblewrap (bwrap) command builder for Linux isolation.
//!
//! This module builds the `bwrap` command with appropriate arguments
//! for sandboxing the boxlite-shim process.
//!
//! ## Bwrap Discovery
//!
//! BoxLite looks for bwrap in this order:
//! 1. **System bwrap** - Allows users to use their own version (in PATH)
//! 2. **Bundled bwrap** - Falls back to the version built from bubblewrap-sys
//!
//! ## What Bubblewrap Provides
//!
//! - Namespace isolation (mount, pid, user, ipc, uts)
//! - pivot_root / chroot filesystem isolation
//! - Environment sanitization (--clearenv)
//! - Seccomp filter application (we provide the BPF)
//! - PR_SET_NO_NEW_PRIVS
//! - Die-with-parent behavior
//!
//! ## What We Add Outside Bubblewrap
//!
//! - Cgroups v2 setup (before spawn)
//! - Seccomp BPF filter generation (before spawn)
//! - FD cleanup (inside shim, bwrap leaks some FDs)
//! - rlimits (inside shim)

// Allow dead_code on non-Linux platforms where bwrap is not available
#![allow(dead_code)]

use crate::runtime::advanced_options::SecurityOptions;
use crate::runtime::layout::FilesystemLayout;
use crate::util::{HostDiagnostic, find_binary};
use std::io::Read;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Child, ChildStderr, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Cached path to the bwrap binary (system or bundled).
///
/// This is initialized once on first access and cached for the process lifetime.
static BWRAP_PATH: OnceLock<Option<PathBuf>> = OnceLock::new();

/// Get the path to the bwrap binary.
///
/// Search order:
/// 1. System bwrap (in PATH) - allows users to override with their own version
/// 2. Bundled bwrap (from bubblewrap-sys) - fallback for SDK distribution
///
/// Returns `None` if neither is available.
fn get_bwrap_path() -> Option<&'static PathBuf> {
    BWRAP_PATH
        .get_or_init(|| {
            // 1. Try system bwrap first (allows user override)
            if let Ok(output) = Command::new("bwrap").arg("--version").output()
                && output.status.success()
            {
                tracing::debug!("Using system bwrap from PATH");
                return Some(PathBuf::from("bwrap"));
            }

            // 2. Try bundled bwrap (from bubblewrap-sys)
            match find_binary("bwrap") {
                Ok(bundled_path) if bundled_path.exists() => {
                    tracing::debug!(
                        path = %bundled_path.display(),
                        "Using bundled bwrap"
                    );
                    Some(bundled_path)
                }
                Ok(bundled_path) => {
                    tracing::warn!(
                        path = %bundled_path.display(),
                        "Bundled bwrap path found but file does not exist"
                    );
                    None
                }
                Err(e) => {
                    tracing::debug!(
                        error = %e,
                        "Bundled bwrap not found"
                    );
                    None
                }
            }
        })
        .as_ref()
}

/// Check if bubblewrap (bwrap) is available (system or bundled).
pub fn is_available() -> bool {
    get_bwrap_path().is_some()
}

static USERNS_VERIFIED: AtomicBool = AtomicBool::new(false);
static USERNS_PROBE_LOCK: Mutex<()> = Mutex::new(());

const USERNS_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const USERNS_PROBE_INITIAL_POLL_INTERVAL: Duration = Duration::from_millis(1);
const USERNS_PROBE_MAX_POLL_INTERVAL: Duration = Duration::from_millis(20);
const USERNS_PROBE_STDERR_LIMIT: usize = 64 * 1024;
const USERNS_PROBE_DRAIN_BATCH_BYTES: usize = 64 * 1024;
const USERNS_PROBE_STDERR_GRACE: Duration = Duration::from_millis(50);

/// Probe whether bwrap can create user namespaces, caching only success.
///
/// Performs two checks:
/// 1. **Chrome-style raw probe** — `clone(CLONE_NEWUSER)` for kernel-level
///    diagnosis (captures errno: EPERM, EUSERS, EINVAL, ENOSPC)
/// 2. **bwrap probe** — `bwrap --unshare-user` to test actual bwrap capability
///    (handles AppArmor per-binary profiles where bwrap may work even if
///    our process's clone fails)
///
/// If the bwrap probe fails, returns an error with targeted diagnostic
/// guidance combining Chrome errno + sysctl detection.
///
/// Returns `Ok(())` if working, `Err` with diagnostic guidance.
pub(crate) fn can_create_user_namespace() -> Result<(), HostDiagnostic> {
    verify_user_namespace(&USERNS_VERIFIED, &USERNS_PROBE_LOCK, probe_user_namespace)
}

fn verify_user_namespace(
    verified: &AtomicBool,
    probe_lock: &Mutex<()>,
    probe: impl FnOnce() -> Result<(), HostDiagnostic>,
) -> Result<(), HostDiagnostic> {
    if verified.load(Ordering::Acquire) {
        return Ok(());
    }

    let _guard = probe_lock.lock().unwrap_or_else(|e| e.into_inner());
    if verified.load(Ordering::Acquire) {
        return Ok(());
    }

    probe()?;
    verified.store(true, Ordering::Release);
    Ok(())
}

fn probe_user_namespace() -> Result<(), HostDiagnostic> {
    let bwrap_path = match get_bwrap_path() {
        Some(p) => p,
        None => {
            return Err(HostDiagnostic::new(
                "The sandbox could not be initialized on this host.",
                "bwrap binary not found (neither system nor bundled)",
            ));
        }
    };

    // Chrome-style raw probe for kernel-level diagnosis.
    // This may fail on AppArmor systems even when system bwrap works
    // (bwrap has its own AppArmor profile with userns permission).
    let clone_errno = match super::credentials::can_create_process_in_new_user_ns() {
        Ok(()) => None,
        Err(errno) => {
            tracing::debug!(
                errno = errno,
                "clone(CLONE_NEWUSER) failed — will still try bwrap (may have AppArmor profile)"
            );
            Some(errno)
        }
    };

    // Probe the selected bwrap binary with a bounded wait so a hung child
    // cannot hold USERNS_PROBE_LOCK indefinitely.
    let mut cmd = Command::new(bwrap_path);
    cmd.args(["--unshare-user", "--ro-bind", "/", "/", "--", "true"]);
    probe_bwrap_command(cmd, bwrap_path, clone_errno, USERNS_PROBE_TIMEOUT)
}

enum ProbeOutput {
    Exited { status: ExitStatus, stderr: String },
    TimedOut,
}

fn set_nonblocking(fd: RawFd) -> std::io::Result<()> {
    // SAFETY: fd is an open pipe descriptor owned by ChildStderr.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: enabling O_NONBLOCK on our owned pipe read end is safe.
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

enum DrainStatus {
    WouldBlock,
    BudgetReached,
    Eof,
}

/// Drain up to `USERNS_PROBE_DRAIN_BATCH_BYTES` from a non-blocking stderr pipe.
///
/// Captures up to `USERNS_PROBE_STDERR_LIMIT` bytes while discarding excess
/// output so finite large writes never deadlock. Bounding each call ensures
/// callers always return to check their timeout deadline even under continuous
/// stderr output.
fn drain_stderr_nonblocking(stderr: &mut ChildStderr, captured: &mut Vec<u8>) -> DrainStatus {
    let mut buf = [0u8; 4096];
    let mut drained = 0usize;
    while drained < USERNS_PROBE_DRAIN_BATCH_BYTES {
        match stderr.read(&mut buf) {
            Ok(0) => return DrainStatus::Eof,
            Ok(n) => {
                drained += n;
                let remaining = USERNS_PROBE_STDERR_LIMIT.saturating_sub(captured.len());
                if remaining > 0 {
                    captured.extend_from_slice(&buf[..n.min(remaining)]);
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                return DrainStatus::WouldBlock;
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return DrainStatus::Eof,
        }
    }
    DrainStatus::BudgetReached
}

fn poll_stderr(fd: RawFd, wait: Duration) {
    let timeout_ms = i32::try_from(wait.as_millis()).unwrap_or(i32::MAX).max(1);
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: pfd references a valid pollfd with an open pipe read descriptor.
    let _ = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
}

fn drain_stderr_until(stderr: &mut Option<ChildStderr>, captured: &mut Vec<u8>, deadline: Instant) {
    while let Some(pipe) = stderr.as_mut() {
        match drain_stderr_nonblocking(pipe, captured) {
            DrainStatus::Eof => {
                *stderr = None;
                break;
            }
            DrainStatus::BudgetReached => {
                if Instant::now() >= deadline {
                    break;
                }
            }
            DrainStatus::WouldBlock => {
                let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                    break;
                };
                if remaining.is_zero() {
                    break;
                }
                poll_stderr(pipe.as_raw_fd(), remaining);
            }
        }
    }
}

fn kill_process_group_and_reap(child: &mut Child) {
    if let Ok(pgid) = i32::try_from(child.id())
        && pgid > 0
    {
        // SAFETY: child was spawned with process_group(0), so pgid == child.id()
        // is the probe's dedicated process group (never 0 or -1).
        let ret = unsafe { libc::killpg(pgid, libc::SIGKILL) };
        if ret != 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() != Some(libc::ESRCH) {
                tracing::warn!(
                    pgid = pgid,
                    error = %err,
                    "Failed to kill timed-out bwrap probe process group"
                );
            }
        }
    }
    if let Err(err) = child.kill()
        && err.kind() != std::io::ErrorKind::InvalidInput
    {
        tracing::warn!(error = %err, "Failed to kill timed-out bwrap probe child");
    }
    if let Err(err) = child.wait() {
        tracing::warn!(error = %err, "Failed to reap timed-out bwrap probe child");
    }
}

fn run_probe_command(mut cmd: Command, timeout: Duration) -> std::io::Result<ProbeOutput> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()?;
    let mut stderr = child.stderr.take();
    if let Some(pipe) = stderr.as_ref()
        && let Err(err) = set_nonblocking(pipe.as_raw_fd())
    {
        kill_process_group_and_reap(&mut child);
        return Err(err);
    }

    let mut captured_stderr = Vec::new();
    let deadline = Instant::now() + timeout;
    let mut poll_interval = USERNS_PROBE_INITIAL_POLL_INTERVAL;

    loop {
        let mut hit_drain_budget = false;
        if let Some(pipe) = stderr.as_mut() {
            match drain_stderr_nonblocking(pipe, &mut captured_stderr) {
                DrainStatus::Eof => stderr = None,
                DrainStatus::BudgetReached => hit_drain_budget = true,
                DrainStatus::WouldBlock => {}
            }
        }

        match child.try_wait() {
            Ok(Some(status)) => {
                let stderr_text = if status.success() {
                    String::new()
                } else {
                    drain_stderr_until(
                        &mut stderr,
                        &mut captured_stderr,
                        Instant::now() + USERNS_PROBE_STDERR_GRACE,
                    );
                    String::from_utf8_lossy(&captured_stderr).trim().to_string()
                };
                return Ok(ProbeOutput::Exited {
                    status,
                    stderr: stderr_text,
                });
            }
            Ok(None) => {
                let now = Instant::now();
                if now >= deadline {
                    kill_process_group_and_reap(&mut child);
                    return Ok(ProbeOutput::TimedOut);
                }
                if hit_drain_budget {
                    continue;
                }
                let wait = (deadline - now).min(poll_interval);
                if let Some(pipe) = stderr.as_ref() {
                    poll_stderr(pipe.as_raw_fd(), wait);
                } else {
                    std::thread::sleep(wait);
                }
                poll_interval = (poll_interval * 2).min(USERNS_PROBE_MAX_POLL_INTERVAL);
            }
            Err(err) => {
                kill_process_group_and_reap(&mut child);
                return Err(err);
            }
        }
    }
}

fn probe_bwrap_command(
    cmd: Command,
    bwrap_path: &Path,
    clone_errno: Option<i32>,
    timeout: Duration,
) -> Result<(), HostDiagnostic> {
    match run_probe_command(cmd, timeout) {
        Ok(ProbeOutput::Exited { status, .. }) if status.success() => Ok(()),
        Ok(ProbeOutput::Exited { stderr, .. }) => {
            let bwrap_source = if is_system_bwrap(bwrap_path) {
                "system"
            } else {
                "bundled"
            };
            Err(build_diagnostic(
                clone_errno,
                bwrap_source,
                bwrap_path,
                &stderr,
            ))
        }
        Ok(ProbeOutput::TimedOut) => {
            let bwrap_source = if is_system_bwrap(bwrap_path) {
                "system"
            } else {
                "bundled"
            };
            Err(HostDiagnostic::new(
                "The sandbox could not be initialized on this host.",
                format!(
                    "bwrap --unshare-user probe timed out after {}ms ({} bwrap at {}); child killed",
                    timeout.as_millis(),
                    bwrap_source,
                    bwrap_path.display(),
                ),
            ))
        }
        Err(e) => Err(HostDiagnostic::new(
            "The sandbox could not be initialized on this host.",
            format!("failed to run bwrap: {}", e),
        )),
    }
}

/// Check if the bwrap path is the system binary (in PATH, not an absolute path).
fn is_system_bwrap(path: &Path) -> bool {
    path == Path::new("bwrap")
}

/// Build diagnostic error combining Chrome errno + sysctl detection + fix guidance.
///
/// Reads sysctl files to detect the specific restriction and provides
/// targeted fix commands for each scenario.
fn build_diagnostic(
    clone_errno: Option<i32>,
    bwrap_source: &str,
    bwrap_path: &Path,
    bwrap_stderr: &str,
) -> HostDiagnostic {
    let mut msg = format!(
        "bwrap --unshare-user failed ({} bwrap at {})",
        bwrap_source,
        bwrap_path.display()
    );

    if !bwrap_stderr.is_empty() {
        msg.push_str(&format!("\nbwrap stderr: {}", bwrap_stderr));
    }

    // Chrome errno diagnosis
    if let Some(errno) = clone_errno {
        msg.push_str(&format!(
            "\nclone(CLONE_NEWUSER) errno: {} ({})",
            errno,
            std::io::Error::from_raw_os_error(errno)
        ));
    }

    // Sysctl detection for targeted fix
    if read_sysctl("kernel/apparmor_restrict_unprivileged_userns").as_deref() == Some("1") {
        msg.push_str(
            "\n\nCause: AppArmor restricts user namespaces \
             (kernel.apparmor_restrict_unprivileged_userns=1).",
        );
        if bwrap_source == "bundled" {
            match boxlite_apparmor_dir()
                .and_then(|dir| super::apparmor::write_bwrap_profile(bwrap_path, &dir))
            {
                Ok(profile_path) => {
                    msg.push_str(&format!(
                        "\nBundled bwrap has no AppArmor profile.\n\
                         BoxLite generated one at: {}\n\n\
                         Fix (one command):\n  \
                           sudo apparmor_parser -r {}\n\n\
                         Alternative: Install system bubblewrap:\n  \
                           sudo apt install bubblewrap",
                        profile_path.display(),
                        profile_path.display()
                    ));
                }
                Err(e) => {
                    tracing::warn!(error = %e, "Failed to generate AppArmor profile");
                    msg.push_str("\nBundled bwrap has no AppArmor profile.");
                    msg.push_str("\n\nFix (recommended): Install system bubblewrap:");
                    msg.push_str("\n  sudo apt install bubblewrap");
                }
            }
        } else {
            msg.push_str("\nSystem bwrap needs an AppArmor profile with 'userns' permission.");
            msg.push_str("\n\nFix (recommended): Install/reinstall bubblewrap:");
            msg.push_str("\n  sudo apt install --reinstall bubblewrap");
        }
        msg.push_str(
            "\n\nFix (quick, less secure): \
             sudo sysctl -w kernel.apparmor_restrict_unprivileged_userns=0",
        );
    } else if read_sysctl("kernel/unprivileged_userns_clone").as_deref() == Some("0") {
        msg.push_str(
            "\n\nCause: Unprivileged user namespaces disabled \
             (kernel.unprivileged_userns_clone=0).",
        );
        msg.push_str("\n\nFix: sudo sysctl -w kernel.unprivileged_userns_clone=1");
        msg.push_str(
            "\n  # Persist: echo 'kernel.unprivileged_userns_clone=1' \
             | sudo tee /etc/sysctl.d/99-boxlite-userns.conf",
        );
    } else if read_sysctl("user/max_user_namespaces").as_deref() == Some("0") {
        msg.push_str(
            "\n\nCause: Max user namespaces set to zero \
             (user.max_user_namespaces=0).",
        );
        msg.push_str("\n\nFix: sudo sysctl -w user.max_user_namespaces=15000");
        msg.push_str(
            "\n  # Persist: echo 'user.max_user_namespaces=15000' \
             | sudo tee /etc/sysctl.d/99-boxlite-userns.conf",
        );
    } else {
        msg.push_str("\n\nCause: Unknown restriction.");
        msg.push_str("\n  Check: dmesg | grep -i 'apparmor\\|selinux\\|userns'");
        msg.push_str("\n  See: https://boxlite.dev/docs/faq#sandbox-userns");
    }

    HostDiagnostic::new("The sandbox could not be initialized on this host.", msg)
}

/// Compute the AppArmor profile directory (`~/.boxlite/apparmor/`).
///
/// Uses `BOXLITE_HOME` env var if set, otherwise falls back to `$HOME/.boxlite`.
fn boxlite_apparmor_dir() -> Result<PathBuf, String> {
    let home = std::env::var(crate::runtime::constants::envs::BOXLITE_HOME)
        .map(PathBuf::from)
        .or_else(|_| {
            dirs::home_dir()
                .map(|h| h.join(crate::runtime::layout::dirs::BOXLITE_DIR))
                .ok_or_else(|| "cannot determine home directory".to_string())
        })?;
    Ok(home.join("apparmor"))
}

/// Read a sysctl value from /proc/sys/.
///
/// Returns `None` if the file doesn't exist or can't be read (e.g., on macOS).
fn read_sysctl(name: &str) -> Option<String> {
    std::fs::read_to_string(format!("/proc/sys/{}", name))
        .ok()
        .map(|s| s.trim().to_string())
}

/// Get the bwrap version string.
#[allow(dead_code)]
pub fn version() -> Option<String> {
    let bwrap_path = get_bwrap_path()?;
    Command::new(bwrap_path)
        .arg("--version")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
}

/// Read-only system directories or their usrmerge aliases.
#[derive(Debug)]
enum SystemDir {
    Bind(PathBuf),
    UsrAlias { path: PathBuf, target: PathBuf },
}

static SYSTEM_DIRS: OnceLock<Vec<SystemDir>> = OnceLock::new();

fn inspect_system_dirs(root: &Path) -> Vec<SystemDir> {
    let usr = root.join("usr");
    let usr_is_dir = std::fs::symlink_metadata(&usr).is_ok_and(|m| m.is_dir());
    ["usr", "lib", "lib64", "bin", "sbin"]
        .into_iter()
        .filter_map(|name| {
            let host_path = root.join(name);
            let path = Path::new("/").join(name);
            if name != "usr"
                && usr_is_dir
                && std::fs::symlink_metadata(&host_path).is_ok_and(|m| m.is_symlink())
                && let Ok(target) = std::fs::read_link(&host_path)
                && target.to_str().is_some()
                && let relative = target.strip_prefix("/").unwrap_or(&target)
                && relative.starts_with("usr")
                && relative
                    .components()
                    .all(|part| matches!(part, Component::Normal(_)))
                && let Ok(resolved) = root.join(relative).canonicalize()
                && resolved == root.join(relative)
                && resolved.is_dir()
            {
                return Some(SystemDir::UsrAlias { path, target });
            }
            host_path.exists().then_some(SystemDir::Bind(path))
        })
        .collect()
}

/// Resolve the deepest existing ancestor of `dest` through symlinks and
/// re-append any non-existent suffix, returning `None` on dangling symlinks or
/// non-`NotFound` metadata errors.
fn resolve_destination(dest: &Path) -> Option<PathBuf> {
    let dest: PathBuf = dest.components().collect();
    match dest.canonicalize() {
        Ok(canonical) => return Some(canonical),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // `canonicalize` returns `NotFound` for dangling symlinks too.
            match std::fs::symlink_metadata(&dest) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                _ => return None,
            }
        }
        Err(_) => return None,
    }

    for ancestor in dest.ancestors().skip(1) {
        match std::fs::symlink_metadata(ancestor) {
            Ok(_) => {
                let canonical = ancestor.canonicalize().ok()?;
                let suffix = dest.strip_prefix(ancestor).ok()?;
                return Some(if suffix.as_os_str().is_empty() {
                    canonical
                } else {
                    canonical.join(suffix)
                });
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return None,
        }
    }
    None
}

/// Builder for constructing bwrap command arguments.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct BwrapCommand {
    args: Vec<String>,
    env_vars: Vec<(String, String)>,
}

impl BwrapCommand {
    /// Create a new bwrap command builder with default isolation settings.
    pub fn new() -> Self {
        Self {
            args: Vec::with_capacity(64),
            env_vars: Vec::new(),
        }
    }

    // ─────────────────────────────────────────────────────────────────────
    // Namespace isolation (C-BUILDER: Non-consuming pattern)
    // ─────────────────────────────────────────────────────────────────────

    /// Add default namespace isolation (all namespaces except network).
    ///
    /// We keep network namespace shared because gvproxy needs host networking.
    ///
    /// Note: Mount namespace is implicitly unshared when using bind mounts.
    /// bwrap does not have an explicit --unshare-mount option.
    pub fn with_default_namespaces(&mut self) -> &mut Self {
        // Isolate these namespaces
        // Note: Mount namespace is implicitly unshared when bind mounts are used
        self.args.push("--unshare-user".to_string());
        self.args.push("--unshare-pid".to_string());
        self.args.push("--unshare-ipc".to_string());
        self.args.push("--unshare-uts".to_string());
        // NOTE: We do NOT unshare network - gvproxy needs host networking
        // self.args.push("--unshare-net".to_string());
        self
    }

    /// Enable die-with-parent behavior (shim dies when parent dies).
    pub fn with_die_with_parent(&mut self) -> &mut Self {
        self.args.push("--die-with-parent".to_string());
        self
    }

    /// Add a new session to prevent terminal injection attacks.
    pub fn with_new_session(&mut self) -> &mut Self {
        self.args.push("--new-session".to_string());
        self
    }

    // ─────────────────────────────────────────────────────────────────────
    // Bind mounts
    // ─────────────────────────────────────────────────────────────────────

    /// Recreate an alias within the sandbox without adding a mount.
    pub fn symlink(&mut self, target: &Path, path: &Path) -> &mut Self {
        self.args.push("--symlink".into());
        self.args.push(target.to_string_lossy().into_owned());
        self.args.push(path.to_string_lossy().into_owned());
        self
    }

    pub(crate) fn with_system_dirs(&mut self, extra_destinations: &[&Path]) -> &mut Self {
        let dirs = SYSTEM_DIRS.get_or_init(|| inspect_system_dirs(Path::new("/")));
        let entries: Vec<(&Path, Option<&Path>)> =
            extra_destinations.iter().map(|&d| (d, None)).collect();
        self.add_system_dirs(dirs, &entries)
    }

    pub(crate) fn with_system_dirs_resolved(
        &mut self,
        extra_destinations: &[(&Path, Option<&Path>)],
    ) -> &mut Self {
        let dirs = SYSTEM_DIRS.get_or_init(|| inspect_system_dirs(Path::new("/")));
        self.add_system_dirs(dirs, extra_destinations)
    }

    fn add_system_dirs(
        &mut self,
        dirs: &[SystemDir],
        extra_destinations: &[(&Path, Option<&Path>)],
    ) -> &mut Self {
        if !dirs.iter().any(|d| matches!(d, SystemDir::UsrAlias { .. })) {
            for dir in dirs {
                if let SystemDir::Bind(path) = dir {
                    self.ro_bind(path, path);
                }
            }
            return self;
        }

        let mut resolved_destinations: std::collections::HashMap<
            &Path,
            Option<std::borrow::Cow<'_, Path>>,
        > = std::collections::HashMap::with_capacity(extra_destinations.len());
        for &(dest, pre_resolved) in extra_destinations {
            resolved_destinations.entry(dest).or_insert_with(|| {
                let valid = dest.is_absolute()
                    && !dest.components().any(|part| part == Component::ParentDir);
                if !valid {
                    None
                } else if let Some(canonical) = pre_resolved {
                    Some(std::borrow::Cow::Borrowed(canonical))
                } else {
                    resolve_destination(dest).map(std::borrow::Cow::Owned)
                }
            });
        }

        for dir in dirs {
            match dir {
                SystemDir::Bind(path) => self.ro_bind(path, path),
                SystemDir::UsrAlias { path, target } => {
                    let absolute_target = Path::new("/").join(target);
                    // An explicit mount on either side can change one view but not
                    // the other. Keep independent binds when that is possible.
                    let conflicts = resolved_destinations.iter().any(|(dest, resolved)| {
                        let Some(resolved) = resolved.as_deref() else {
                            return true;
                        };
                        [path.as_path(), &absolute_target].iter().any(|alias| {
                            dest.starts_with(alias)
                                || alias.starts_with(dest)
                                || resolved.starts_with(alias)
                                || alias.starts_with(resolved)
                        })
                    });
                    if conflicts {
                        self.ro_bind(path, path)
                    } else {
                        self.symlink(target, path)
                    }
                }
            };
        }
        self
    }

    /// Add read-only bind mount.
    pub fn ro_bind(&mut self, src: impl AsRef<Path>, dest: impl AsRef<Path>) -> &mut Self {
        self.args.push("--ro-bind".to_string());
        self.args.push(src.as_ref().to_string_lossy().to_string());
        self.args.push(dest.as_ref().to_string_lossy().to_string());
        self
    }

    /// Add read-only bind mount if source exists.
    pub fn ro_bind_if_exists(
        &mut self,
        src: impl AsRef<Path>,
        dest: impl AsRef<Path>,
    ) -> &mut Self {
        if src.as_ref().exists() {
            self.args.push("--ro-bind".to_string());
            self.args.push(src.as_ref().to_string_lossy().to_string());
            self.args.push(dest.as_ref().to_string_lossy().to_string());
        }
        self
    }

    /// Add read-write bind mount.
    pub fn bind(&mut self, src: impl AsRef<Path>, dest: impl AsRef<Path>) -> &mut Self {
        self.args.push("--bind".to_string());
        self.args.push(src.as_ref().to_string_lossy().to_string());
        self.args.push(dest.as_ref().to_string_lossy().to_string());
        self
    }

    /// Add device bind mount (for /dev/kvm, etc).
    pub fn dev_bind(&mut self, src: impl AsRef<Path>, dest: impl AsRef<Path>) -> &mut Self {
        self.args.push("--dev-bind".to_string());
        self.args.push(src.as_ref().to_string_lossy().to_string());
        self.args.push(dest.as_ref().to_string_lossy().to_string());
        self
    }

    /// Add device bind mount if source exists.
    pub fn dev_bind_if_exists(
        &mut self,
        src: impl AsRef<Path>,
        dest: impl AsRef<Path>,
    ) -> &mut Self {
        if src.as_ref().exists() {
            self.args.push("--dev-bind".to_string());
            self.args.push(src.as_ref().to_string_lossy().to_string());
            self.args.push(dest.as_ref().to_string_lossy().to_string());
        }
        self
    }

    // ─────────────────────────────────────────────────────────────────────
    // Special mounts
    // ─────────────────────────────────────────────────────────────────────

    /// Mount /dev with default devices.
    pub fn with_dev(&mut self) -> &mut Self {
        self.args.push("--dev".to_string());
        self.args.push("/dev".to_string());
        self
    }

    /// Mount /proc.
    pub fn with_proc(&mut self) -> &mut Self {
        self.args.push("--proc".to_string());
        self.args.push("/proc".to_string());
        self
    }

    /// Mount tmpfs at path.
    pub fn tmpfs(&mut self, path: impl AsRef<Path>) -> &mut Self {
        self.args.push("--tmpfs".to_string());
        self.args.push(path.as_ref().to_string_lossy().to_string());
        self
    }

    // ─────────────────────────────────────────────────────────────────────
    // Environment settings
    // ─────────────────────────────────────────────────────────────────────

    /// Clear all environment variables.
    pub fn with_clearenv(&mut self) -> &mut Self {
        self.args.push("--clearenv".to_string());
        self
    }

    /// Set an environment variable.
    pub fn setenv(&mut self, key: impl Into<String>, value: impl Into<String>) -> &mut Self {
        self.args.push("--setenv".to_string());
        self.args.push(key.into());
        self.args.push(value.into());
        self
    }

    // ─────────────────────────────────────────────────────────────────────
    // Security settings
    // ─────────────────────────────────────────────────────────────────────

    /// Add seccomp filter from file descriptor.
    ///
    /// The filter should be passed via fd 3 using process_stdio.
    pub fn with_seccomp_fd(&mut self, fd: i32) -> &mut Self {
        self.args.push("--seccomp".to_string());
        self.args.push(fd.to_string());
        self
    }

    /// Set the working directory inside the sandbox.
    pub fn chdir(&mut self, path: impl AsRef<Path>) -> &mut Self {
        self.args.push("--chdir".to_string());
        self.args.push(path.as_ref().to_string_lossy().to_string());
        self
    }

    // ─────────────────────────────────────────────────────────────────────
    // Build
    // ─────────────────────────────────────────────────────────────────────

    /// Build the command with the specified executable and arguments.
    ///
    /// Uses the discovered bwrap path (system or bundled).
    ///
    /// # Panics
    ///
    /// Panics if called when `is_available()` returns false. Always check
    /// availability before calling this method.
    pub fn build(&self, executable: impl AsRef<Path>, args: &[String]) -> Command {
        let bwrap_path = get_bwrap_path().expect(
            "BwrapCommand::build() called but bwrap is not available. Check is_available() first.",
        );

        let mut cmd = Command::new(bwrap_path);
        cmd.args(&self.args);
        cmd.arg("--");
        cmd.arg(executable.as_ref());
        cmd.args(args);
        cmd
    }

    /// Get the arguments as a vector (for testing/debugging).
    pub fn get_args(&self) -> &[String] {
        &self.args
    }
}

impl Default for BwrapCommand {
    fn default() -> Self {
        Self::new()
    }
}

/// Build a bwrap command for sandboxing boxlite-shim.
///
/// This sets up the standard isolation environment for the shim process.
///
/// ## Mount Strategy
///
/// The sandbox mounts:
/// - System directories (`/usr`, `/lib`, `/lib64`, `/bin`, `/sbin`) - read-only
/// - Device nodes (`/dev/kvm`, `/dev/net/tun`) - for KVM and networking
/// - BoxLite home directory (`~/.boxlite`) - read-write for runtime data
/// - Shim binary directory - read-only for the binary and bundled libraries
///
/// ## Environment Variables
///
/// After `--clearenv`, we explicitly set:
/// - `PATH` - minimal path for system binaries
/// - `HOME` - set to `/root` (sandbox is isolated)
/// - `LD_LIBRARY_PATH` - **critical** for bundled libraries (libkrun, libgvproxy)
/// - `RUST_LOG` - preserved if set (for debugging)
///
/// ## Known Issues / TODOs
///
/// TODO(security): Consider using `--unshare-net` with explicit network setup
///                 instead of sharing the host network namespace.
/// TODO(security): Add seccomp filter via `--seccomp` fd once filter passing is implemented.
/// TODO(cleanup): The shim directory mount could be more restrictive (specific files only).
pub fn build_shim_command(
    shim_path: &Path,
    shim_args: &[String],
    layout: &FilesystemLayout,
    _security: &SecurityOptions,
) -> Command {
    let mut bwrap = BwrapCommand::new();

    // =========================================================================
    // Namespace and session isolation
    // =========================================================================
    bwrap
        .with_default_namespaces()
        .with_die_with_parent()
        .with_new_session();

    // =========================================================================
    // Mount system directories (read-only)
    // =========================================================================
    let extra_destinations: Vec<_> = std::iter::once(layout.home_dir())
        .chain(shim_path.parent())
        .collect();
    bwrap.with_system_dirs(&extra_destinations);

    // =========================================================================
    // Mount devices
    // =========================================================================
    // Mount /dev with basic devices, plus specific access to KVM and TUN
    bwrap
        .with_dev()
        .dev_bind_if_exists("/dev/kvm", "/dev/kvm")
        .dev_bind_if_exists("/dev/net/tun", "/dev/net/tun");

    // Mount /proc for process info
    bwrap.with_proc();

    // Mount /tmp as tmpfs (isolated scratch space)
    bwrap.tmpfs("/tmp");

    // =========================================================================
    // Mount application directories
    // =========================================================================

    // Mount boxlite home directory (read-write for runtime data)
    // This contains: boxes/, images/, db/, logs/, etc.
    bwrap.bind(layout.home_dir(), layout.home_dir());

    // Mount the shim binary's directory (read-only)
    // This is CRITICAL: the shim binary and its bundled libraries (libkrun.so,
    // libgvproxy.so, libkrunfw.so) are in this directory. Without this mount,
    // the shim cannot be executed inside the sandbox.
    //
    // The shim_path might be:
    // - Development: /path/to/boxlite/sdks/python/boxlite/runtime/boxlite-shim
    // - Installed: /usr/lib/boxlite/boxlite-shim (already covered by /usr mount)
    if let Some(shim_dir) = shim_path.parent() {
        // Only mount if not already covered by system mounts
        let shim_dir_str = shim_dir.to_string_lossy();
        if !shim_dir_str.starts_with("/usr")
            && !shim_dir_str.starts_with("/lib")
            && !shim_dir_str.starts_with("/bin")
        {
            bwrap.ro_bind(shim_dir, shim_dir);
            tracing::debug!(
                shim_dir = %shim_dir.display(),
                "Mounted shim directory in sandbox"
            );
        }
    }

    // =========================================================================
    // Environment sanitization
    // =========================================================================
    // Clear all inherited environment variables for security
    bwrap.with_clearenv();

    // Set minimal required environment variables
    bwrap
        .setenv("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .setenv("HOME", "/root");

    // =========================================================================
    // Preserve LD_LIBRARY_PATH for bundled libraries
    // =========================================================================
    // CRITICAL: The shim binary dynamically links against bundled libraries:
    // - libkrun.so (KVM-based VM runtime)
    // - libgvproxy.so (networking)
    // - libkrunfw.so (firmware)
    //
    // These are in the same directory as the shim binary. Without LD_LIBRARY_PATH,
    // the dynamic linker cannot find them and the shim will fail to start.
    //
    // Note: We get LD_LIBRARY_PATH from the parent process (set by util::find_binary_with_libpath)
    if let Ok(ld_library_path) = std::env::var("LD_LIBRARY_PATH") {
        bwrap.setenv("LD_LIBRARY_PATH", ld_library_path);
        tracing::debug!("Preserved LD_LIBRARY_PATH in sandbox");
    } else if let Some(shim_dir) = shim_path.parent() {
        // Fallback: if LD_LIBRARY_PATH not set, use the shim's directory
        // This handles cases where the shim is invoked directly
        bwrap.setenv("LD_LIBRARY_PATH", shim_dir.to_string_lossy().to_string());
        tracing::debug!(
            shim_dir = %shim_dir.display(),
            "Set LD_LIBRARY_PATH to shim directory (fallback)"
        );
    }

    // Preserve debugging environment variables
    if let Ok(rust_log) = std::env::var("RUST_LOG") {
        bwrap.setenv("RUST_LOG", rust_log);
    }
    if let Ok(rust_backtrace) = std::env::var("RUST_BACKTRACE") {
        bwrap.setenv("RUST_BACKTRACE", rust_backtrace);
    }
    if std::env::var_os("BOXLITE_SHIM_TIMING").as_deref() == Some(std::ffi::OsStr::new("1")) {
        bwrap.setenv("BOXLITE_SHIM_TIMING", "1");
    }
    apply_vmm_thp_env(
        &mut bwrap,
        std::env::var_os("BOXLITE_VMM_USE_THP").as_deref(),
    );

    // Set working directory
    bwrap.chdir("/");

    // Build the final command
    bwrap.build(shim_path, shim_args)
}

const HOST_THP_ENABLED_PATH: &str = "/sys/kernel/mm/transparent_hugepage/enabled";

/// Parse `/sys/kernel/mm/transparent_hugepage/enabled` content and return
/// `true` only when the single active bracketed mode is `[always]` or `[madvise]`.
pub(super) fn is_host_thp_enabled_content(content: &str) -> bool {
    let mut active = None;
    for token in content.split_whitespace() {
        if let Some(mode) = token.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            if active.is_some() {
                return false;
            }
            active = Some(mode);
        }
    }
    matches!(active, Some("always" | "madvise"))
}

/// Decide whether to forward `BOXLITE_VMM_USE_THP=1` into a bwrap sandbox.
pub(super) fn should_forward_vmm_thp(
    vmm_use_thp: Option<&std::ffi::OsStr>,
    host_thp_content: Option<&str>,
) -> bool {
    vmm_use_thp == Some(std::ffi::OsStr::new("1"))
        && host_thp_content.is_some_and(is_host_thp_enabled_content)
}

/// Forward `BOXLITE_VMM_USE_THP=1` and read-only bind-mount
/// `/sys/kernel/mm/transparent_hugepage/enabled` only when explicitly enabled
/// on the host and host THP is active (`[always]` or `[madvise]`).
pub(super) fn apply_vmm_thp_env(
    bwrap_cmd: &mut BwrapCommand,
    vmm_use_thp: Option<&std::ffi::OsStr>,
) {
    apply_vmm_thp_env_with(bwrap_cmd, vmm_use_thp, || {
        std::fs::read_to_string(HOST_THP_ENABLED_PATH).ok()
    });
}

pub(super) fn apply_vmm_thp_env_with(
    bwrap_cmd: &mut BwrapCommand,
    vmm_use_thp: Option<&std::ffi::OsStr>,
    read_host_thp: impl FnOnce() -> Option<String>,
) {
    if vmm_use_thp != Some(std::ffi::OsStr::new("1")) {
        return;
    }
    let content = read_host_thp();
    if should_forward_vmm_thp(vmm_use_thp, content.as_deref()) {
        bwrap_cmd.ro_bind(HOST_THP_ENABLED_PATH, HOST_THP_ENABLED_PATH);
        bwrap_cmd.setenv("BOXLITE_VMM_USE_THP", "1");
    } else {
        tracing::debug!(
            path = HOST_THP_ENABLED_PATH,
            host_thp = ?content.as_deref().map(str::trim),
            "Not forwarding BOXLITE_VMM_USE_THP=1 into bwrap sandbox because host THP is inactive or unreadable"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_namespace_probe_retries_failures_and_caches_success() {
        let verified = AtomicBool::new(false);
        let probe_lock = Mutex::new(());
        let result = verify_user_namespace(&verified, &probe_lock, || {
            Err(HostDiagnostic::new("unavailable", "probe failed"))
        });
        assert!(result.is_err());
        assert!(!verified.load(Ordering::Acquire));

        verify_user_namespace(&verified, &probe_lock, || Ok(())).unwrap();
        assert!(verified.load(Ordering::Acquire));
        verify_user_namespace(&verified, &probe_lock, || {
            panic!("successful probe must be cached")
        })
        .unwrap();
    }

    #[test]
    fn user_namespace_probe_singleflights_concurrent_callers() {
        use std::sync::Arc;
        use std::sync::atomic::AtomicUsize;

        let verified = Arc::new(AtomicBool::new(false));
        let probe_lock = Arc::new(Mutex::new(()));
        let calls = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(std::sync::Barrier::new(8));

        let handles: Vec<_> = (0..8)
            .map(|_| {
                let verified = Arc::clone(&verified);
                let probe_lock = Arc::clone(&probe_lock);
                let calls = Arc::clone(&calls);
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    verify_user_namespace(&verified, &probe_lock, || {
                        calls.fetch_add(1, Ordering::SeqCst);
                        std::thread::sleep(std::time::Duration::from_millis(20));
                        Ok(())
                    })
                })
            })
            .collect();

        for handle in handles {
            handle.join().unwrap().unwrap();
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(verified.load(Ordering::Acquire));
    }

    #[test]
    fn user_namespace_probe_timeout_kills_reaps_and_unblocks_follower() {
        use std::sync::{Arc, mpsc};

        let dir = tempfile::tempdir().expect("tempdir");
        let pid_file = dir.path().join("child.pid");
        let verified = Arc::new(AtomicBool::new(false));
        let probe_lock = Arc::new(Mutex::new(()));

        let (leader_tx, leader_rx) = mpsc::channel();
        let leader_verified = Arc::clone(&verified);
        let leader_lock = Arc::clone(&probe_lock);
        let leader_pid_file = pid_file.clone();
        let leader = std::thread::spawn(move || {
            let result = verify_user_namespace(&leader_verified, &leader_lock, || {
                let mut cmd = Command::new("sh");
                cmd.args([
                    "-c",
                    r#"printf '%s\n' "$$" > "$1.tmp" && mv "$1.tmp" "$1" && exec sleep 15"#,
                    "_",
                    leader_pid_file.to_str().expect("utf-8 pid path"),
                ]);
                probe_bwrap_command(cmd, Path::new("bwrap"), None, Duration::from_millis(150))
            });
            let _ = leader_tx.send(result);
        });

        let wait_deadline = Instant::now() + Duration::from_secs(2);
        let child_pid: u32 = loop {
            if let Ok(contents) = std::fs::read_to_string(&pid_file) {
                break contents.trim().parse().expect("valid child pid");
            }
            assert!(
                Instant::now() < wait_deadline,
                "hanging probe child never started"
            );
            std::thread::sleep(Duration::from_millis(5));
        };

        let (follower_tx, follower_rx) = mpsc::channel();
        let follower_verified = Arc::clone(&verified);
        let follower_lock = Arc::clone(&probe_lock);
        let follower = std::thread::spawn(move || {
            let result = verify_user_namespace(&follower_verified, &follower_lock, || {
                probe_bwrap_command(
                    Command::new("true"),
                    Path::new("bwrap"),
                    None,
                    Duration::from_secs(5),
                )
            });
            let _ = follower_tx.send(result);
        });

        let leader_result = leader_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("blocked leader did not time out and release probe lock within 2s");
        let diag = leader_result.expect_err("hung leader probe must return a retryable error");
        assert!(
            diag.operator().contains("bwrap") && diag.operator().contains("timed out"),
            "unexpected timeout diagnostic: {}",
            diag.operator()
        );
        crate::util::assert_client_safe(&diag.client, "test-box");

        let follower_result = follower_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("follower did not acquire probe lock after leader timeout");
        follower_result.expect("follower retry probe must succeed");

        leader.join().expect("leader thread panicked");
        follower.join().expect("follower thread panicked");

        assert!(verified.load(Ordering::Acquire));
        verify_user_namespace(&verified, &probe_lock, || {
            panic!("successful follower probe must be cached")
        })
        .unwrap();
        assert!(
            !Path::new(&format!("/proc/{child_pid}")).exists(),
            "timed-out child process {child_pid} was not killed and reaped"
        );
    }

    #[test]
    fn user_namespace_probe_timeout_kills_descendant_holding_stderr() {
        struct KillPidOnDrop(Option<i32>);
        impl Drop for KillPidOnDrop {
            fn drop(&mut self) {
                if let Some(pid) = self.0 {
                    // SAFETY: best-effort cleanup of test-spawned descendant on failure.
                    unsafe {
                        libc::kill(pid, libc::SIGKILL);
                    }
                }
            }
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let leader_pid_file = dir.path().join("leader.pid");
        let descendant_pid_file = dir.path().join("descendant.pid");

        let mut cmd = Command::new("sh");
        cmd.args([
            "-c",
            r#"(printf 'descendant-open\n' >&2; exec sleep 15) &
dpid=$!
printf '%s\n' "$$" > "$1.tmp" && mv "$1.tmp" "$1"
printf '%s\n' "$dpid" > "$2.tmp" && mv "$2.tmp" "$2"
exec sleep 15"#,
            "_",
            leader_pid_file.to_str().expect("utf-8 leader pid path"),
            descendant_pid_file
                .to_str()
                .expect("utf-8 descendant pid path"),
        ]);

        let diag = probe_bwrap_command(cmd, Path::new("bwrap"), None, Duration::from_millis(250))
            .expect_err("hung probe with descendant must time out");
        assert!(
            diag.operator().contains("bwrap") && diag.operator().contains("timed out"),
            "unexpected timeout diagnostic: {}",
            diag.operator()
        );
        crate::util::assert_client_safe(&diag.client, "test-box");

        let leader_pid: u32 = std::fs::read_to_string(&leader_pid_file)
            .expect("leader pid file written before timeout")
            .trim()
            .parse()
            .expect("valid leader pid");
        let descendant_pid: u32 = std::fs::read_to_string(&descendant_pid_file)
            .expect("descendant pid file written before timeout")
            .trim()
            .parse()
            .expect("valid descendant pid");
        let _cleanup = KillPidOnDrop(i32::try_from(descendant_pid).ok());

        assert!(
            !Path::new(&format!("/proc/{leader_pid}")).exists(),
            "timed-out leader process {leader_pid} was not killed and reaped"
        );

        let reap_deadline = Instant::now() + Duration::from_secs(1);
        while Path::new(&format!("/proc/{descendant_pid}")).exists()
            && Instant::now() < reap_deadline
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !Path::new(&format!("/proc/{descendant_pid}")).exists(),
            "timed-out probe descendant {descendant_pid} survived timeout cleanup"
        );
    }

    #[test]
    fn user_namespace_probe_timeout_under_continuous_stderr_flood() {
        use std::sync::{Arc, mpsc};

        struct KillPgrpOnDrop(Option<i32>);
        impl Drop for KillPgrpOnDrop {
            fn drop(&mut self) {
                if let Some(pgid) = self.0 {
                    // SAFETY: best-effort cleanup of test-spawned flooder pgrp on failure.
                    unsafe {
                        libc::killpg(pgid, libc::SIGKILL);
                    }
                }
            }
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let pid_file = dir.path().join("flooder.pid");
        let verified = Arc::new(AtomicBool::new(false));
        let probe_lock = Arc::new(Mutex::new(()));

        let (leader_tx, leader_rx) = mpsc::channel();
        let leader_verified = Arc::clone(&verified);
        let leader_lock = Arc::clone(&probe_lock);
        let leader_pid_file = pid_file.clone();
        let leader = std::thread::spawn(move || {
            let result = verify_user_namespace(&leader_verified, &leader_lock, || {
                let mut cmd = Command::new("sh");
                cmd.args([
                    "-c",
                    r#"printf '%s\n' "$$" > "$1.tmp" && mv "$1.tmp" "$1"
yes >&2 &
yes >&2 &
yes >&2 &
exec yes >&2"#,
                    "_",
                    leader_pid_file.to_str().expect("utf-8 pid path"),
                ]);
                // Expand the stderr pipe buffer to 1 MiB so concurrent writers
                // keep the pipe continuously non-empty across O_NONBLOCK reads.
                // SAFETY: fcntl(F_SETPIPE_SZ) is async-signal-safe.
                unsafe {
                    cmd.pre_exec(|| {
                        let _ = libc::fcntl(libc::STDERR_FILENO, libc::F_SETPIPE_SZ, 1024 * 1024);
                        Ok(())
                    });
                }
                probe_bwrap_command(cmd, Path::new("bwrap"), None, Duration::from_millis(150))
            });
            let _ = leader_tx.send(result);
        });

        let wait_deadline = Instant::now() + Duration::from_secs(2);
        let child_pid: u32 = loop {
            if let Ok(contents) = std::fs::read_to_string(&pid_file) {
                break contents.trim().parse().expect("valid flooder pid");
            }
            assert!(
                Instant::now() < wait_deadline,
                "stderr flooding child never started"
            );
            std::thread::sleep(Duration::from_millis(5));
        };
        let _cleanup = KillPgrpOnDrop(i32::try_from(child_pid).ok());

        let (follower_tx, follower_rx) = mpsc::channel();
        let follower_verified = Arc::clone(&verified);
        let follower_lock = Arc::clone(&probe_lock);
        let follower = std::thread::spawn(move || {
            let result = verify_user_namespace(&follower_verified, &follower_lock, || {
                probe_bwrap_command(
                    Command::new("true"),
                    Path::new("bwrap"),
                    None,
                    Duration::from_secs(5),
                )
            });
            let _ = follower_tx.send(result);
        });

        let leader_result = leader_rx
            .recv_timeout(Duration::from_millis(600))
            .expect("flooding leader did not time out and release probe lock within 600ms");
        let diag = leader_result.expect_err("flooding leader probe must return a retryable error");
        assert!(
            diag.operator().contains("bwrap") && diag.operator().contains("timed out"),
            "unexpected timeout diagnostic: {}",
            diag.operator()
        );
        crate::util::assert_client_safe(&diag.client, "test-box");

        let follower_result = follower_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("follower did not acquire probe lock after flooding leader timeout");
        follower_result.expect("follower retry probe must succeed");

        leader.join().expect("leader thread panicked");
        follower.join().expect("follower thread panicked");

        assert!(verified.load(Ordering::Acquire));
        assert!(
            !Path::new(&format!("/proc/{child_pid}")).exists(),
            "timed-out flooding child {child_pid} was not killed and reaped"
        );
    }

    #[test]
    fn user_namespace_probe_drains_large_stderr_without_deadlock() {
        let mut cmd = Command::new("sh");
        cmd.args([
            "-c",
            r#"head -c 131072 /dev/zero | tr '\0' 'x' >&2; exit 1"#,
        ]);

        let diag = probe_bwrap_command(cmd, Path::new("bwrap"), None, Duration::from_secs(5))
            .expect_err("failing probe must return diagnostic");
        assert!(
            !diag.operator().contains("timed out"),
            "stderr output caused false timeout: {}",
            diag.operator()
        );
        assert!(
            diag.operator().contains("bwrap stderr: xxx"),
            "expected captured stderr in diagnostic: {}",
            diag.operator()
        );
        assert!(
            diag.operator().len() <= USERNS_PROBE_STDERR_LIMIT + 4096,
            "diagnostic stderr was not capped: {} bytes",
            diag.operator().len()
        );
        crate::util::assert_client_safe(&diag.client, "test-box");
    }

    #[test]
    fn apply_vmm_thp_env_forwards_only_explicit_one_when_host_thp_active() {
        use std::ffi::OsStr;

        let build_args = |val: Option<&OsStr>, host_thp: Option<&str>| -> Vec<String> {
            let mut bwrap_cmd = BwrapCommand::new();
            apply_vmm_thp_env_with(&mut bwrap_cmd, val, || host_thp.map(str::to_owned));
            bwrap_cmd.get_args().to_vec()
        };
        let has_env = |args: &[String]| {
            args.windows(2)
                .any(|w| w[0] == "--setenv" && w[1] == "BOXLITE_VMM_USE_THP")
        };
        let has_thp_ro_bind = |args: &[String]| {
            args.windows(3).any(|w| {
                w[0] == "--ro-bind"
                    && w[1] == HOST_THP_ENABLED_PATH
                    && w[2] == HOST_THP_ENABLED_PATH
            })
        };

        for active in ["[always] madvise never\n", "always [madvise] never\n"] {
            let args = build_args(Some(OsStr::new("1")), Some(active));
            assert!(
                has_thp_ro_bind(&args),
                "expected --ro-bind {HOST_THP_ENABLED_PATH} for host_thp={active:?}"
            );
            assert!(
                args.windows(3)
                    .any(|w| w[0] == "--setenv" && w[1] == "BOXLITE_VMM_USE_THP" && w[2] == "1"),
                "expected BOXLITE_VMM_USE_THP=1 for host_thp={active:?}"
            );
        }

        for inactive in [
            None,
            Some("always madvise [never]\n"),
            Some(""),
            Some("always madvise never\n"),
            Some("[unknown]\n"),
            Some("[always] [never]\n"),
            Some("foo[always]bar\n"),
        ] {
            let args = build_args(Some(OsStr::new("1")), inactive);
            assert!(
                !has_env(&args),
                "unexpected BOXLITE_VMM_USE_THP for host_thp={inactive:?}"
            );
            assert!(
                !has_thp_ro_bind(&args),
                "unexpected --ro-bind {HOST_THP_ENABLED_PATH} for host_thp={inactive:?}"
            );
        }

        for disabled in [
            None,
            Some(OsStr::new("")),
            Some(OsStr::new("0")),
            Some(OsStr::new("true")),
            Some(OsStr::new(" 1 ")),
        ] {
            let mut bwrap_cmd = BwrapCommand::new();
            apply_vmm_thp_env_with(&mut bwrap_cmd, disabled, || {
                panic!("host THP sysfs must not be read when BOXLITE_VMM_USE_THP={disabled:?}")
            });
            assert!(
                !has_env(bwrap_cmd.get_args()),
                "unexpected BOXLITE_VMM_USE_THP for {disabled:?}"
            );
            assert!(
                !has_thp_ro_bind(bwrap_cmd.get_args()),
                "unexpected --ro-bind {HOST_THP_ENABLED_PATH} for {disabled:?}"
            );
        }
    }

    #[test]
    fn test_bwrap_available() {
        // This test will pass if bwrap is installed
        let available = is_available();
        println!("bwrap available: {}", available);
        if available {
            println!("bwrap version: {:?}", version());
        }
    }

    #[test]
    fn test_bwrap_command_builder() {
        let mut bwrap = BwrapCommand::new();
        bwrap
            .with_default_namespaces()
            .with_die_with_parent()
            .ro_bind("/usr", "/usr")
            .with_dev()
            .with_proc()
            .tmpfs("/tmp")
            .with_clearenv()
            .setenv("PATH", "/usr/bin:/bin");

        let args = bwrap.get_args();

        assert!(args.contains(&"--unshare-user".to_string()));
        assert!(args.contains(&"--unshare-pid".to_string()));
        assert!(args.contains(&"--die-with-parent".to_string()));
        assert!(args.contains(&"--clearenv".to_string()));
        // Note: Mount namespace is implicitly unshared via bind mounts, no --unshare-mount
        // Should NOT contain --unshare-net (we keep network for gvproxy)
        assert!(!args.contains(&"--unshare-net".to_string()));
    }

    #[test]
    fn test_build_command() {
        // Skip if bwrap not available
        if !is_available() {
            println!("Skipping test: bwrap not available");
            return;
        }

        let mut bwrap = BwrapCommand::new();
        bwrap
            .with_default_namespaces()
            .with_clearenv()
            .setenv("FOO", "bar");

        let cmd = bwrap.build(
            Path::new("/usr/bin/echo"),
            &["hello".to_string(), "world".to_string()],
        );

        // Verify command program contains "bwrap" (may be absolute path or just "bwrap")
        let program = cmd.get_program().to_string_lossy();
        assert!(
            program.ends_with("bwrap") || program == "bwrap",
            "Expected program to be bwrap, got: {}",
            program
        );
    }

    #[test]
    fn test_bwrap_non_consuming_pattern() {
        // Verify builder can be reused (non-consuming pattern)
        let mut bwrap = BwrapCommand::new();
        bwrap.with_default_namespaces();

        // Can continue adding to the same builder
        bwrap.ro_bind("/usr", "/usr");
        bwrap.with_clearenv();

        let args = bwrap.get_args();
        assert!(args.contains(&"--unshare-user".to_string()));
        assert!(args.contains(&"--ro-bind".to_string()));
        assert!(args.contains(&"--clearenv".to_string()));
    }

    #[test]
    fn test_bwrap_conditional_mount() {
        let mut bwrap = BwrapCommand::new();

        // Conditional binding doesn't require reassignment
        bwrap.ro_bind_if_exists("/nonexistent", "/nonexistent");
        bwrap.dev_bind_if_exists("/nonexistent_dev", "/nonexistent_dev");

        let args = bwrap.get_args();
        // Non-existent paths should not be added
        assert!(!args.contains(&"/nonexistent".to_string()));
        assert!(!args.contains(&"/nonexistent_dev".to_string()));
    }

    /// Verify can_create_user_namespace() returns a well-formed result.
    /// On CI/dev machines this will either succeed or fail with a clear diagnostic.
    #[test]
    fn test_can_create_user_namespace() {
        let result = can_create_user_namespace();
        match result {
            Ok(()) => {
                // bwrap user namespaces are available
            }
            Err(diag) => {
                // The operator half must carry the diagnostic info...
                assert!(
                    diag.operator().contains("bwrap"),
                    "operator report should mention bwrap: {}",
                    diag.operator()
                );
                // ...and the client half must not.
                crate::util::assert_client_safe(&diag.client, "test-box");
            }
        }
    }
}

#[cfg(test)]
#[path = "tests/bwrap_system_dirs.rs"]
mod system_dir_tests;
