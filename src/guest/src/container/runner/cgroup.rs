//! Guest-local cgroup v2 placement, limits and teardown.

use super::super::spec::CgroupLimits;
use nix::libc;
use nix::unistd::Pid;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

const ROOT: &str = "/sys/fs/cgroup";
static ROOT_SUBTREE_CONTROL_READY: AtomicBool = AtomicBool::new(false);

pub(super) struct Cgroup {
    pub fd: File,
    path: PathBuf,
}

impl Cgroup {
    pub(super) fn create(id: &str, limits: Option<CgroupLimits>) -> io::Result<Option<Self>> {
        let root = Path::new(ROOT);
        if !ensure_root_subtree_control(root)? {
            return Ok(None);
        }
        let path = root.join(format!("boxlite:{id}"));
        create_dir_reclaiming_stale(&path)?;
        let fd = match File::open(&path) {
            Ok(fd) => fd,
            Err(e) => {
                let _ = fs::remove_dir(&path);
                return Err(e);
            }
        };
        let group = Self { fd, path };
        if let Some(limits) = limits {
            group.apply_limits(limits)?;
        }
        Ok(Some(group))
    }

    fn apply_limits(&self, limits: CgroupLimits) -> io::Result<()> {
        let requested = [
            (
                "cpu.max",
                (limits.cpu_quota_us > 0).then(|| {
                    format!(
                        "{} {}",
                        limits.cpu_quota_us,
                        if limits.cpu_period_us == 0 {
                            100_000
                        } else {
                            limits.cpu_period_us
                        }
                    )
                }),
            ),
            (
                "memory.max",
                (limits.memory_limit_bytes > 0).then(|| limits.memory_limit_bytes.to_string()),
            ),
            (
                "pids.max",
                (limits.pids_limit > 0).then(|| limits.pids_limit.to_string()),
            ),
        ];
        for (file, value) in requested {
            if let Some(value) = value {
                fs::write(self.path.join(file), value)?;
            }
        }
        Ok(())
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    /// Open the subtree in the caller's mount namespace for a bind mount.
    /// The placement fd belongs to the zygote's mount namespace.
    pub(super) fn open_for_mount(&self) -> io::Result<File> {
        File::open(&self.path)
    }

    pub(super) fn place(&self, pid: Pid) -> io::Result<()> {
        fs::write(self.path.join("cgroup.procs"), pid.to_string())
    }

    pub(super) fn set_memory_max(&self, bytes: u64) -> io::Result<()> {
        fs::write(self.path.join("memory.max"), bytes.to_string())
    }

    /// Attempt to remove the cgroup directory within a short window, returning
    /// its path if it remains busy so the caller can retry later.
    pub(super) fn cleanup_or_defer(mut self) -> Option<PathBuf> {
        let path = std::mem::take(&mut self.path);
        if path.as_os_str().is_empty() {
            return None;
        }
        if cleanup_with_retries(&path) {
            None
        } else {
            Some(path)
        }
    }

    pub(super) fn kill(&self) -> io::Result<()> {
        let kill_path = self.path.join("cgroup.kill");
        // Do not request O_CREAT: older kernels lack this control file.
        match OpenOptions::new()
            .write(true)
            .open(&kill_path)
            .and_then(|mut file| file.write_all(b"1"))
        {
            Ok(()) => Ok(()),
            Err(error)
                if matches!(
                    error.raw_os_error(),
                    Some(libc::ENOENT | libc::ENOSYS | libc::EOPNOTSUPP)
                ) =>
            {
                kill_members(&self.path)
            }
            Err(error) => Err(error),
        }
    }
}

// Pin each task through its proc directory before sending the signal so a stale
// cgroup.procs snapshot cannot signal a newly reused PID outside the container.
fn kill_members(path: &Path) -> io::Result<()> {
    for member in fs::read_to_string(path.join("cgroup.procs"))?.lines() {
        if let Ok(pid) = member.parse::<i32>() {
            if let Ok(identity) = super::process::Identity::open(Pid::from_raw(pid), None) {
                // Recheck membership after acquiring the process identity.
                if fs::read_to_string(path.join("cgroup.procs"))?
                    .lines()
                    .any(|p| p == member)
                {
                    identity.signal(nix::sys::signal::Signal::SIGKILL)?;
                }
            }
        }
    }
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            kill_members(&entry.path())?;
        }
    }
    Ok(())
}

fn ensure_root_subtree_control(root: &Path) -> io::Result<bool> {
    let is_standard_root = root == Path::new(ROOT);
    if is_standard_root && ROOT_SUBTREE_CONTROL_READY.load(Ordering::Acquire) {
        return Ok(true);
    }
    let controllers = match fs::read_to_string(root.join("cgroup.controllers")) {
        Ok(controllers) => controllers,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    // Child cgroups need the controller files even when limits are left
    // at their defaults. Delegate all available guest controllers so
    // privileged nested runtimes can use them too.
    let enabled = controllers
        .split_ascii_whitespace()
        .map(|controller| format!("+{controller}"))
        .collect::<Vec<_>>()
        .join(" ");
    if !enabled.is_empty() {
        fs::write(root.join("cgroup.subtree_control"), enabled)?;
    }
    if is_standard_root {
        ROOT_SUBTREE_CONTROL_READY.store(true, Ordering::Release);
    }
    Ok(true)
}

fn create_dir_reclaiming_stale(path: &Path) -> io::Result<()> {
    match fs::create_dir(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            match remove_tree(path) {
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(err),
            }
            fs::create_dir(path)
        }
        Err(e) => Err(e),
    }
}

fn remove_tree(path: &Path) -> io::Result<()> {
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            remove_tree(&entry.path())?;
        }
    }
    fs::remove_dir(path)
}

pub(super) fn try_remove_tree(path: &Path) -> bool {
    match remove_tree(path) {
        Ok(()) => true,
        Err(e) if e.kind() == io::ErrorKind::NotFound => true,
        Err(_) => false,
    }
}

pub(super) fn defer_stale_path(paths: &mut Vec<PathBuf>, path: PathBuf) {
    if !paths.iter().any(|existing| existing == &path) {
        paths.push(path);
    }
}

pub(super) fn clear_stale_path(paths: &mut Vec<PathBuf>, path: &Path) {
    paths.retain(|existing| existing != path);
}

pub(super) fn drain_stale_paths(paths: &mut Vec<PathBuf>) {
    if paths.is_empty() {
        return;
    }
    paths.retain(|path| !try_remove_tree(path));
}

fn cleanup_with_retries(path: &Path) -> bool {
    for _ in 0..50 {
        match remove_tree(path) {
            Ok(()) => return true,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return true,
            Err(e) if e.raw_os_error() == Some(libc::EBUSY) => {
                std::thread::sleep(std::time::Duration::from_millis(2))
            }
            Err(e) => {
                eprintln!("[zygote] remove {}: {e}", path.display());
                return true;
            }
        }
    }
    false
}

impl Drop for Cgroup {
    fn drop(&mut self) {
        if self.path.as_os_str().is_empty() {
            return;
        }
        if !cleanup_with_retries(&self.path) {
            eprintln!("[zygote] cgroup still busy: {}", self.path.display());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_dir_reclaims_stale_empty_directory() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("boxlite:reuse");
        fs::create_dir(&target).unwrap();

        create_dir_reclaiming_stale(&target).unwrap();
        assert!(target.is_dir());
    }

    #[test]
    fn create_dir_does_not_remove_non_empty_directory() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("boxlite:active");
        fs::create_dir(&target).unwrap();
        let sentinel = target.join("busy");
        fs::write(&sentinel, b"1").unwrap();

        let err = create_dir_reclaiming_stale(&target).unwrap_err();
        assert_ne!(err.kind(), io::ErrorKind::AlreadyExists);
        assert!(sentinel.exists());
    }

    #[test]
    fn drain_stale_paths_retains_busy_and_removes_cleared() {
        let dir = tempfile::tempdir().unwrap();
        let stale = dir.path().join("boxlite:stale");
        fs::create_dir(&stale).unwrap();
        let sentinel = stale.join("busy");
        fs::write(&sentinel, b"1").unwrap();

        let mut queue = vec![stale.clone()];
        drain_stale_paths(&mut queue);
        assert_eq!(queue, vec![stale.clone()]);
        assert!(stale.exists());

        fs::remove_file(&sentinel).unwrap();
        drain_stale_paths(&mut queue);
        assert!(queue.is_empty());
        assert!(!stale.exists());
    }

    #[test]
    fn defer_stale_path_deduplicates_and_clear_protects_recreated_subtree() {
        let dir = tempfile::tempdir().unwrap();
        let active = dir.path().join("boxlite:reused");
        let nested_child = active.join("nested");
        fs::create_dir_all(&nested_child).unwrap();

        let mut queue = Vec::new();
        defer_stale_path(&mut queue, active.clone());
        defer_stale_path(&mut queue, active.clone());
        assert_eq!(queue.len(), 1);

        clear_stale_path(&mut queue, &active);
        assert!(queue.is_empty());

        drain_stale_paths(&mut queue);
        assert!(active.is_dir());
        assert!(nested_child.is_dir());
    }

    #[test]
    fn ensure_root_subtree_control_handles_missing_and_present_controllers() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!ensure_root_subtree_control(dir.path()).unwrap());

        fs::write(dir.path().join("cgroup.controllers"), "cpu memory pids\n").unwrap();
        assert!(ensure_root_subtree_control(dir.path()).unwrap());
        assert_eq!(
            fs::read_to_string(dir.path().join("cgroup.subtree_control")).unwrap(),
            "+cpu +memory +pids"
        );
    }

    #[test]
    fn set_memory_max_writes_limit_and_propagates_errors() {
        let dir = tempfile::tempdir().unwrap();
        let cgroup_dir = dir.path().join("boxlite:resize");
        fs::create_dir(&cgroup_dir).unwrap();
        let fd = File::open(&cgroup_dir).unwrap();
        let cgroup = Cgroup {
            fd,
            path: cgroup_dir.clone(),
        };

        cgroup.set_memory_max(256 << 20).unwrap();
        assert_eq!(
            fs::read_to_string(cgroup_dir.join("memory.max")).unwrap(),
            (256u64 << 20).to_string()
        );

        cgroup.set_memory_max(512 << 20).unwrap();
        assert_eq!(
            fs::read_to_string(cgroup_dir.join("memory.max")).unwrap(),
            (512u64 << 20).to_string()
        );

        // Clean up regular file before Drop runs remove_tree on the directory.
        fs::remove_file(cgroup_dir.join("memory.max")).unwrap();
        drop(cgroup);

        let missing_dir = dir.path().join("boxlite:missing");
        let missing = Cgroup {
            fd: File::open(dir.path()).unwrap(),
            path: missing_dir,
        };
        let err = missing.set_memory_max(128 << 20).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
    }
}
