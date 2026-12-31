//! A guest-local OCI runner for BoxLite's resolved launch plans. All mutable
//! runtime state and cached namespace handles belong to the single-threaded zygote.

mod cgroup;
mod clone;
mod init;
mod process;
mod rootfs;
mod tenant;

use super::zygote::{BuildResult, CommandRejection};
use nix::sys::signal::Signal;
use nix::unistd::Pid;
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Write};
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};

pub(super) struct RunnerRegistry {
    entries: HashMap<String, Entry>,
    clone_support: clone::CloneSupport,
    root_pidns_fd: File,
    stale_cgroups: Vec<PathBuf>,
}

struct Entry {
    identity: process::Identity,
    ns: Namespaces,
    cgroup: Option<cgroup::Cgroup>,
    state: State,
}

enum State {
    Created(Pending),
    Running,
    Stopped,
}

struct Pending {
    start_gate_pipe: File,
    exec_notify_pipe: File,
}

struct Namespaces {
    pid: File,
    ipc: File,
    uts: File,
    cgroup: Option<File>,
    mnt: File,
    root: File,
}

impl Namespaces {
    fn open(init: &process::Identity, private_cgroup: bool) -> io::Result<Self> {
        let open = |path| File::open(init.proc_path(path));
        Ok(Self {
            pid: open("ns/pid")?,
            ipc: open("ns/ipc")?,
            uts: open("ns/uts")?,
            cgroup: private_cgroup.then(|| open("ns/cgroup")).transpose()?,
            mnt: open("ns/mnt")?,
            root: open("root")?,
        })
    }
}

pub(super) struct Spawned {
    pub pid: Pid,
    pub pty: Option<OwnedFd>,
}

pub(super) enum RunError {
    Failed(String),
    ChildFailure { pid: i32, may_have_run: bool },
    Rejected(CommandRejection),
}

impl From<io::Error> for RunError {
    fn from(error: io::Error) -> Self {
        Self::Failed(error.to_string())
    }
}

impl From<RunError> for BuildResult {
    fn from(error: RunError) -> Self {
        match error {
            RunError::ChildFailure { pid, may_have_run } => {
                Self::ChildFailure { pid, may_have_run }
            }
            RunError::Failed(error) => Self::Failed { error },
            RunError::Rejected(CommandRejection { message, exit_code }) => {
                Self::Rejected { message, exit_code }
            }
        }
    }
}

pub(crate) fn validate_id(id: &str) -> io::Result<()> {
    if id.is_empty()
        || id == "."
        || id == ".."
        || id.len() > 247
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.+".contains(&b))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid container ID: {id:?}"),
        ));
    }
    Ok(())
}

impl RunnerRegistry {
    pub(super) fn new() -> io::Result<Self> {
        Ok(Self {
            entries: HashMap::new(),
            clone_support: Default::default(),
            root_pidns_fd: File::open("/proc/self/ns/pid")?,
            stale_cgroups: Vec::new(),
        })
    }

    fn drain_stale_cgroups(&mut self) {
        cgroup::drain_stale_paths(&mut self.stale_cgroups);
    }

    pub(super) fn defer_stale_cgroup(&mut self, path: PathBuf) {
        cgroup::defer_stale_path(&mut self.stale_cgroups, path);
    }

    pub(super) fn clear_stale_cgroup(&mut self, path: &Path) {
        cgroup::clear_stale_path(&mut self.stale_cgroups, path);
    }

    pub(super) fn build_init(
        &mut self,
        spec: super::zygote::InitBuildSpec,
        fds: Vec<OwnedFd>,
    ) -> Result<Spawned, RunError> {
        self.drain_stale_cgroups();
        let id = spec.container_id.clone();
        let result = self.create_init(spec, fds);
        match &result {
            Ok(Spawned { pid, .. }) => {
                tracing::debug!(container_id = %id, %pid, "[zygote] init build");
            }
            Err(
                RunError::Failed(error)
                | RunError::Rejected(CommandRejection { message: error, .. }),
            ) if crate::boot_timing_enabled() => {
                eprintln!("[zygote] init build failed: container_id={id} error={error}");
            }
            Err(_) => {}
        }
        result
    }

    pub(super) fn build(
        &mut self,
        spec: super::zygote::BuildSpec,
        fds: Vec<OwnedFd>,
    ) -> Result<Spawned, RunError> {
        self.drain_stale_cgroups();
        if let Some(until) = spec.sync_until {
            if super::zygote::monotonic_ms() >= until {
                return Err(RunError::Failed("sync start expired".into()));
            }
            if self.status(&spec.container_id) == super::zygote::Status::Created {
                self.start(&spec.container_id)?;
            }
        }
        self.spawn_tenant(spec, fds)
    }

    pub(super) fn start(&mut self, id: &str) -> Result<(), RunError> {
        self.drain_stale_cgroups();
        let entry = self
            .entries
            .get_mut(id)
            .ok_or_else(|| RunError::Failed(format!("unknown container {id}")))?;
        if !entry.identity.is_alive() {
            entry.state = State::Stopped;
        }
        match std::mem::replace(&mut entry.state, State::Stopped) {
            State::Running => {
                entry.state = State::Running;
                Ok(())
            }
            State::Stopped => Err(RunError::Failed(format!("container {id} has stopped"))),
            State::Created(mut pending) => {
                pending.start_gate_pipe.write_all(&[1])?;
                drop(pending.start_gate_pipe);
                if let Err(error) = process::read_report(pending.exec_notify_pipe, "init exec") {
                    let _ = entry.identity.signal(Signal::SIGKILL);
                    if let Some(group) = &entry.cgroup {
                        let _ = group.kill();
                    }
                    return Err(error);
                }
                entry.state = State::Running;
                Ok(())
            }
        }
    }

    pub(super) fn set_cpu_quota(&mut self, id: &str, quota: u64) -> io::Result<()> {
        if !matches!(self.status(id), super::zygote::Status::Running) {
            return Err(io::Error::other("container is not running"));
        }
        let entry = &self.entries[id];
        let group = entry
            .cgroup
            .as_ref()
            .ok_or_else(|| io::Error::other("no container cgroup"))?;
        cpu_quota(group.path(), &entry.identity, quota)
    }

    pub(super) fn status(&mut self, id: &str) -> super::zygote::Status {
        use super::zygote::Status;
        self.drain_stale_cgroups();
        let Some(entry) = self.entries.get_mut(id) else {
            return Status::Stopped;
        };
        if !entry.identity.is_alive() {
            entry.state = State::Stopped;
        }
        match entry.state {
            State::Created(_) => Status::Created,
            State::Running => Status::Running,
            State::Stopped => Status::Stopped,
        }
    }

    pub(super) fn signal(&self, id: &str, force: bool) -> io::Result<()> {
        let Some(entry) = self.entries.get(id) else {
            return Ok(());
        };
        if force {
            // Killing PID 1 also kills all remaining members of its PID
            // namespace, even if a privileged workload moved to another cgroup.
            let result = entry.identity.signal(Signal::SIGKILL);
            if let Some(cgroup) = &entry.cgroup {
                cgroup.kill()?;
            }
            result
        } else {
            entry.identity.signal(Signal::SIGTERM)
        }
    }

    pub(super) fn set_memory_max(&mut self, id: &str, bytes: u64) -> Result<(), RunError> {
        self.drain_stale_cgroups();
        let entry = self.entries.get(id).map(|entry| entry.cgroup.as_ref());
        set_entry_memory_max(entry, id, bytes, cgroup::Cgroup::set_memory_max)
    }

    pub(super) fn remove(&mut self, id: &str) -> io::Result<()> {
        self.drain_stale_cgroups();
        let result = self.signal(id, true);
        if let Some(entry) = self.entries.remove(id) {
            if let Some(cgroup) = entry.cgroup {
                if let Some(stale_path) = cgroup.cleanup_or_defer() {
                    self.defer_stale_cgroup(stale_path);
                }
            }
        }
        result
    }
}

impl Drop for RunnerRegistry {
    fn drop(&mut self) {
        for id in self.entries.keys() {
            let _ = self.signal(id, true);
        }
    }
}

fn cpu_quota(dir: &Path, init: &process::Identity, quota: u64) -> io::Result<()> {
    let pid = init.pid.to_string();
    let check = || {
        if !init.is_alive()
            || !std::fs::read_to_string(dir.join("cgroup.procs"))?
                .lines()
                .any(|p| p == pid)
        {
            return Err(io::Error::other("init outside CPU cgroup"));
        }
        Ok(())
    };
    check()?;
    if !(12500..=6400000).contains(&quota) {
        return Err(io::Error::other("invalid CPU quota"));
    }
    std::fs::write(dir.join("cpu.max"), format!("{quota} 100000"))?;
    check()
}

fn set_entry_memory_max<C>(
    entry: Option<Option<&C>>,
    id: &str,
    bytes: u64,
    write: impl FnOnce(&C, u64) -> io::Result<()>,
) -> Result<(), RunError> {
    let cgroup = entry
        .ok_or_else(|| RunError::Failed(format!("container {id} not found")))?
        .ok_or_else(|| {
            RunError::Failed(format!("container {id} has no cgroup to update memory.max"))
        })?;
    write(cgroup, bytes)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn cpu_quota_requires_init_membership_before_writing() {
        let init = process::Identity::open(Pid::this(), None).unwrap();
        let group = tempfile::tempdir().unwrap();
        let dir = group.path();
        std::fs::write(dir.join("cpu.max"), "150000 100000").unwrap();
        std::fs::write(dir.join("cgroup.procs"), "").unwrap();
        let err = cpu_quota(dir, &init, 180000).unwrap_err();
        assert!(err.to_string().contains("outside CPU cgroup"));
        assert_eq!(
            std::fs::read_to_string(dir.join("cpu.max")).unwrap(),
            "150000 100000"
        );
        std::fs::write(dir.join("cgroup.procs"), init.pid.to_string()).unwrap();
        cpu_quota(dir, &init, 180000).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("cpu.max")).unwrap(),
            "180000 100000"
        );
    }

    #[test]
    fn set_entry_memory_max_handles_missing_no_cgroup_and_active_cgroup() {
        // Unknown container returns RunError::Failed("container ... not found").
        let missing = set_entry_memory_max::<()>(None, "ghost", 1024, |_, _| Ok(()));
        assert!(matches!(
            missing,
            Err(RunError::Failed(ref msg)) if msg.contains("not found")
        ));

        // Container without a cgroup returns RunError::Failed containing "has no cgroup".
        let no_cgroup = set_entry_memory_max::<()>(Some(None), "no-cg", 1024, |_, _| Ok(()));
        assert!(matches!(
            no_cgroup,
            Err(RunError::Failed(ref msg)) if msg.contains("has no cgroup")
        ));

        // Container with a cgroup delegates to the writer and propagates IO errors.
        let written = Cell::new(None);
        let ok = set_entry_memory_max(Some(Some(&written)), "with-cg", 2048, |slot, bytes| {
            slot.set(Some(bytes));
            Ok(())
        });
        assert!(ok.is_ok());
        assert_eq!(written.get(), Some(2048));

        let io_err = set_entry_memory_max(Some(Some(&written)), "with-cg", 4096, |_, _| {
            Err(io::Error::new(io::ErrorKind::PermissionDenied, "denied"))
        });
        assert!(matches!(
            io_err,
            Err(RunError::Failed(ref msg)) if msg.contains("denied")
        ));
    }
}
