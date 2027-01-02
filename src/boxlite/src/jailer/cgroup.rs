//! Cgroup v2 setup for resource limiting.
//!
//! This module sets up cgroup v2 limits for the boxlite-shim process.
//! Cgroups are used to limit CPU, memory, and process count.
//!
//! ## Why Cgroups?
//!
//! - Prevent DoS attacks (fork bomb, memory exhaustion)
//! - Fair resource sharing between boxes
//! - Enforced by kernel, can't be bypassed from userspace
//!
//! ## Rootless Support
//!
//! This module supports both root and rootless operation:
//! - **Root**: Creates cgroups in `/sys/fs/cgroup/boxlite/`
//! - **Rootless**: Creates cgroups in the user's systemd service scope:
//!   `/sys/fs/cgroup/user.slice/user-{uid}.slice/user@{uid}.service/boxlite/`
//!
//! ## Cgroup v2 Structure
//!
//! ```text
//! {cgroup_base}/              # /sys/fs/cgroup (root) or user service path (rootless)
//! └── boxlite/
//!     └── {box_id}/
//!         ├── cpu.max           # CPU limit
//!         ├── cpu.weight        # CPU shares
//!         ├── memory.max        # Memory limit
//!         ├── memory.high       # Memory throttle threshold
//!         ├── pids.max          # Max processes
//!         └── cgroup.procs      # Add process here
//! ```

use super::common;
use super::error::JailerError;
use crate::runtime::advanced_options::ResourceLimits;
use crate::runtime::id::BoxID;
use boxlite_shared::errors::{BoxliteError, BoxliteResult};
use parking_lot::RwLock;
use std::collections::HashMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

/// Base path for cgroup v2 filesystem.
const CGROUP_ROOT: &str = "/sys/fs/cgroup";

/// BoxLite cgroup name.
const BOXLITE_CGROUP: &str = "boxlite";

// ============================================================================
// Rootless Cgroup Support
// ============================================================================

/// Check if the current process is running as root.
#[cfg(target_os = "linux")]
fn is_root() -> bool {
    unsafe { libc::getuid() == 0 }
}

#[cfg(not(target_os = "linux"))]
fn is_root() -> bool {
    false
}

/// Get the user's systemd cgroup base path for rootless operation.
///
/// On systemd systems, users can create cgroups under their user service:
/// `/sys/fs/cgroup/user.slice/user-{uid}.slice/user@{uid}.service/`
#[cfg(target_os = "linux")]
fn get_user_cgroup_base() -> Option<PathBuf> {
    let uid = unsafe { libc::getuid() };
    let path = PathBuf::from(format!(
        "/sys/fs/cgroup/user.slice/user-{}.slice/user@{}.service",
        uid, uid
    ));
    if path.exists() {
        Some(path)
    } else {
        // Fallback: try to find any writable cgroup path from /proc/self/cgroup
        None
    }
}

#[cfg(not(target_os = "linux"))]
fn get_user_cgroup_base() -> Option<PathBuf> {
    None
}

/// Get the cgroup base path for the current user.
///
/// - Root: returns `/sys/fs/cgroup`
/// - Non-root (systemd): returns `/sys/fs/cgroup/user.slice/user-{uid}.slice/user@{uid}.service`
/// - Non-root (no systemd): falls back to `/sys/fs/cgroup` (will likely fail)
fn get_cgroup_base() -> PathBuf {
    if is_root() {
        PathBuf::from(CGROUP_ROOT)
    } else {
        get_user_cgroup_base().unwrap_or_else(|| PathBuf::from(CGROUP_ROOT))
    }
}

/// Configuration for cgroup resource limits.
#[derive(Debug, Clone, Default)]
pub struct CgroupConfig {
    /// Memory limit in bytes (memory.max).
    pub memory_max: Option<u64>,

    /// Memory high threshold in bytes (memory.high).
    /// Processes exceeding this are throttled.
    pub memory_high: Option<u64>,

    /// CPU weight (1-10000, default 100).
    /// Higher = more CPU time relative to other cgroups.
    pub cpu_weight: Option<u32>,

    /// CPU max in format "quota period" (e.g., "100000 100000" = 100%).
    /// First number is max microseconds per period.
    pub cpu_max: Option<(u64, u64)>,

    /// Maximum number of processes (pids.max).
    pub pids_max: Option<u64>,
}

/// Check if cgroup v2 is available and unified hierarchy is used.
pub fn is_cgroup_v2_available() -> bool {
    // Check if cgroup2 is mounted
    let cgroup_root = Path::new(CGROUP_ROOT);
    if !cgroup_root.exists() {
        return false;
    }

    // Check for cgroup.controllers (cgroup v2 indicator)
    let controllers = cgroup_root.join("cgroup.controllers");
    controllers.exists()
}

/// Get the path to a box's cgroup directory.
///
/// The base path depends on whether running as root or regular user:
/// - Root: `/sys/fs/cgroup/boxlite/{box_id}`
/// - User: `/sys/fs/cgroup/user.slice/user-{uid}.slice/user@{uid}.service/boxlite/{box_id}`
pub fn cgroup_path(box_id: &str) -> PathBuf {
    get_cgroup_base().join(BOXLITE_CGROUP).join(box_id)
}

// Serialize cgroup replacement and reap. A stopped async operation can be
// cancelled after its blocking worker is spawned, so a later start must not
// recreate the same Box path between the worker's identity check and kill.
static CGROUP_LIFECYCLE: LazyLock<parking_lot::Mutex<()>> =
    LazyLock::new(|| parking_lot::Mutex::new(()));

#[cfg(unix)]
type CgroupIdentity = (u64, u64);

#[cfg(not(unix))]
type CgroupIdentity = ();

/// Return the identity of a cgroup directory so a delayed reap cannot act on
/// a replacement that reused the same Box ID.
fn cgroup_identity(path: &Path) -> io::Result<CgroupIdentity> {
    let metadata = fs::metadata(path)?;
    if !metadata.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("cgroup path {} is not a directory", path.display()),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok((metadata.dev(), metadata.ino()))
    }
    #[cfg(not(unix))]
    {
        Ok(())
    }
}

/// Returns `true` for errors that mean the box has no cgroup, its cgroup is
/// already gone, or `cgroup.kill` is unsupported on this kernel/mount. Any
/// other error is a real write failure that callers can fail closed on.
fn is_cgroup_kill_absent_or_unsupported(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::Unsupported
    ) || matches!(
        err.raw_os_error(),
        Some(libc::ENOENT | libc::ENOSYS | libc::ENODEV | libc::EOPNOTSUPP)
    )
}

fn try_kill_cgroup_file(kill_file: &Path) -> io::Result<bool> {
    let res = fs::OpenOptions::new()
        .write(true)
        .open(kill_file)
        .and_then(|mut file| file.write_all(b"1"));
    match res {
        Ok(()) => Ok(true),
        Err(err) if is_cgroup_kill_absent_or_unsupported(&err) => Ok(false),
        Err(err) => Err(err),
    }
}

/// Kill every process in a box's cgroup via cgroup v2 `cgroup.kill`,
/// propagating unexpected write failures.
///
/// Reaps the box's *entire* process tree atomically — the outer bwrap launcher,
/// the inner pid-namespace bwrap, the shim, and the VM — regardless of
/// pid-namespace or process-group structure. A single-pid `SIGKILL` of the
/// recorded pid only hits the outer bwrap; a detached box's inner tree survives
/// it, since #851 stopped applying `--die-with-parent` to detached boxes. The
/// whole tree lives in the box's cgroup, so killing the cgroup by id reaps it
/// even after `state.pid` has been cleared.
///
/// Returns `Ok(true)` if the kill file was written, `Ok(false)` if the cgroup
/// is gone, already empty, or `cgroup.kill` is unavailable (kernel < 5.14 /
/// cgroup v1 / no jailer), and `Err(err)` when writing `cgroup.kill` fails for
/// any other reason (for example `EACCES`, `EPERM`, `EIO`, `EROFS`, or
/// `EISDIR`).
///
/// Takes a [`BoxID`] rather than a raw `&str` on purpose: this writes to a path
/// derived from the id, so it must be a safe single path component. `BoxID`'s
/// constructor ([`BoxID::parse`]/mint) is the one choke point that guarantees
/// that — its charset (`[A-Za-z0-9_-]`) excludes `/`, `\`, and `.`, so `..`/`.`
/// and path separators are unrepresentable. The type carries the guarantee, so
/// no per-call traversal check is needed (or could drift) here.
///
/// `pub(super)` on purpose: this is the cgroup *mechanism*, reached only through
/// the jailer's [`super::try_reap_box`] facade. Layers above the jailer (box,
/// runtime) reap by box semantics and never name cgroups.
pub(super) fn try_kill_cgroup(box_id: &BoxID) -> io::Result<bool> {
    let _lifecycle = CGROUP_LIFECYCLE.lock();
    try_kill_cgroup_with_timeout(box_id, CGROUP_REAP_MAX_WAIT)
}

fn try_kill_cgroup_with_timeout(
    box_id: &BoxID,
    reap_timeout: std::time::Duration,
) -> io::Result<bool> {
    let cgroup_dir = cgroup_path(box_id.as_str());
    try_kill_cgroup_path_with_timeout(&cgroup_dir, reap_timeout)
}

fn try_kill_cgroup_path_with_timeout(
    cgroup_dir: &Path,
    reap_timeout: std::time::Duration,
) -> io::Result<bool> {
    let kill_file = cgroup_dir.join("cgroup.kill");
    reap_cgroup_with_timeout(
        cgroup_dir,
        || try_kill_cgroup_file(&kill_file),
        reap_timeout,
    )
}

#[cfg(test)]
fn reap_cgroup_with(
    cgroup_dir: &Path,
    kill: impl FnOnce() -> io::Result<bool>,
) -> io::Result<bool> {
    reap_cgroup_with_timeout(cgroup_dir, kill, CGROUP_REAP_MAX_WAIT)
}

fn reap_cgroup_with_timeout(
    cgroup_dir: &Path,
    kill: impl FnOnce() -> io::Result<bool>,
    reap_timeout: std::time::Duration,
) -> io::Result<bool> {
    let killed = kill()?;

    // `cgroup.kill` terminates the processes but does not remove the cgroup
    // directory.  Leaving the empty per-box directory behind leaks one
    // directory into the user's systemd hierarchy for every removed box.
    // Retry EBUSY briefly because the kernel may still be draining the killed
    // tasks; an inability to remove the directory is best-effort cleanup and
    // must not turn a successful process reap into a failed box stop.
    let remove_wait = if killed {
        reap_timeout
    } else {
        CGROUP_REMOVE_MAX_WAIT.min(reap_timeout)
    };
    match remove_dir_retrying_busy_with(
        cgroup_dir,
        remove_wait,
        |path| fs::remove_dir(path),
        std::thread::sleep,
    ) {
        Ok(()) => {}
        Err(error) => tracing::warn!(
            path = %cgroup_dir.display(),
            %error,
            "Could not remove empty box cgroup directory after reaping"
        ),
    }

    Ok(killed)
}

/// Best-effort wrapper around [`try_kill_cgroup`].
///
/// Returns `true` if the kill file was written, and `false` if the cgroup is
/// absent, `cgroup.kill` is unsupported, or writing failed.
pub(super) fn kill_cgroup(box_id: &BoxID) -> bool {
    try_kill_cgroup(box_id).unwrap_or(false)
}

/// Asynchronously reap a box cgroup without blocking a Tokio worker.
///
/// The cgroup v2 file operations and bounded `EBUSY` retry are synchronous
/// because they are also used by synchronous teardown paths. Keep that
/// lifecycle-owned cleanup intact, but run it on Tokio's blocking pool for
/// async stop callers.
pub(super) async fn kill_cgroup_async(box_id: &BoxID, timeout: std::time::Duration) -> bool {
    let cgroup_dir = cgroup_path(box_id.as_str());
    let expected = match cgroup_identity(&cgroup_dir) {
        Ok(identity) => identity,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return false,
        Err(error) => {
            tracing::warn!(
                path = %cgroup_dir.display(),
                %error,
                "Cannot identify cgroup before async reap"
            );
            return false;
        }
    };
    match tokio::task::spawn_blocking(move || match cgroup_identity(&cgroup_dir) {
        Ok(identity) if identity == expected => {
            let _lifecycle = CGROUP_LIFECYCLE.lock();
            if cgroup_identity(&cgroup_dir).ok() != Some(expected) {
                return false;
            }
            try_kill_cgroup_path_with_timeout(&cgroup_dir, timeout).unwrap_or(false)
        }
        Ok(_) => {
            tracing::warn!(
                path = %cgroup_dir.display(),
                "Skipping stale async cgroup reap for a replacement directory"
            );
            false
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(error) => {
            tracing::warn!(
                path = %cgroup_dir.display(),
                %error,
                "Cannot identify cgroup before async reap"
            );
            false
        }
    })
    .await
    {
        Ok(result) => result,
        Err(error) => {
            tracing::warn!(%error, "Async cgroup reap worker failed");
            false
        }
    }
}

/// Verify a per-box cgroup directory has no live processes in `cgroup.procs`.
///
/// Missing directory means no leftover cgroup/process tree (`Ok(())`). A
/// non-directory, symlink, unreadable directory, or directory missing
/// `cgroup.procs` fails closed with `BoxliteError::Engine`; a non-empty
/// `cgroup.procs` fails closed with `BoxliteError::InvalidState`.
pub(super) fn verify_cgroup_dir_empty(cgroup_dir: &Path) -> BoxliteResult<()> {
    match fs::symlink_metadata(cgroup_dir) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => {
            return Err(BoxliteError::Engine(format!(
                "cgroup path {} is not a directory",
                cgroup_dir.display()
            )));
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => {
            return Err(BoxliteError::Engine(format!(
                "failed to inspect cgroup {}: {err}",
                cgroup_dir.display()
            )));
        }
    }

    let procs_path = cgroup_dir.join("cgroup.procs");
    let contents = fs::read_to_string(&procs_path).map_err(|err| {
        BoxliteError::Engine(format!("failed to read {}: {err}", procs_path.display()))
    })?;
    let trimmed = contents.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    Err(BoxliteError::InvalidState(format!(
        "cgroup {} still has live processes: {trimmed}",
        cgroup_dir.display()
    )))
}

/// Verify cgroup v2 is available and the box's cgroup has no live processes.
pub(super) fn verify_box_cgroup_empty(box_id: &BoxID) -> BoxliteResult<()> {
    if !is_cgroup_v2_available() {
        return Err(BoxliteError::Unsupported(
            super::JAILED_RESTORE_UNSUPPORTED.into(),
        ));
    }
    verify_cgroup_dir_empty(&cgroup_path(box_id.as_str()))
}

/// Failure classification for sandbox cgroup setup.
///
/// Keeps the public [`JailerError`] enum unchanged while letting [`BwrapSandbox`]
/// distinguish fatal replacement failures (where reusing an existing cgroup could
/// carry a stale `kill_seq`) from host-level cgroup unavailability that degrades
/// best-effort.
#[derive(Debug)]
pub(crate) enum CgroupSetupError {
    /// An existing per-box cgroup directory could not be removed/replaced (EBUSY, EACCES, etc.).
    ReplaceFailed(String),
    /// Cgroup v2 is unavailable or cannot be initialized on this host (best-effort degradation).
    Unavailable(JailerError),
}

/// Setup cgroup for a box.
///
/// Creates the cgroup directory and configures resource limits.
/// Must be called BEFORE spawning the process.
///
/// # Errors
///
/// Returns [`JailerError::Cgroup`] if:
/// - Cgroup v2 is not available on the system
/// - Failed to create the boxlite parent cgroup directory
/// - Failed to create the box-specific cgroup directory
/// - Failed to write resource limit configuration files
#[cfg_attr(not(test), allow(dead_code))]
pub fn setup_cgroup(box_id: &str, config: &CgroupConfig) -> Result<PathBuf, JailerError> {
    setup_cgroup_for_sandbox(box_id, config).map_err(|err| match err {
        CgroupSetupError::ReplaceFailed(msg) => JailerError::Cgroup(msg),
        CgroupSetupError::Unavailable(e) => e,
    })
}

fn ensure_delegation_for_setup(
    cache: &DelegationCache,
    boxlite_cgroup: &Path,
    box_cgroup: &Path,
) -> Result<u64, CgroupSetupError> {
    cache
        .ensure(boxlite_cgroup, None)
        .map_err(|e| delegation_setup_error(box_cgroup, box_cgroup.is_dir(), e))
}

/// Crate-internal entry point for sandbox setup that distinguishes replacement
/// failures from best-effort host cgroup unavailability.
pub(crate) fn setup_cgroup_for_sandbox(
    box_id: &str,
    config: &CgroupConfig,
) -> Result<PathBuf, CgroupSetupError> {
    let _lifecycle = CGROUP_LIFECYCLE.lock();
    let (boxlite_cgroup, box_cgroup) = prepare_cgroup_setup(box_id)?;
    let mut generation = Some(ensure_delegation_for_setup(
        &DELEGATION,
        &boxlite_cgroup,
        &box_cgroup,
    )?);
    recreate_box_cgroup_sync(&DELEGATION, &boxlite_cgroup, &box_cgroup, &mut generation)?;
    finish_cgroup_setup(box_id, &boxlite_cgroup, &box_cgroup, generation, config)
}

/// Async counterpart to [`setup_cgroup_for_sandbox`] that uses
/// `tokio::time::sleep` for `EBUSY` backoff so cancellation stops immediately
/// without blocking Tokio workers or leaving a background thread running.
pub(crate) async fn setup_cgroup_for_sandbox_async(
    box_id: &str,
    config: &CgroupConfig,
) -> Result<PathBuf, CgroupSetupError> {
    let (boxlite_cgroup, box_cgroup) = prepare_cgroup_setup(box_id)?;
    let mut generation = {
        let _lifecycle = CGROUP_LIFECYCLE.lock();
        Some(ensure_delegation_for_setup(
            &DELEGATION,
            &boxlite_cgroup,
            &box_cgroup,
        )?)
    };
    recreate_box_cgroup_async(&DELEGATION, &boxlite_cgroup, &box_cgroup, &mut generation).await?;
    let _lifecycle = CGROUP_LIFECYCLE.lock();
    finish_cgroup_setup(box_id, &boxlite_cgroup, &box_cgroup, generation, config)
}

fn prepare_cgroup_setup(box_id: &str) -> Result<(PathBuf, PathBuf), CgroupSetupError> {
    if !BoxID::is_valid(box_id) {
        return Err(CgroupSetupError::Unavailable(JailerError::Cgroup(format!(
            "Invalid box_id for cgroup: {box_id:?}"
        ))));
    }

    if !is_cgroup_v2_available() {
        tracing::warn!("Cgroup v2 not available, skipping cgroup setup");
        return Err(CgroupSetupError::Unavailable(JailerError::Cgroup(
            "Cgroup v2 not available".to_string(),
        )));
    }

    let cgroup_base = get_cgroup_base();
    let boxlite_cgroup = cgroup_base.join(BOXLITE_CGROUP);
    let box_cgroup = boxlite_cgroup.join(box_id);

    tracing::debug!(
        cgroup_base = %cgroup_base.display(),
        is_root = is_root(),
        "Using cgroup base path"
    );

    Ok((boxlite_cgroup, box_cgroup))
}

fn finish_cgroup_setup(
    box_id: &str,
    boxlite_cgroup: &Path,
    box_cgroup: &Path,
    mut generation: Option<u64>,
    config: &CgroupConfig,
) -> Result<PathBuf, CgroupSetupError> {
    generation = DELEGATION.generation(boxlite_cgroup).or(generation);
    DELEGATION
        .apply_limits(boxlite_cgroup, &mut generation, box_cgroup, config)
        .map_err(CgroupSetupError::Unavailable)?;

    tracing::debug!(
        box_id = %box_id,
        path = %box_cgroup.display(),
        "Cgroup created"
    );

    Ok(box_cgroup.to_path_buf())
}

static DELEGATION: LazyLock<DelegationCache> = LazyLock::new(DelegationCache::default);

#[derive(Default)]
struct DelegationCache(RwLock<HashMap<PathBuf, u64>>);

impl DelegationCache {
    fn generation(&self, parent: &Path) -> Option<u64> {
        self.0.read().get(parent).copied()
    }

    // A refresh only invalidates the generation the failed writer observed.
    // Concurrent failures on that generation can share the refreshed state.
    fn ensure(&self, parent: &Path, stale: Option<u64>) -> Result<u64, JailerError> {
        if let Some(current) = self.generation(parent)
            && Some(current) != stale
        {
            return Ok(current);
        }
        let mut cache = self.0.write();
        let current = cache.get(parent).copied();
        if let Some(current) = current
            && Some(current) != stale
        {
            return Ok(current);
        }
        let created = create_cgroup_dir(parent).map_err(|e| create_error(parent, e))?;
        let enabled = enable_controllers(parent)?;
        if let Some(current) = current
            && !created
            && !enabled
        {
            return Ok(current);
        }
        let next = current.unwrap_or_default() + 1;
        cache.insert(parent.to_path_buf(), next);
        Ok(next)
    }

    fn write_child_file(
        &self,
        parent: &Path,
        generation: &mut Option<u64>,
        path: &Path,
        value: &str,
    ) -> Result<(), JailerError> {
        self.retry_missing(
            parent,
            generation,
            || write_existing_file(path, value),
            |e| write_error(path, e),
        )
    }

    fn apply_limits(
        &self,
        parent: &Path,
        generation: &mut Option<u64>,
        box_cgroup: &Path,
        config: &CgroupConfig,
    ) -> Result<(), JailerError> {
        self.apply_limits_with(parent, generation, box_cgroup, config, write_existing_file)
    }

    fn apply_limits_with(
        &self,
        parent: &Path,
        generation: &mut Option<u64>,
        box_cgroup: &Path,
        config: &CgroupConfig,
        mut write_limit: impl FnMut(&Path, &str) -> io::Result<()>,
    ) -> Result<(), JailerError> {
        let mut refreshed = false;
        loop {
            let mut wrote_any = false;
            let result = apply_limits(config, |file, value| {
                wrote_any = true;
                let path = box_cgroup.join(file);
                write_limit(&path, value).map_err(|e| (path, e))
            });
            match result {
                Ok(()) => {
                    if wrote_any {
                        let current = self.generation(parent);
                        if current != *generation {
                            *generation = current;
                            if !refreshed {
                                refreshed = true;
                                continue;
                            }
                            return Err(JailerError::Cgroup(format!(
                                "Cgroup delegation for {} changed again while replaying limits for {}",
                                parent.display(),
                                box_cgroup.display()
                            )));
                        }
                    }
                    return Ok(());
                }
                Err((_, e)) if e.kind() == io::ErrorKind::NotFound && !refreshed => {
                    *generation = Some(self.ensure(parent, *generation)?);
                    refreshed = true;
                }
                Err((path, e)) => return Err(write_error(&path, e)),
            }
        }
    }

    fn retry_missing(
        &self,
        parent: &Path,
        generation: &mut Option<u64>,
        mut operation: impl FnMut() -> io::Result<()>,
        map_error: impl FnOnce(io::Error) -> JailerError,
    ) -> Result<(), JailerError> {
        match operation() {
            Err(ref e) if e.kind() == io::ErrorKind::NotFound => {
                *generation = Some(self.ensure(parent, *generation)?);
                operation()
            }
            result => result,
        }
        .map_err(map_error)
    }
}

enum CreateStep {
    Done,
    NeedRemove,
    Error(io::Error),
}

enum CreateRetryAction {
    Retry,
    Fail(CgroupSetupError),
}

fn create_cgroup_dir(path: &Path) -> io::Result<bool> {
    match fs::create_dir(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists && path.is_dir() => Ok(false),
        Err(e) => Err(e),
    }
}

fn try_create_box_cgroup(
    path: &Path,
    mut create_dir: impl FnMut(&Path) -> io::Result<()>,
    is_dir: impl FnOnce(&Path) -> bool,
) -> CreateStep {
    match create_dir(path) {
        Ok(()) => CreateStep::Done,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists && is_dir(path) => {
            CreateStep::NeedRemove
        }
        Err(e) => CreateStep::Error(e),
    }
}

fn classify_create_failure(
    cache: &DelegationCache,
    parent: &Path,
    box_cgroup: &Path,
    generation: &mut Option<u64>,
    replacing: bool,
    refreshed: &mut bool,
    err: io::Error,
) -> CreateRetryAction {
    if err.kind() == io::ErrorKind::NotFound && !*refreshed {
        *refreshed = true;
        match cache.ensure(parent, *generation) {
            Ok(new_gen) => {
                *generation = Some(new_gen);
                CreateRetryAction::Retry
            }
            Err(ensure_err) => {
                CreateRetryAction::Fail(delegation_setup_error(box_cgroup, replacing, ensure_err))
            }
        }
    } else {
        CreateRetryAction::Fail(dir_setup_error(box_cgroup, replacing, err))
    }
}

/// Create a fresh per-box cgroup directory, replacing any leftover directory from
/// a previous run so the kernel assigns a new cgroup inode with `kill_seq == 0`.
/// Preserves `replacing` across `ENOENT` parent-delegation refreshes so any
/// subsequent failure during replacement stays `ReplaceFailed`.
fn recreate_box_cgroup_sync(
    cache: &DelegationCache,
    parent: &Path,
    box_cgroup: &Path,
    generation: &mut Option<u64>,
) -> Result<(), CgroupSetupError> {
    recreate_box_cgroup_with(
        cache,
        parent,
        box_cgroup,
        generation,
        |p| fs::create_dir(p),
        Path::is_dir,
        remove_dir_retrying_busy,
    )
}

fn recreate_box_cgroup_with(
    cache: &DelegationCache,
    parent: &Path,
    box_cgroup: &Path,
    generation: &mut Option<u64>,
    mut create_dir: impl FnMut(&Path) -> io::Result<()>,
    mut is_dir: impl FnMut(&Path) -> bool,
    mut remove_dir: impl FnMut(&Path) -> io::Result<()>,
) -> Result<(), CgroupSetupError> {
    let mut replacing = false;
    let mut refreshed = false;
    loop {
        let err = match try_create_box_cgroup(box_cgroup, &mut create_dir, &mut is_dir) {
            CreateStep::Done => return Ok(()),
            CreateStep::NeedRemove => {
                replacing = true;
                if let Err(e) = remove_dir(box_cgroup) {
                    return Err(dir_setup_error(box_cgroup, replacing, e));
                }
                match create_dir(box_cgroup) {
                    Ok(()) => return Ok(()),
                    Err(e) => e,
                }
            }
            CreateStep::Error(e) => e,
        };
        match classify_create_failure(
            cache,
            parent,
            box_cgroup,
            generation,
            replacing,
            &mut refreshed,
            err,
        ) {
            CreateRetryAction::Retry => continue,
            CreateRetryAction::Fail(setup_err) => return Err(setup_err),
        }
    }
}

async fn recreate_box_cgroup_async(
    cache: &DelegationCache,
    parent: &Path,
    box_cgroup: &Path,
    generation: &mut Option<u64>,
) -> Result<(), CgroupSetupError> {
    let mut replacing = false;
    let mut refreshed = false;
    loop {
        let err = {
            // The lifecycle guard protects each filesystem mutation. It must be
            // dropped before the async EBUSY backoff so a cancelled setup never
            // leaves a non-Send parking_lot guard in its future.
            let _lifecycle = CGROUP_LIFECYCLE.lock();
            match try_create_box_cgroup(box_cgroup, |p| fs::create_dir(p), Path::is_dir) {
                CreateStep::Done => return Ok(()),
                CreateStep::NeedRemove => {
                    replacing = true;
                    None
                }
                CreateStep::Error(e) => Some(e),
            }
        };

        let err = match err {
            Some(err) => err,
            None => {
                if let Err(e) = remove_dir_retrying_busy_async(box_cgroup).await {
                    return Err(dir_setup_error(box_cgroup, replacing, e));
                }
                // Reacquire the guard for the create attempt. The next loop
                // iteration also rechecks the directory, so a delayed reap or
                // concurrent setup cannot act on a replacement unnoticed.
                let _lifecycle = CGROUP_LIFECYCLE.lock();
                match fs::create_dir(box_cgroup) {
                    Ok(()) => return Ok(()),
                    Err(e) => e,
                }
            }
        };
        match classify_create_failure(
            cache,
            parent,
            box_cgroup,
            generation,
            replacing,
            &mut refreshed,
            err,
        ) {
            CreateRetryAction::Retry => continue,
            CreateRetryAction::Fail(setup_err) => return Err(setup_err),
        }
    }
}

const CGROUP_REMOVE_MAX_WAIT: std::time::Duration = std::time::Duration::from_millis(500);
const CGROUP_REAP_MAX_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

struct BusyBackoff {
    start: std::time::Instant,
    max_wait: std::time::Duration,
    delay: std::time::Duration,
}

impl BusyBackoff {
    fn new(max_wait: std::time::Duration) -> Self {
        Self {
            start: std::time::Instant::now(),
            max_wait,
            delay: std::time::Duration::from_millis(5),
        }
    }

    fn next_wait(&mut self, err: io::Error) -> Result<std::time::Duration, io::Error> {
        if err.raw_os_error() != Some(libc::EBUSY) {
            return Err(err);
        }
        let elapsed = self.start.elapsed();
        if elapsed >= self.max_wait {
            return Err(err);
        }
        let wait = self.delay.min(self.max_wait.saturating_sub(elapsed));
        self.delay = (self.delay * 2).min(std::time::Duration::from_millis(20));
        Ok(wait)
    }
}

pub(crate) fn remove_dir_retrying_busy(path: &Path) -> io::Result<()> {
    remove_dir_retrying_busy_with(
        path,
        CGROUP_REMOVE_MAX_WAIT,
        |p| fs::remove_dir(p),
        std::thread::sleep,
    )
}

fn remove_dir_retrying_busy_with(
    path: &Path,
    max_wait: std::time::Duration,
    mut remove_dir: impl FnMut(&Path) -> io::Result<()>,
    mut sleep: impl FnMut(std::time::Duration),
) -> io::Result<()> {
    let mut backoff = BusyBackoff::new(max_wait);
    loop {
        match remove_dir(path) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => sleep(backoff.next_wait(e)?),
        }
    }
}

async fn remove_dir_retrying_busy_async(path: &Path) -> io::Result<()> {
    let mut backoff = BusyBackoff::new(CGROUP_REMOVE_MAX_WAIT);
    loop {
        let result = {
            let _lifecycle = CGROUP_LIFECYCLE.lock();
            fs::remove_dir(path)
        };
        match result {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => tokio::time::sleep(backoff.next_wait(e)?).await,
        }
    }
}

fn create_error(path: &Path, e: io::Error) -> JailerError {
    JailerError::Cgroup(format!(
        "Failed to create cgroup at {}: {e}",
        path.display()
    ))
}

fn dir_setup_error(path: &Path, replacing: bool, err: io::Error) -> CgroupSetupError {
    if replacing {
        CgroupSetupError::ReplaceFailed(format!(
            "Failed to replace cgroup at {}: {err}",
            path.display()
        ))
    } else {
        CgroupSetupError::Unavailable(create_error(path, err))
    }
}

fn delegation_setup_error(path: &Path, replacing: bool, err: JailerError) -> CgroupSetupError {
    if replacing {
        CgroupSetupError::ReplaceFailed(format!(
            "Failed to replace cgroup at {}: {err}",
            path.display()
        ))
    } else {
        CgroupSetupError::Unavailable(err)
    }
}

/// Delegate controllers to child cgroups — but only those actually available
/// here. cgroup v2 rejects the *entire* `cgroup.subtree_control` write if any
/// named controller is absent, so the literal `+cpu +memory +pids` fails on
/// rootless/systemd-user hosts where the session is delegated only `memory`
/// and `pids` (no `cpu`). That failure left box cgroups with no controllers
/// and the DoS limits silently unenforced. Enable the intersection of what we
/// want with `cgroup.controllers` instead, so memory/pids still apply when cpu
/// isn't delegated.
fn enable_controllers(cgroup_path: &Path) -> Result<bool, JailerError> {
    let controllers_path = cgroup_path.join("cgroup.controllers");
    let available = fs::read_to_string(&controllers_path).map_err(|e| {
        JailerError::Cgroup(format!(
            "Failed to read available controllers at {}: {}",
            controllers_path.display(),
            e
        ))
    })?;

    let wanted: Vec<_> = ["cpu", "memory", "pids"]
        .into_iter()
        .filter(|want| available.split_whitespace().any(|have| have == *want))
        .collect();

    if wanted.is_empty() {
        return Err(JailerError::Cgroup(format!(
            "none of cpu/memory/pids are delegated to {} (available: [{}])",
            cgroup_path.display(),
            available.trim()
        )));
    }

    let control = cgroup_path.join("cgroup.subtree_control");
    let enabled = fs::read_to_string(&control)
        .map_err(|e| JailerError::Cgroup(format!("Failed to read {}: {e}", control.display())))?;
    let missing: Vec<_> = wanted
        .into_iter()
        .filter(|want| !enabled.split_whitespace().any(|have| have == *want))
        .map(|want| format!("+{want}"))
        .collect();
    if !missing.is_empty() {
        write_file(&control, &missing.join(" "))?;
        Ok(true)
    } else {
        Ok(false)
    }
}

use crate::runtime::cpu_count::CPU_PERIOD_US;

/// Apply the explicit aggregate Box CPU bandwidth, preserving stricter legacy limits.
pub(crate) fn set_cpu_max(
    box_id: &str,
    cpus: crate::runtime::cpu_count::CpuCount,
    limits: &ResourceLimits,
) -> Result<(), JailerError> {
    let quota = cpu_quota_us(cpus, limits);
    let parent = get_cgroup_base().join(BOXLITE_CGROUP);
    let mut generation = DELEGATION.generation(&parent);
    DELEGATION.write_child_file(
        &parent,
        &mut generation,
        &parent.join(box_id).join("cpu.max"),
        &format!("{quota} {CPU_PERIOD_US}"),
    )?;
    tracing::info!(
        box_id,
        quota_us = quota,
        period_us = CPU_PERIOD_US,
        "CPU quota written"
    );
    Ok(())
}

fn cpu_quota_us(cpus: crate::runtime::cpu_count::CpuCount, limits: &ResourceLimits) -> u64 {
    cpus.cfs_quota_us(limits.max_cpu_time)
}

/// Apply resource limits to a cgroup.
fn apply_limits<E>(
    config: &CgroupConfig,
    mut write: impl FnMut(&str, &str) -> Result<(), E>,
) -> Result<(), E> {
    // Memory limit
    if let Some(memory_max) = config.memory_max {
        write("memory.max", &memory_max.to_string())?;
    }

    // Memory high (throttle threshold)
    if let Some(memory_high) = config.memory_high {
        write("memory.high", &memory_high.to_string())?;
    }

    // CPU weight
    if let Some(cpu_weight) = config.cpu_weight {
        write("cpu.weight", &cpu_weight.to_string())?;
    }

    // CPU max (quota period)
    if let Some((quota, period)) = config.cpu_max {
        write("cpu.max", &format!("{quota} {period}"))?;
    }

    // Pids max
    if let Some(pids_max) = config.pids_max {
        write("pids.max", &pids_max.to_string())?;
    }

    Ok(())
}

/// Add a process to a cgroup.
///
/// Call this after spawning the process.
#[allow(dead_code)]
pub fn add_process(box_id: &str, pid: u32) -> Result<(), JailerError> {
    let cgroup_path = cgroup_path(box_id);
    let procs_file = cgroup_path.join("cgroup.procs");

    write_file(&procs_file, &pid.to_string())?;

    tracing::debug!(
        box_id = %box_id,
        pid = pid,
        "Process added to cgroup"
    );

    Ok(())
}

/// Remove a cgroup.
///
/// The cgroup must be empty (no processes) before removal.
#[allow(dead_code)]
pub fn remove_cgroup(box_id: &str) -> Result<(), JailerError> {
    let cgroup_path = cgroup_path(box_id);

    if cgroup_path.exists() {
        fs::remove_dir(&cgroup_path).map_err(|e| {
            JailerError::Cgroup(format!(
                "Failed to remove cgroup at {}: {}",
                cgroup_path.display(),
                e
            ))
        })?;

        tracing::debug!(
            box_id = %box_id,
            "Cgroup removed"
        );
    }

    Ok(())
}

/// Write to an existing cgroup file without `O_CREAT` so missing controllers surface as `ENOENT`.
fn write_existing_file(path: &Path, value: &str) -> io::Result<()> {
    fs::File::options()
        .write(true)
        .truncate(true)
        .open(path)?
        .write_all(value.as_bytes())
}

/// Helper to write to a cgroup file.
fn write_file(path: &Path, content: &str) -> Result<(), JailerError> {
    fs::write(path, content).map_err(|e| write_error(path, e))
}

fn write_error(path: &Path, e: io::Error) -> JailerError {
    JailerError::Cgroup(format!("Failed to write to {}: {e}", path.display()))
}

/// Convert ResourceLimits to CgroupConfig.
impl From<&ResourceLimits> for CgroupConfig {
    fn from(limits: &ResourceLimits) -> Self {
        Self {
            memory_max: limits.max_memory,
            memory_high: limits.max_memory.map(|m| m * 9 / 10), // 90% of max
            cpu_weight: None,                                   // Could add to ResourceLimits
            cpu_max: limits.max_cpu_time.map(|t| {
                // Convert seconds to quota/period
                // 1 CPU = 100000/100000
                (t * 1_000_000, 1_000_000)
            }),
            pids_max: limits.max_processes,
        }
    }
}

// ============================================================================
// Async-Signal-Safe Cgroup (for pre_exec)
// ============================================================================

/// Add current process to cgroup - async-signal-safe version for pre_exec.
///
/// This function is designed to be called from a `pre_exec` hook, which runs
/// after `fork()` but before `exec()`. Only async-signal-safe operations are
/// allowed in this context.
///
/// # Safety
///
/// This function only uses async-signal-safe syscalls (open, write, close, getpid).
/// Do NOT add:
/// - Logging (tracing, println)
/// - Memory allocation (Box, Vec, String)
/// - Mutex operations
///
/// # Arguments
/// * `cgroup_procs_path` - Pre-computed path to cgroup.procs file (as null-terminated C string)
///
/// # Returns
/// * `Ok(())` - Process added to cgroup
/// * `Err(errno)` - Failed to add process
#[cfg(target_os = "linux")]
pub fn add_self_to_cgroup_raw(cgroup_procs_path: &std::ffi::CStr) -> Result<(), i32> {
    // Get current PID
    let pid = unsafe { libc::getpid() };

    // Format PID as string (async-signal-safe: stack buffer, no allocation)
    let mut pid_buf = [0u8; 16];
    let pid_len = {
        // Manual formatting to avoid write! which might allocate
        let mut n = pid as u32;
        let mut len = 0;
        let mut temp = [0u8; 16];

        // Convert number to string (reverse order)
        if n == 0 {
            temp[0] = b'0';
            len = 1;
        } else {
            while n > 0 {
                temp[len] = b'0' + (n % 10) as u8;
                n /= 10;
                len += 1;
            }
        }

        // Reverse into pid_buf
        for i in 0..len {
            pid_buf[i] = temp[len - 1 - i];
        }
        pid_buf[len] = b'\n';
        len + 1
    };

    // Open cgroup.procs file
    let fd = unsafe { libc::open(cgroup_procs_path.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC) };

    if fd < 0 {
        return Err(common::get_errno());
    }

    // Write PID to file
    let result = unsafe { libc::write(fd, pid_buf.as_ptr() as *const libc::c_void, pid_len) };

    // Close file
    unsafe { libc::close(fd) };

    if result < 0 {
        return Err(common::get_errno());
    }

    Ok(())
}

/// Build the cgroup.procs path for a box.
///
/// Returns a CString that can be passed to `add_self_to_cgroup_raw`.
/// This should be called in the parent process before spawning.
#[cfg(target_os = "linux")]
pub fn build_cgroup_procs_path(box_id: &str) -> Option<std::ffi::CString> {
    if !is_cgroup_v2_available() {
        return None;
    }

    let path = cgroup_path(box_id).join("cgroup.procs");
    std::ffi::CString::new(path.to_string_lossy().as_bytes()).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn async_cgroup_setup_future_is_send() {
        fn assert_send<T: Send>(_: T) {}

        let config = CgroupConfig::default();
        assert_send(setup_cgroup_for_sandbox_async("box-1", &config));
    }

    #[test]
    fn fractional_cpus_quota_respects_precision_and_legacy_budget() {
        let mut limits = ResourceLimits::default();
        for (cores, quota) in [(0.125, 12_500), (0.126, 12_600), (2.0, 200_000)] {
            assert_eq!(
                cpu_quota_us(
                    crate::runtime::cpu_count::CpuCount::new(cores).unwrap(),
                    &limits
                ),
                quota
            );
        }
        limits.max_cpu_time = Some(1);
        let legacy = CgroupConfig::from(&limits).cpu_max.unwrap();
        assert_eq!(legacy, (1_000_000, 1_000_000));
        assert_eq!(
            cpu_quota_us(
                crate::runtime::cpu_count::CpuCount::new(2.0).unwrap(),
                &limits
            ),
            100_000
        );
        assert_eq!(
            cpu_quota_us(
                crate::runtime::cpu_count::CpuCount::new(0.5).unwrap(),
                &limits
            ),
            50_000
        );
    }

    #[test]
    fn test_cgroup_path() {
        let path = cgroup_path("test-box-123");
        // Path depends on whether running as root or regular user
        let expected_base = get_cgroup_base();
        let expected = expected_base.join("boxlite").join("test-box-123");
        assert_eq!(path, expected);
        // Verify the path ends with the expected suffix
        assert!(path.ends_with("boxlite/test-box-123"));
    }

    #[test]
    fn test_cgroup_v2_detection() {
        let available = is_cgroup_v2_available();
        println!("Cgroup v2 available: {}", available);
    }

    #[test]
    fn kill_cgroup_absent_is_noop() {
        // No cgroup exists for this id, so `cgroup.kill` can't be written:
        // kill_cgroup must report `false` and not panic. This locks the
        // best-effort/idempotent contract relied on by the no-jailer and
        // macOS-seatbelt paths (where there is no box cgroup to kill).
        let box_id = BoxID::parse("nonexistentbox000000000000").expect("valid id");
        assert!(
            !kill_cgroup(&box_id),
            "kill_cgroup must be a no-op (false) when the box has no cgroup"
        );
    }

    #[test]
    fn try_kill_cgroup_file_handles_absent_writable_and_directory_paths() {
        let dir = tempfile::tempdir().unwrap();

        let absent_in_existing_dir = dir.path().join("absent-cgroup.kill");
        assert!(
            !try_kill_cgroup_file(&absent_in_existing_dir)
                .expect("absent kill file must be Ok(false)"),
            "absent kill file must return Ok(false)"
        );
        assert!(
            !absent_in_existing_dir.exists(),
            "try_kill_cgroup_file must not create missing cgroup.kill files"
        );

        let missing = dir.path().join("missing").join("cgroup.kill");
        assert!(
            !try_kill_cgroup_file(&missing).expect("absent kill file must be Ok(false)"),
            "absent kill file in missing dir must return Ok(false)"
        );
        assert!(
            !missing.exists(),
            "try_kill_cgroup_file must not create missing cgroup.kill files"
        );

        let kill_file = dir.path().join("cgroup.kill");
        fs::File::create(&kill_file).unwrap();
        assert!(
            try_kill_cgroup_file(&kill_file).expect("writable kill file must succeed"),
            "writable kill file must return Ok(true)"
        );
        assert_eq!(fs::read_to_string(&kill_file).unwrap(), "1");

        let dir_path = dir.path().join("is-a-dir");
        fs::create_dir(&dir_path).unwrap();
        let err =
            try_kill_cgroup_file(&dir_path).expect_err("writing to a directory (EISDIR) must fail");
        assert_eq!(err.raw_os_error(), Some(libc::EISDIR));
    }

    #[tokio::test]
    async fn kill_cgroup_async_absent_is_noop() {
        let box_id = BoxID::parse("nonexistentasyncbox000000000000").expect("valid id");
        assert!(!kill_cgroup_async(&box_id, CGROUP_REAP_MAX_WAIT).await);
    }

    #[test]
    fn reap_cgroup_removes_directory_after_successful_kill() {
        let parent = tempfile::tempdir().unwrap();
        let cgroup_dir = parent.path().join("box-1");
        fs::create_dir(&cgroup_dir).unwrap();

        assert!(reap_cgroup_with(&cgroup_dir, || Ok(true)).unwrap());
        assert!(!cgroup_dir.exists());
    }

    #[test]
    fn reap_cgroup_removes_stale_directory_when_kill_is_unavailable() {
        let parent = tempfile::tempdir().unwrap();
        let cgroup_dir = parent.path().join("box-2");
        fs::create_dir(&cgroup_dir).unwrap();

        assert!(!reap_cgroup_with(&cgroup_dir, || Ok(false)).unwrap());
        assert!(!cgroup_dir.exists());
    }

    #[test]
    fn is_cgroup_kill_absent_or_unsupported_classifies_io_errors() {
        for err in [
            io::Error::from(io::ErrorKind::NotFound),
            io::Error::from(io::ErrorKind::Unsupported),
            io::Error::from_raw_os_error(libc::ENOENT),
            io::Error::from_raw_os_error(libc::ENOSYS),
            io::Error::from_raw_os_error(libc::ENODEV),
            io::Error::from_raw_os_error(libc::EOPNOTSUPP),
        ] {
            assert!(
                is_cgroup_kill_absent_or_unsupported(&err),
                "expected absent/unsupported for {err:?}"
            );
        }

        for err in [
            io::Error::from(io::ErrorKind::PermissionDenied),
            io::Error::from_raw_os_error(libc::EACCES),
            io::Error::from_raw_os_error(libc::EPERM),
            io::Error::from_raw_os_error(libc::EIO),
            io::Error::from_raw_os_error(libc::EROFS),
            io::Error::from_raw_os_error(libc::EISDIR),
        ] {
            assert!(
                !is_cgroup_kill_absent_or_unsupported(&err),
                "expected real write failure for {err:?}"
            );
        }
    }

    // Note: there is no `kill_cgroup_rejects_non_component_box_ids` test anymore.
    // The path-traversal guard moved into the type: `kill_cgroup` takes a
    // `BoxID`, and `BoxID::parse` already rejects `/`, `\`, `.`, `..`, and empty
    // ids (see `id::tests::test_parse_rejects_unsafe_characters`). A non-component
    // id is now unrepresentable at this call site, not merely rejected at runtime.

    #[test]
    fn test_cgroup_config_from_limits() {
        let limits = ResourceLimits {
            max_memory: Some(1024 * 1024 * 1024), // 1GB
            max_processes: Some(100),
            max_cpu_time: Some(60), // 60 seconds
            ..Default::default()
        };

        let config = CgroupConfig::from(&limits);

        assert_eq!(config.memory_max, Some(1024 * 1024 * 1024));
        assert_eq!(config.pids_max, Some(100));
        assert!(config.cpu_max.is_some());
    }

    fn delegation_fixture() -> tempfile::TempDir {
        let parent = tempfile::tempdir().unwrap();
        fs::write(parent.path().join("cgroup.controllers"), "memory pids\n").unwrap();
        fs::write(parent.path().join("cgroup.subtree_control"), "").unwrap();
        parent
    }

    #[test]
    fn delegation_cache_shares_cold_start_and_skips_warm_writes() {
        const CALLERS: usize = 20;
        let parent = delegation_fixture();
        let cache = DelegationCache::default();
        let barrier = std::sync::Barrier::new(CALLERS);
        std::thread::scope(|s| {
            let callers: Vec<_> = (0..CALLERS)
                .map(|_| {
                    s.spawn(|| {
                        barrier.wait();
                        cache.ensure(parent.path(), None).unwrap()
                    })
                })
                .collect();
            for caller in callers {
                assert_eq!(caller.join().unwrap(), 1);
            }
        });
        let control = parent.path().join("cgroup.subtree_control");
        assert_eq!(fs::read_to_string(&control).unwrap(), "+memory +pids");
        fs::write(&control, "sentinel").unwrap();
        assert_eq!(cache.ensure(parent.path(), None).unwrap(), 1);
        assert_eq!(fs::read_to_string(&control).unwrap(), "sentinel");
        let other_parent = delegation_fixture();
        cache.ensure(other_parent.path(), None).unwrap();
        assert_eq!(
            fs::read_to_string(other_parent.path().join("cgroup.subtree_control")).unwrap(),
            "+memory +pids"
        );
    }

    #[test]
    fn missing_child_controller_refreshes_and_retries_once_per_observed_generation() {
        let parent = delegation_fixture();
        let cache = DelegationCache::default();
        let control = parent.path().join("cgroup.subtree_control");
        let old = cache.ensure(parent.path(), None).unwrap();
        // Simulate the kernel having lost delegation, then repopulating the
        // child's controller file after a successful delegation write.
        fs::write(&control, "").unwrap();
        let mut attempts = 0;
        let mut generation = Some(old);
        let mut concurrent_generation = generation;
        cache
            .retry_missing(
                parent.path(),
                &mut generation,
                || {
                    attempts += 1;
                    if attempts == 1 {
                        return Err(io::Error::from_raw_os_error(libc::ENOENT));
                    }
                    assert_eq!(fs::read_to_string(&control).unwrap(), "+memory +pids");
                    Ok(())
                },
                |e| write_error(&control, e),
            )
            .unwrap();
        assert_eq!(attempts, 2);
        assert_eq!(generation, Some(old + 1));

        // A concurrent caller with the old generation doesn't write again.
        fs::write(&control, "sentinel").unwrap();
        let missing = parent.path().join("box/cpu.max");
        let error = cache
            .write_child_file(
                parent.path(),
                &mut concurrent_generation,
                &missing,
                "123 100000",
            )
            .unwrap_err();
        assert!(error.to_string().contains("cpu.max"));
        assert_eq!(concurrent_generation, generation);
        assert_eq!(fs::read_to_string(&control).unwrap(), "sentinel");
        assert!(!missing.exists());

        let mut calls = 0;
        cache
            .retry_missing(
                parent.path(),
                &mut generation,
                || {
                    calls += 1;
                    Err(io::Error::from_raw_os_error(libc::EACCES))
                },
                |e| write_error(&missing, e),
            )
            .unwrap_err();
        assert_eq!(calls, 1);
        assert_eq!(fs::read_to_string(&control).unwrap(), "sentinel");
    }

    #[test]
    fn delegation_skips_enabled_controllers_and_does_not_cache_failures() {
        let parent = delegation_fixture();
        let cache = DelegationCache::default();
        let control = parent.path().join("cgroup.subtree_control");
        fs::remove_file(&control).unwrap();
        assert!(cache.ensure(parent.path(), None).is_err());
        assert_eq!(cache.generation(parent.path()), None);
        fs::write(&control, "memory pids\n").unwrap();
        assert_eq!(cache.ensure(parent.path(), None).unwrap(), 1);
        assert_eq!(fs::read_to_string(&control).unwrap(), "memory pids\n");
    }

    /// When the parent's `cgroup.controllers` doesn't list `cpu` (the common rootless case),
    /// the atomic `+cpu +memory +pids` write fails and takes memory+pids
    /// down with it. `enable_controllers` must intersect what we want with
    /// what's available, so memory/pids still get delegated when cpu isn't.
    #[test]
    fn enable_controllers_writes_only_intersection() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cgroup_path = dir.path();
        std::fs::write(cgroup_path.join("cgroup.controllers"), "memory pids\n")
            .expect("write cgroup.controllers");
        std::fs::write(cgroup_path.join("cgroup.subtree_control"), "")
            .expect("write cgroup.subtree_control");

        enable_controllers(cgroup_path).expect("must succeed with non-empty intersection");

        let written = std::fs::read_to_string(cgroup_path.join("cgroup.subtree_control"))
            .expect("read cgroup.subtree_control");
        assert!(
            written.contains("+memory"),
            "must enable memory when delegated; subtree_control={written:?}"
        );
        assert!(
            written.contains("+pids"),
            "must enable pids when delegated; subtree_control={written:?}"
        );
        assert!(
            !written.contains("+cpu"),
            "must NOT try to enable cpu when not delegated (the atomic write would fail and \
             take memory+pids with it); subtree_control={written:?}"
        );
    }

    /// All three controllers delegated (root / fully-privileged): every want
    /// is in the available set, all three get written.
    #[test]
    fn enable_controllers_writes_all_when_all_delegated() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cgroup_path = dir.path();
        std::fs::write(
            cgroup_path.join("cgroup.controllers"),
            "cpuset cpu io memory hugetlb pids rdma misc\n",
        )
        .expect("write cgroup.controllers");
        std::fs::write(cgroup_path.join("cgroup.subtree_control"), "")
            .expect("write cgroup.subtree_control");

        enable_controllers(cgroup_path).expect("must succeed");

        let written = std::fs::read_to_string(cgroup_path.join("cgroup.subtree_control"))
            .expect("read cgroup.subtree_control");
        for want in ["+cpu", "+memory", "+pids"] {
            assert!(written.contains(want), "missing {want} in {written:?}");
        }
    }

    /// Pathological host: none of {cpu, memory, pids} are delegated. The
    /// function must Err loudly rather than silently writing an empty
    /// subtree_control (which would land later limits in the wrong place).
    #[test]
    fn enable_controllers_errors_when_none_delegated() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cgroup_path = dir.path();
        std::fs::write(cgroup_path.join("cgroup.controllers"), "io rdma\n")
            .expect("write cgroup.controllers");
        std::fs::write(cgroup_path.join("cgroup.subtree_control"), "")
            .expect("write cgroup.subtree_control");

        let err = enable_controllers(cgroup_path).expect_err("must err on empty intersection");
        let msg = format!("{err}");
        assert!(
            msg.contains("none of cpu/memory/pids"),
            "error must spell out the missing controllers; got {msg:?}"
        );
    }

    #[test]
    fn apply_limits_replays_all_limits_after_enoent_refresh() {
        let parent = delegation_fixture();
        let cache = DelegationCache::default();
        let old = cache.ensure(parent.path(), None).unwrap();
        let mut generation = Some(old);

        let box_dir = parent.path().join("box");
        fs::create_dir_all(&box_dir).unwrap();
        fs::write(box_dir.join("memory.max"), "max").unwrap();
        fs::write(box_dir.join("memory.high"), "max").unwrap();
        fs::write(box_dir.join("pids.max"), "max").unwrap();

        let config = CgroupConfig {
            memory_max: Some(1024),
            memory_high: Some(900),
            pids_max: Some(64),
            ..Default::default()
        };

        let control = parent.path().join("cgroup.subtree_control");
        let mut simulated_reset = false;
        cache
            .apply_limits_with(
                parent.path(),
                &mut generation,
                &box_dir,
                &config,
                |path, value| {
                    if path.ends_with("pids.max")
                        && !path.exists()
                        && fs::read_to_string(&control)
                            .unwrap()
                            .split_whitespace()
                            .any(|c| c == "+pids")
                    {
                        fs::write(path, "max").unwrap();
                    }
                    write_existing_file(path, value)?;
                    if !simulated_reset && path.ends_with("memory.high") {
                        simulated_reset = true;
                        fs::write(&control, "").unwrap();
                        fs::write(box_dir.join("memory.max"), "max").unwrap();
                        fs::write(box_dir.join("memory.high"), "max").unwrap();
                        fs::remove_file(box_dir.join("pids.max")).unwrap();
                    }
                    Ok(())
                },
            )
            .unwrap();

        assert_eq!(generation, Some(old + 1));
        assert_eq!(fs::read_to_string(&control).unwrap(), "+memory +pids");
        assert_eq!(
            fs::read_to_string(box_dir.join("memory.max")).unwrap(),
            "1024"
        );
        assert_eq!(
            fs::read_to_string(box_dir.join("memory.high")).unwrap(),
            "900"
        );
        assert_eq!(fs::read_to_string(box_dir.join("pids.max")).unwrap(), "64");
    }

    #[test]
    fn apply_limits_replays_on_concurrent_refresh_and_errors_if_generation_changes_again() {
        let parent = delegation_fixture();
        let cache = DelegationCache::default();
        let old = cache.ensure(parent.path(), None).unwrap();
        let mut generation = Some(old);

        let box_dir = parent.path().join("box");
        fs::create_dir_all(&box_dir).unwrap();
        fs::write(box_dir.join("memory.max"), "max").unwrap();
        fs::write(box_dir.join("memory.high"), "max").unwrap();
        fs::write(box_dir.join("pids.max"), "max").unwrap();

        let config = CgroupConfig {
            memory_max: Some(2048),
            memory_high: Some(1800),
            pids_max: Some(128),
            ..Default::default()
        };

        let control = parent.path().join("cgroup.subtree_control");
        let mut concurrent_refreshed = false;
        cache
            .apply_limits_with(
                parent.path(),
                &mut generation,
                &box_dir,
                &config,
                |path, value| {
                    write_existing_file(path, value)?;
                    if !concurrent_refreshed && path.ends_with("memory.max") {
                        concurrent_refreshed = true;
                        fs::write(&control, "").unwrap();
                        fs::write(box_dir.join("memory.max"), "max").unwrap();
                        fs::write(box_dir.join("memory.high"), "max").unwrap();
                        cache.ensure(parent.path(), Some(old)).unwrap();
                    }
                    Ok(())
                },
            )
            .unwrap();

        assert_eq!(generation, Some(old + 1));
        assert_eq!(
            fs::read_to_string(box_dir.join("memory.max")).unwrap(),
            "2048"
        );
        assert_eq!(
            fs::read_to_string(box_dir.join("memory.high")).unwrap(),
            "1800"
        );
        assert_eq!(fs::read_to_string(box_dir.join("pids.max")).unwrap(), "128");

        // If generation changes again during the replay round, return an error instead of looping.
        let mut generation = Some(old + 1);
        let mut refreshes = 0;
        let err = cache
            .apply_limits_with(
                parent.path(),
                &mut generation,
                &box_dir,
                &config,
                |path, value| {
                    write_existing_file(path, value)?;
                    if path.ends_with("memory.max") {
                        refreshes += 1;
                        fs::write(&control, "").unwrap();
                        cache.ensure(parent.path(), Some(old + refreshes)).unwrap();
                    }
                    Ok(())
                },
            )
            .unwrap_err();
        assert!(err.to_string().contains("changed again"));
        assert_eq!(refreshes, 2);
        assert_eq!(generation, Some(old + 3));
    }

    #[test]
    fn apply_limits_boundary_cases() {
        // 1. Still ENOENT after one refresh (e.g. undelegated cpu.max): refreshes once and errors.
        let parent = delegation_fixture();
        let cache = DelegationCache::default();
        let old = cache.ensure(parent.path(), None).unwrap();
        let mut generation = Some(old);
        let control = parent.path().join("cgroup.subtree_control");
        fs::write(&control, "").unwrap();

        let box_dir = parent.path().join("box");
        fs::create_dir_all(&box_dir).unwrap();
        let cpu_only = CgroupConfig {
            cpu_max: Some((50_000, 100_000)),
            ..Default::default()
        };
        let err = cache
            .apply_limits_with(
                parent.path(),
                &mut generation,
                &box_dir,
                &cpu_only,
                write_existing_file,
            )
            .unwrap_err();
        assert!(err.to_string().contains("cpu.max"));
        assert_eq!(generation, Some(old + 1));

        // 2. Non-ENOENT error (EACCES): errors immediately without refreshing.
        fs::write(&control, "sentinel").unwrap();
        let mut calls = 0;
        let err = cache
            .apply_limits_with(
                parent.path(),
                &mut generation,
                &box_dir,
                &cpu_only,
                |_, _| {
                    calls += 1;
                    Err(io::Error::from_raw_os_error(libc::EACCES))
                },
            )
            .unwrap_err();
        assert!(err.to_string().contains("cpu.max"));
        assert_eq!(calls, 1);
        assert_eq!(generation, Some(old + 1));
        assert_eq!(fs::read_to_string(&control).unwrap(), "sentinel");

        // 3. Empty CgroupConfig::default(): zero writes, returns Ok without touching delegation.
        let mut empty_calls = 0;
        cache
            .apply_limits_with(
                parent.path(),
                &mut generation,
                &box_dir,
                &CgroupConfig::default(),
                |_, _| {
                    empty_calls += 1;
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(empty_calls, 0);
        assert_eq!(fs::read_to_string(&control).unwrap(), "sentinel");
    }

    #[test]
    fn no_op_refresh_preserves_generation_and_avoids_spurious_replay() {
        let parent = delegation_fixture();
        let control = parent.path().join("cgroup.subtree_control");
        fs::write(&control, "memory pids\n").unwrap();

        let cache = DelegationCache::default();
        let old = cache.ensure(parent.path(), None).unwrap();

        let box_dir = parent.path().join("box");
        fs::create_dir_all(&box_dir).unwrap();
        fs::write(box_dir.join("memory.max"), "max").unwrap();
        fs::write(box_dir.join("memory.high"), "max").unwrap();
        fs::write(box_dir.join("pids.max"), "max").unwrap();

        // Missing cpu.max on a rootless host (only memory/pids delegated) triggers a no-op refresh
        // without incrementing generation.
        let mut cpu_gen = Some(old);
        let err = cache
            .write_child_file(
                parent.path(),
                &mut cpu_gen,
                &box_dir.join("cpu.max"),
                "50000 100000",
            )
            .unwrap_err();
        assert!(err.to_string().contains("cpu.max"));
        assert_eq!(cpu_gen, Some(old));
        assert_eq!(cache.generation(parent.path()), Some(old));

        // Concurrent no-op refreshes during apply_limits_with must not trigger replay or error.
        let config = CgroupConfig {
            memory_max: Some(2048),
            memory_high: Some(1800),
            pids_max: Some(128),
            ..Default::default()
        };
        let mut generation = Some(old);
        let mut writes = 0;
        cache
            .apply_limits_with(
                parent.path(),
                &mut generation,
                &box_dir,
                &config,
                |path, value| {
                    writes += 1;
                    write_existing_file(path, value)?;
                    if path.ends_with("memory.max") || path.ends_with("memory.high") {
                        let mut other_gen = Some(old);
                        let _ = cache.write_child_file(
                            parent.path(),
                            &mut other_gen,
                            &box_dir.join("cpu.max"),
                            "50000 100000",
                        );
                    }
                    Ok(())
                },
            )
            .unwrap();

        assert_eq!(writes, 3);
        assert_eq!(generation, Some(old));
        assert_eq!(cache.generation(parent.path()), Some(old));
        assert_eq!(
            fs::read_to_string(box_dir.join("memory.max")).unwrap(),
            "2048"
        );
        assert_eq!(
            fs::read_to_string(box_dir.join("memory.high")).unwrap(),
            "1800"
        );
        assert_eq!(fs::read_to_string(box_dir.join("pids.max")).unwrap(), "128");
    }

    #[test]
    fn remove_dir_retrying_busy_retries_ebusy_and_times_out() {
        let dummy = Path::new("/tmp/unused-cgroup-dir");

        // NotFound means already removed.
        let mut calls = 0;
        remove_dir_retrying_busy_with(
            dummy,
            std::time::Duration::from_millis(50),
            |_| {
                calls += 1;
                Err(io::Error::from_raw_os_error(libc::ENOENT))
            },
            |_| panic!("NotFound must not sleep"),
        )
        .unwrap();
        assert_eq!(calls, 1);

        // Two EBUSY responses followed by Ok(()) succeeds after backoff sleeps.
        let mut attempts = 0;
        let mut sleeps = Vec::new();
        remove_dir_retrying_busy_with(
            dummy,
            std::time::Duration::from_millis(500),
            |_| {
                attempts += 1;
                if attempts < 3 {
                    Err(io::Error::from_raw_os_error(libc::EBUSY))
                } else {
                    Ok(())
                }
            },
            |d| sleeps.push(d),
        )
        .unwrap();
        assert_eq!(attempts, 3);
        assert_eq!(
            sleeps,
            vec![
                std::time::Duration::from_millis(5),
                std::time::Duration::from_millis(10),
            ]
        );

        // Persistent EBUSY exceeding budget returns EBUSY.
        let err = remove_dir_retrying_busy_with(
            dummy,
            std::time::Duration::from_millis(15),
            |_| Err(io::Error::from_raw_os_error(libc::EBUSY)),
            std::thread::sleep,
        )
        .unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EBUSY));
    }

    #[test]
    fn recreate_cgroup_dir_replaces_existing_empty_dir() {
        let parent = delegation_fixture();
        let cache = DelegationCache::default();
        let mut generation = Some(cache.ensure(parent.path(), None).unwrap());
        let box_dir = parent.path().join("box-1");

        // First creation succeeds.
        recreate_box_cgroup_sync(&cache, parent.path(), &box_dir, &mut generation).unwrap();
        assert!(box_dir.is_dir());

        // Recreating an existing empty directory removes and recreates it.
        recreate_box_cgroup_sync(&cache, parent.path(), &box_dir, &mut generation).unwrap();
        assert!(box_dir.is_dir());

        // Unlike create_cgroup_dir, recreate_box_cgroup_sync attempts remove_dir on an
        // existing directory (observable on regular filesystems via ENOTEMPTY).
        fs::write(box_dir.join("sentinel"), b"x").unwrap();
        let err =
            recreate_box_cgroup_sync(&cache, parent.path(), &box_dir, &mut generation).unwrap_err();
        assert!(matches!(err, CgroupSetupError::ReplaceFailed(_)));
    }

    #[test]
    fn setup_cgroup_rejects_invalid_box_id() {
        for invalid in ["", ".", "..", "../escape", "/abs", "a/b"] {
            let err = setup_cgroup(invalid, &CgroupConfig::default()).unwrap_err();
            assert!(
                err.to_string().contains("Invalid box_id"),
                "expected invalid box_id error for {invalid:?}, got: {err}"
            );
        }
    }

    #[test]
    fn recreate_cgroup_dir_classifies_replace_vs_initial_create_errors() {
        let parent = delegation_fixture();
        let cache = DelegationCache::default();
        let mut generation = Some(cache.ensure(parent.path(), None).unwrap());
        let path = Path::new("/sys/fs/cgroup/boxlite/box-1");

        // Existing directory failing removal with EBUSY -> ReplaceFailed.
        let ebusy = recreate_box_cgroup_with(
            &cache,
            parent.path(),
            path,
            &mut generation,
            |_| Err(io::Error::from_raw_os_error(libc::EEXIST)),
            |_| true,
            |_| Err(io::Error::from_raw_os_error(libc::EBUSY)),
        )
        .unwrap_err();
        assert!(matches!(ebusy, CgroupSetupError::ReplaceFailed(_)));

        // Existing directory failing removal with EACCES -> ReplaceFailed.
        let replace_eacces = recreate_box_cgroup_with(
            &cache,
            parent.path(),
            path,
            &mut generation,
            |_| Err(io::Error::from_raw_os_error(libc::EEXIST)),
            |_| true,
            |_| Err(io::Error::from_raw_os_error(libc::EACCES)),
        )
        .unwrap_err();
        assert!(matches!(replace_eacces, CgroupSetupError::ReplaceFailed(_)));

        // Existing directory removed, then recreate failing with EACCES -> ReplaceFailed.
        let mut create_calls = 0;
        let recreate_eacces = recreate_box_cgroup_with(
            &cache,
            parent.path(),
            path,
            &mut generation,
            |_| {
                create_calls += 1;
                if create_calls == 1 {
                    Err(io::Error::from_raw_os_error(libc::EEXIST))
                } else {
                    Err(io::Error::from_raw_os_error(libc::EACCES))
                }
            },
            |_| true,
            |_| Ok(()),
        )
        .unwrap_err();
        assert!(matches!(
            recreate_eacces,
            CgroupSetupError::ReplaceFailed(_)
        ));

        // Non-existing directory failing initial create with EACCES -> Unavailable.
        let create_eacces = recreate_box_cgroup_with(
            &cache,
            parent.path(),
            path,
            &mut generation,
            |_| Err(io::Error::from_raw_os_error(libc::EACCES)),
            |_| panic!("is_dir must not be called on non-EEXIST error"),
            |_| panic!("remove_dir must not be called when directory did not exist"),
        )
        .unwrap_err();
        assert!(matches!(
            create_eacces,
            CgroupSetupError::Unavailable(JailerError::Cgroup(_))
        ));

        // Post-remove create_dir returning ENOENT triggers parent delegation refresh and succeeds on retry.
        let control = parent.path().join("cgroup.subtree_control");
        let old = generation.unwrap();
        fs::write(&control, "").unwrap();
        let mut attempts = 0;
        recreate_box_cgroup_with(
            &cache,
            parent.path(),
            path,
            &mut generation,
            |_| {
                attempts += 1;
                match attempts {
                    1 => Err(io::Error::from_raw_os_error(libc::EEXIST)),
                    2 => Err(io::Error::from_raw_os_error(libc::ENOENT)),
                    _ => Ok(()),
                }
            },
            |_| true,
            |_| Ok(()),
        )
        .unwrap();
        assert_eq!(attempts, 3);
        assert_eq!(generation, Some(old + 1));
    }

    #[test]
    fn recreate_cgroup_dir_preserves_replace_failed_when_enoent_refresh_fails() {
        let parent = delegation_fixture();
        let cache = DelegationCache::default();
        let old = cache.ensure(parent.path(), None).unwrap();
        // Remove cgroup.controllers so DELEGATION.ensure fails during ENOENT refresh.
        fs::remove_file(parent.path().join("cgroup.controllers")).unwrap();

        let path = Path::new("/sys/fs/cgroup/boxlite/box-1");
        let mut generation = Some(old);
        let mut create_calls = 0;
        let err = recreate_box_cgroup_with(
            &cache,
            parent.path(),
            path,
            &mut generation,
            |_| {
                create_calls += 1;
                if create_calls == 1 {
                    Err(io::Error::from_raw_os_error(libc::EEXIST))
                } else {
                    Err(io::Error::from_raw_os_error(libc::ENOENT))
                }
            },
            |_| true,
            |_| Ok(()),
        )
        .unwrap_err();
        assert!(matches!(err, CgroupSetupError::ReplaceFailed(_)));
    }

    #[test]
    fn recreate_cgroup_dir_preserves_replace_failed_when_retry_after_enoent_refresh_fails_with_eacces()
     {
        let parent = delegation_fixture();
        let cache = DelegationCache::default();
        let old = cache.ensure(parent.path(), None).unwrap();
        fs::write(parent.path().join("cgroup.subtree_control"), "").unwrap();

        let path = Path::new("/sys/fs/cgroup/boxlite/box-1");
        let mut generation = Some(old);
        let mut create_calls = 0;
        let err = recreate_box_cgroup_with(
            &cache,
            parent.path(),
            path,
            &mut generation,
            |_| {
                create_calls += 1;
                match create_calls {
                    1 => Err(io::Error::from_raw_os_error(libc::EEXIST)),
                    2 => Err(io::Error::from_raw_os_error(libc::ENOENT)),
                    _ => Err(io::Error::from_raw_os_error(libc::EACCES)),
                }
            },
            |_| true,
            |_| Ok(()),
        )
        .unwrap_err();
        assert_eq!(create_calls, 3);
        assert_eq!(generation, Some(old + 1));
        assert!(matches!(err, CgroupSetupError::ReplaceFailed(_)));
    }

    #[test]
    fn ensure_delegation_for_setup_classifies_existing_vs_missing_box_cgroup() {
        let parent = tempfile::tempdir().unwrap();
        let cache = DelegationCache::default();

        // Parent lacks `cgroup.controllers`, so `cache.ensure` fails.
        // When `box_cgroup` already exists, fail closed with ReplaceFailed.
        let existing_box = parent.path().join("box-existing");
        fs::create_dir(&existing_box).unwrap();
        let err = ensure_delegation_for_setup(&cache, parent.path(), &existing_box).unwrap_err();
        assert!(matches!(err, CgroupSetupError::ReplaceFailed(_)));

        // When `box_cgroup` does not exist, preserve best-effort Unavailable.
        let missing_box = parent.path().join("box-missing");
        let err = ensure_delegation_for_setup(&cache, parent.path(), &missing_box).unwrap_err();
        assert!(matches!(
            err,
            CgroupSetupError::Unavailable(JailerError::Cgroup(_))
        ));
    }

    #[test]
    fn verify_cgroup_dir_empty_handles_all_boundaries() {
        let root = tempfile::tempdir().unwrap();

        // Missing directory means no leftover process tree.
        let missing = root.path().join("missing");
        verify_cgroup_dir_empty(&missing).unwrap();

        // Empty cgroup.procs and whitespace-only cgroup.procs are empty.
        let empty = root.path().join("empty");
        fs::create_dir(&empty).unwrap();
        fs::write(empty.join("cgroup.procs"), "").unwrap();
        verify_cgroup_dir_empty(&empty).unwrap();
        fs::write(empty.join("cgroup.procs"), " \n\t\n").unwrap();
        verify_cgroup_dir_empty(&empty).unwrap();

        // Non-empty cgroup.procs fails with InvalidState.
        fs::write(empty.join("cgroup.procs"), "1234\n").unwrap();
        let err = verify_cgroup_dir_empty(&empty).unwrap_err();
        assert!(matches!(err, BoxliteError::InvalidState(_)));
        assert!(err.to_string().contains("1234"));

        // Existing directory missing cgroup.procs fails closed with Engine.
        let no_procs = root.path().join("no-procs");
        fs::create_dir(&no_procs).unwrap();
        assert!(matches!(
            verify_cgroup_dir_empty(&no_procs).unwrap_err(),
            BoxliteError::Engine(_)
        ));

        // Regular file at cgroup path fails closed with Engine.
        let file = root.path().join("not-a-dir");
        fs::write(&file, "").unwrap();
        assert!(matches!(
            verify_cgroup_dir_empty(&file).unwrap_err(),
            BoxliteError::Engine(_)
        ));

        // Symlink to an empty directory fails closed with Engine.
        let link = root.path().join("symlink");
        fs::write(empty.join("cgroup.procs"), "").unwrap();
        std::os::unix::fs::symlink(&empty, &link).unwrap();
        assert!(matches!(
            verify_cgroup_dir_empty(&link).unwrap_err(),
            BoxliteError::Engine(_)
        ));
    }
}
