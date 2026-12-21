//! Shared child setup, status channels, command resolution and PID identity.

use super::super::spec::ProcessSpec;
use super::super::zygote::{recv_packet, send_packet, CommandRejection};
use super::RunError;
use crate::service::exec::exec_handle::PtyConfig;
use nix::errno::Errno;
use nix::fcntl::{fcntl, open, AtFlags, FcntlArg, OFlag};
use nix::libc;
use nix::mount::{mount, MsFlags};
use nix::sys::resource::{setrlimit, Resource};
use nix::sys::signal::Signal;
use nix::sys::socket::{socketpair, AddressFamily, SockFlag, SockType};
use nix::sys::stat::Mode;
use nix::unistd::{self, Gid, Pid, Uid};
use std::ffi::CString;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub(super) const EXEC_ACK: u8 = 1;
pub(super) const LAUNCH_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_REPORT_BYTES: usize = 64 * 1024;

pub(super) fn pipe() -> io::Result<(File, File)> {
    let (read, write) = unistd::pipe2(OFlag::O_CLOEXEC)?;
    Ok((read.into(), write.into()))
}

pub(super) fn child_exit(error: RunError, mut report: File) -> ! {
    // Setup and command errors use a typed channel, not stderr or string
    // matching. The notifier closes automatically on a successful execve.
    use super::super::zygote::BuildResult;
    let verdict = BuildResult::from(error);
    let code = match &verdict {
        BuildResult::Rejected { exit_code, .. } => *exit_code,
        _ => 1,
    };
    if let Ok(json) = serde_json::to_vec(&verdict) {
        let _ = report.write_all(&json);
    }
    unsafe { libc::_exit(code) }
}

pub(super) enum ReportError {
    TimedOut(RunError),
    Other(RunError),
}

impl ReportError {
    pub(super) fn is_timeout(&self) -> bool {
        matches!(self, Self::TimedOut(_))
    }

    pub(super) fn into_run_error(self) -> RunError {
        match self {
            Self::TimedOut(error) | Self::Other(error) => error,
        }
    }
}

pub(super) fn read_report(read: File, stage: &str) -> Result<(), RunError> {
    read_report_detailed(read, stage).map_err(ReportError::into_run_error)
}

pub(super) fn read_report_detailed(read: File, stage: &str) -> Result<(), ReportError> {
    read_report_with_timeout(read, stage, LAUNCH_TIMEOUT)
}

pub(super) fn read_report_with_timeout(
    mut read: File,
    stage: &str,
    timeout: Duration,
) -> Result<(), ReportError> {
    let flags = fcntl(read.as_raw_fd(), FcntlArg::F_GETFL)
        .map_err(|e| ReportError::Other(io::Error::from(e).into()))?;
    let nonblock = OFlag::from_bits_truncate(flags) | OFlag::O_NONBLOCK;
    fcntl(read.as_raw_fd(), FcntlArg::F_SETFL(nonblock))
        .map_err(|e| ReportError::Other(io::Error::from(e).into()))?;

    let deadline = Instant::now() + timeout;
    let mut bytes = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        loop {
            match read.read(&mut buf) {
                Ok(0) => return parse_report(&bytes, stage).map_err(ReportError::Other),
                Ok(n) => {
                    let remaining_cap = MAX_REPORT_BYTES.saturating_sub(bytes.len());
                    if n > remaining_cap {
                        return Err(ReportError::Other(RunError::Failed(format!(
                            "{stage} status message exceeded {MAX_REPORT_BYTES} bytes"
                        ))));
                    }
                    bytes.extend_from_slice(&buf[..n]);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(ReportError::Other(e.into())),
            }
        }

        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return Err(ReportError::TimedOut(timeout_error(stage, timeout)));
        };
        if remaining.is_zero() {
            return Err(ReportError::TimedOut(timeout_error(stage, timeout)));
        }
        let timeout_ms = (remaining.as_nanos().saturating_add(999_999) / 1_000_000)
            .clamp(1, libc::c_int::MAX as u128) as libc::c_int;
        let mut pfd = libc::pollfd {
            fd: read.as_raw_fd(),
            events: libc::POLLIN | libc::POLLHUP | libc::POLLERR,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(ReportError::Other(err.into()));
        }
        if rc == 0 {
            return Err(ReportError::TimedOut(timeout_error(stage, timeout)));
        }
    }
}

fn timeout_error(stage: &str, timeout: Duration) -> RunError {
    let duration = if timeout.as_secs() > 0 && timeout.subsec_nanos() == 0 {
        format!("{}s", timeout.as_secs())
    } else {
        format!("{}ms", timeout.as_millis())
    };
    RunError::Failed(format!("{stage} timed out after {duration}"))
}

fn parse_report(bytes: &[u8], stage: &str) -> Result<(), RunError> {
    // Writing EXEC_ACK immediately before the single execve syscall means that,
    // with CLONE_PARENT and async REAPER reaping, a fatal signal in the narrow
    // window at execve entry cannot be distinguished from an instant exit after
    // execve without intrusive ptrace(PTRACE_O_TRACEEXEC).
    match bytes {
        [] => Err(RunError::Failed(format!("{stage} exited before exec"))),
        [EXEC_ACK] => Ok(()),
        _ => {
            let payload = bytes.strip_prefix(&[EXEC_ACK]).unwrap_or(bytes);
            match serde_json::from_slice(payload) {
                Ok(super::super::zygote::BuildResult::Rejected { message, exit_code }) => {
                    Err(RunError::Rejected(CommandRejection { message, exit_code }))
                }
                Ok(super::super::zygote::BuildResult::Failed { error }) => {
                    Err(RunError::Failed(error))
                }
                _ => Err(RunError::Failed("invalid child status message".into())),
            }
        }
    }
}

pub(super) struct Stdio {
    fds: Vec<OwnedFd>,
    config: Option<PtyConfig>,
    terminal: Option<(OwnedFd, OwnedFd)>,
}

impl Stdio {
    pub(super) fn new(fds: Vec<OwnedFd>, config: Option<PtyConfig>) -> io::Result<Self> {
        let terminal = match (fds.len(), &config) {
            (3, None) => None,
            (0, Some(_)) => Some(socketpair(
                AddressFamily::Unix,
                SockType::SeqPacket,
                None,
                SockFlag::SOCK_CLOEXEC,
            )?),
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "expected three stdio fds or a PTY configuration",
                ));
            }
        };
        Ok(Self {
            fds,
            config,
            terminal,
        })
    }

    pub(super) fn keep_fds(&self, keep: &mut Vec<RawFd>) {
        keep.extend(self.fds.iter().map(AsRawFd::as_raw_fd));
        if let Some((_, child)) = &self.terminal {
            keep.push(child.as_raw_fd());
        }
    }

    pub(super) fn setup(
        &self,
        (uid, gid): (u32, u32),
        bind_init_console: bool,
    ) -> Result<(), RunError> {
        unistd::setsid().map_err(io::Error::from)?;
        if let Some((_, child)) = &self.terminal {
            let master = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open("/dev/pts/ptmx")?;
            let unlock = 0i32;
            if unsafe { libc::ioctl(master.as_raw_fd(), libc::TIOCSPTLCK, &unlock) } < 0 {
                return Err(io::Error::last_os_error().into());
            }
            // TIOCGPTPEER opens this master’s replica, independent of any
            // symlink or path replacement in the container's /dev.
            let fd = unsafe {
                libc::ioctl(
                    master.as_raw_fd(),
                    libc::TIOCGPTPEER,
                    libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC,
                )
            };
            if fd < 0 {
                return Err(io::Error::last_os_error().into());
            }
            let slave = unsafe { OwnedFd::from_raw_fd(fd) };
            if (uid, gid) != (0, 0) {
                unistd::fchown(
                    slave.as_raw_fd(),
                    Some(Uid::from_raw(uid)),
                    Some(Gid::from_raw(gid)),
                )
                .map_err(io::Error::from)?;
            }
            if bind_init_console {
                bind_console(&slave)?;
            }
            if unsafe { libc::ioctl(slave.as_raw_fd(), libc::TIOCSCTTY, 0) } < 0 {
                return Err(io::Error::last_os_error().into());
            }
            super::super::pty::initialize(&slave, self.config.as_ref().unwrap())
                .map_err(|e| RunError::Failed(e.to_string()))?;
            for index in 0..3 {
                dup(slave.as_raw_fd(), index)?;
            }
            send_packet(child.as_raw_fd(), &(), &[master.as_raw_fd()])
                .map_err(|e| RunError::Failed(e.to_string()))?;
        } else {
            // Save any source that dup2 could overwrite before all sources
            // have been copied, including a source already at its target.
            let mut moved = [None, None, None];
            for (slot, fd) in moved.iter_mut().zip(&self.fds) {
                if fd.as_raw_fd() < 3 {
                    let raw = fcntl(fd.as_raw_fd(), FcntlArg::F_DUPFD_CLOEXEC(3))
                        .map_err(io::Error::from)?;
                    *slot = Some(unsafe { OwnedFd::from_raw_fd(raw) });
                }
            }
            for (index, (fd, moved)) in self.fds.iter().zip(&moved).enumerate() {
                dup(moved.as_ref().unwrap_or(fd).as_raw_fd(), index as RawFd)?;
            }
        }
        Ok(())
    }

    pub(super) fn receive(self) -> Result<Option<OwnedFd>, RunError> {
        let Some((parent, child)) = self.terminal else {
            return Ok(None);
        };
        drop(child);
        let ((), mut fds) =
            recv_packet(parent.as_raw_fd(), 1).map_err(|e| RunError::Failed(e.to_string()))?;
        fds.pop()
            .map(Some)
            .ok_or_else(|| RunError::Failed("child did not return a PTY".into()))
    }
}

fn bind_console(slave: &OwnedFd) -> io::Result<()> {
    let path = "/dev/console";
    let console = match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            // A configured console device may already exist. Pin it without
            // opening the device or following a replacement symlink.
            let fd = open(
                path,
                OFlag::O_PATH | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
                Mode::empty(),
            )?;
            let file = unsafe { File::from_raw_fd(fd) };
            let kind = file.metadata()?.file_type();
            if !kind.is_file() && !kind.is_char_device() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid /dev/console mount target",
                ));
            }
            file
        }
        Err(error) => return Err(error),
    };
    let source = format!("/proc/self/fd/{}", slave.as_raw_fd());
    let target = format!("/proc/self/fd/{}", console.as_raw_fd());
    mount(
        Some(source.as_str()),
        target.as_str(),
        None::<&str>,
        MsFlags::MS_BIND,
        None::<&str>,
    )
    .map_err(|error| io::Error::other(format!("bind PTY to {path}: {error}")))
}

fn dup(from: RawFd, to: RawFd) -> io::Result<()> {
    unistd::dup2(from, to)?;
    Ok(())
}

/// Real close, not just CLOEXEC: a typed Rust workload may never execve.
/// Called only in a new child. Keep the caller's named setup descriptors.
pub(super) fn close_inherited(keep: &[RawFd]) -> io::Result<()> {
    let fds: Vec<_> = fs::read_dir("/proc/self/fd")?
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse::<RawFd>().ok())
        .collect();
    for fd in fds {
        if fd >= 3 && !keep.contains(&fd) {
            let _ = unistd::close(fd);
        }
    }
    Ok(())
}

pub(super) fn credentials(spec: &ProcessSpec) -> io::Result<()> {
    setrlimit(Resource::RLIMIT_NOFILE, 1_048_576, 1_048_576)?;
    spec.capabilities.apply(spec.uid, spec.gid)
}

pub(super) enum Workdir {
    Create,
    Existing,
}

pub(super) fn enter_workdir(cwd: &Path, policy: Workdir) -> io::Result<()> {
    let cwd = if cwd.as_os_str().is_empty() {
        Path::new("/")
    } else {
        cwd
    };
    let result = match unistd::chdir(cwd) {
        Err(Errno::ENOENT) if matches!(policy, Workdir::Create) => {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o755)
                .create(cwd)
                .map_err(|error| {
                    io::Error::new(error.kind(), format!("mkdir {}: {error}", cwd.display()))
                })?;
            unistd::chdir(cwd)
        }
        result => result,
    };
    result.map_err(|error| io::Error::other(format!("chdir {}: {error}", cwd.display())))
}

pub(super) struct Command {
    args: Vec<CString>,
    env: Vec<CString>,
    path: PathBuf,
}

fn rejected(program: &str, exit_code: i32) -> RunError {
    let reason = if exit_code == 127 {
        "not found in $PATH"
    } else {
        "does not have correct permissions"
    };
    RunError::Rejected(CommandRejection {
        message: format!("executable '{program}' {reason}"),
        exit_code,
    })
}

impl Command {
    pub(super) fn prepare(spec: &ProcessSpec) -> Result<Self, RunError> {
        Self::prepare_with_passwd(spec, Path::new("/etc/passwd"))
    }

    fn prepare_with_passwd(spec: &ProcessSpec, passwd_path: &Path) -> Result<Self, RunError> {
        let args = spec
            .args
            .iter()
            .map(|s| CString::new(s.as_bytes()))
            .collect::<Result<Vec<_>, _>>()
            .map_err(io::Error::from)?;
        let mut has_home = false;
        let mut env = Vec::with_capacity(spec.env.len() + 1);
        for (k, v) in &spec.env {
            if k.is_empty() || k.contains('=') {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid environment variable name",
                )
                .into());
            }
            let entry = CString::new(format!("{k}={v}")).map_err(io::Error::from)?;
            if k == "HOME" {
                if v.is_empty() {
                    continue;
                }
                has_home = true;
            }
            env.push(entry);
        }
        if !has_home {
            let home = crate::container::user_profile::home_dir_from_passwd(passwd_path, spec.uid);
            env.push(CString::new(format!("HOME={home}")).map_err(io::Error::from)?);
        }
        let program = spec.args.first().map(String::as_str).unwrap_or("");
        if program.is_empty() {
            return Err(rejected(program, 127));
        }
        let search_path = if program.contains('/') {
            "" // Try a pathname directly, without a PATH prefix.
        } else {
            spec.env.get("PATH").map_or("/bin:/usr/bin", String::as_str)
        };
        let mut denied = false;
        for dir in search_path.split(':') {
            let path = Path::new(dir).join(program);
            match fs::metadata(&path) {
                Ok(metadata) if metadata.is_file() => {
                    match unistd::faccessat(
                        None,
                        &path,
                        unistd::AccessFlags::X_OK,
                        AtFlags::AT_EACCESS,
                    ) {
                        Ok(()) => return Ok(Self { args, env, path }),
                        Err(Errno::EACCES | Errno::EPERM) => denied = true,
                        Err(Errno::ENOENT | Errno::ENOTDIR) => {}
                        Err(error) => return Err(io::Error::from(error).into()),
                    }
                }
                Ok(_) => denied = true,
                Err(e) if matches!(e.raw_os_error(), Some(libc::EACCES | libc::EPERM)) => {
                    denied = true
                }
                Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ENOTDIR)) => {}
                Err(e) => return Err(e.into()),
            }
        }
        Err(rejected(program, if denied { 126 } else { 127 }))
    }

    pub(super) fn exec(self) -> RunError {
        let program = self.args[0].to_string_lossy();
        let executable = match CString::new(self.path.as_os_str().as_bytes()) {
            Ok(path) => path,
            Err(error) => return io::Error::from(error).into(),
        };
        match unistd::execve(&executable, &self.args, &self.env) {
            Err(Errno::EACCES | Errno::EPERM | Errno::ENOEXEC | Errno::EISDIR) => {
                rejected(&program, 126)
            }
            Err(Errno::ENOENT | Errno::ENOTDIR) => rejected(&program, 127),
            Err(error) => io::Error::from(error).into(),
            Ok(never) => match never {},
        }
    }
}

pub(super) struct Identity {
    pub pid: Pid,
    pidfd: Option<OwnedFd>,
    proc: File,
}

pub(super) fn signal_pidfd(pidfd: &OwnedFd, signal: Signal) -> io::Result<()> {
    let result = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            pidfd.as_raw_fd(),
            signal as i32,
            std::ptr::null::<libc::siginfo_t>(),
            0u32,
        )
    };
    if result == 0 || Errno::last() == Errno::ESRCH {
        return Ok(());
    }
    Err(io::Error::last_os_error())
}

impl Identity {
    pub(super) fn open(pid: Pid, pidfd: Option<OwnedFd>) -> io::Result<Self> {
        let proc = File::open(format!("/proc/{pid}"))?;
        let pidfd = pidfd.or_else(|| {
            let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid.as_raw(), 0u32) };
            (fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(fd as RawFd) })
        });
        let identity = Self { pid, pidfd, proc };
        if !identity.is_alive() {
            return Err(io::Error::from_raw_os_error(libc::ESRCH));
        }
        Ok(identity)
    }

    pub(super) fn proc_path(&self, path: &str) -> PathBuf {
        PathBuf::from(format!("/proc/self/fd/{}/{path}", self.proc.as_raw_fd()))
    }

    pub(super) fn is_alive(&self) -> bool {
        if let Some(pidfd) = &self.pidfd {
            let mut poll = libc::pollfd {
                fd: pidfd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            loop {
                match unsafe { libc::poll(&mut poll, 1, 0) } {
                    0 => return true,
                    n if n < 0 && Errno::last() == Errno::EINTR => continue,
                    _ => return false,
                }
            }
        }
        fs::read(self.proc_path("stat"))
            .ok()
            .and_then(|raw| {
                crate::service::exec::process_instance::stat_fields(&raw)?
                    .next()
                    .map(|state| !matches!(state, "Z" | "X" | "x"))
            })
            .unwrap_or(false)
    }

    pub(super) fn signal(&self, signal: Signal) -> io::Result<()> {
        if let Some(pidfd) = &self.pidfd {
            match signal_pidfd(pidfd, signal) {
                Ok(()) => return Ok(()),
                Err(error) if error.raw_os_error() == Some(libc::ENOSYS) => {}
                Err(error) => return Err(error),
            }
        }
        if !self.is_alive() {
            return Ok(());
        }
        match nix::sys::signal::kill(self.pid, signal) {
            Ok(()) | Err(Errno::ESRCH) => Ok(()),
            Err(e) => Err(e.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::container::spec::resolve_user;
    use std::os::unix::fs::{symlink, PermissionsExt};

    #[test]
    fn init_creates_missing_workdir_but_exec_requires_it() {
        // Keep cwd and umask local to this test thread.
        nix::sched::unshare(nix::sched::CloneFlags::CLONE_FS).unwrap();
        nix::sys::stat::umask(Mode::empty());
        let root = tempfile::tempdir().unwrap();
        let parent = root.path().join("workspace");
        let cwd = parent.join("project");
        let error = enter_workdir(&cwd, Workdir::Existing).unwrap_err();
        assert!(error.to_string().contains("ENOENT"));
        assert!(!parent.exists());

        enter_workdir(&cwd, Workdir::Create).unwrap();
        assert_eq!(std::env::current_dir().unwrap(), cwd);
        for dir in [&parent, &cwd] {
            assert_eq!(
                fs::metadata(dir).unwrap().permissions().mode() & 0o777,
                0o755
            );
        }
        fs::write("output", "ok").unwrap();
        fs::set_permissions(&cwd, fs::Permissions::from_mode(0o710)).unwrap();
        enter_workdir(&cwd, Workdir::Create).unwrap();
        assert_eq!(
            fs::metadata(&cwd).unwrap().permissions().mode() & 0o777,
            0o710
        );
        assert_eq!(fs::read_to_string(cwd.join("output")).unwrap(), "ok");
    }

    #[test]
    fn init_reports_unusable_workdir() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("file");
        fs::write(&file, "content").unwrap();
        let error = enter_workdir(&file, Workdir::Create).unwrap_err();
        assert!(error.to_string().contains("ENOTDIR"));

        if !Uid::effective().is_root() {
            fs::set_permissions(root.path(), fs::Permissions::from_mode(0o555)).unwrap();
            let cwd = root.path().join("denied");
            let error = enter_workdir(&cwd, Workdir::Create).unwrap_err();
            fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
            assert!(error.to_string().contains(&cwd.display().to_string()));
            assert!(!cwd.exists());
        }
    }

    #[test]
    fn reserved_uid_and_gid_are_rejected() {
        let root = tempfile::tempdir().unwrap();
        let etc = root.path().join("etc");
        fs::create_dir(&etc).unwrap();
        fs::write(
            etc.join("passwd"),
            "baduid:x:4294967295:1000::/:/bin/sh\nbadgid:x:1000:4294967295::/:/bin/sh\n",
        )
        .unwrap();
        fs::write(etc.join("group"), "badgroup:x:4294967295:\n").unwrap();
        let root = root.path().to_str().unwrap();
        let accepted: Vec<_> = [
            "4294967295",
            "0:4294967295",
            "baduid",
            "badgid",
            "1000",
            "0:badgroup",
        ]
        .into_iter()
        .filter_map(|user| resolve_user(root, user).ok().map(|ids| (user, ids)))
        .collect();
        assert!(accepted.is_empty(), "accepted reserved IDs: {accepted:?}");
        assert_eq!(
            resolve_user(root, "4294967294:4294967294").unwrap(),
            (u32::MAX - 1, u32::MAX - 1)
        );
    }

    #[test]
    fn path_reports_rejections_and_stops_at_first_executable() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path();
        let candidate = path.join("workload");
        let mut spec = ProcessSpec {
            args: vec!["workload".into()],
            env: [("PATH".into(), path.display().to_string())].into(),
            cwd: path.into(),
            uid: 0,
            gid: 0,
            capabilities: Default::default(),
        };
        let rejection = |spec: &ProcessSpec| match Command::prepare(spec) {
            Err(RunError::Rejected(rejection)) => rejection.exit_code,
            _ => panic!("expected a command rejection"),
        };
        assert_eq!(rejection(&spec), 127);
        fs::write(&candidate, "").unwrap();
        fs::set_permissions(&candidate, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(rejection(&spec), 126);

        fs::set_permissions(&candidate, fs::Permissions::from_mode(0o755)).unwrap();
        let looping = path.join("loop");
        symlink("loop", &looping).unwrap();
        spec.env.insert(
            "PATH".into(),
            format!("{}:{}", path.display(), looping.display()),
        );
        assert!(
            Command::prepare(&spec).is_ok(),
            "later ELOOP must not override a PATH hit"
        );
    }

    #[test]
    fn read_report_rejects_empty_eof_as_pre_exec_death() {
        let (read, write) = pipe().unwrap();
        drop(write);
        match read_report(read, "tenant exec") {
            Err(RunError::Failed(msg)) => assert!(msg.contains("exited before exec"), "{msg}"),
            _ => panic!("expected Failed"),
        }
    }

    #[test]
    fn read_report_accepts_exec_ack_eof() {
        let (read, mut write) = pipe().unwrap();
        write.write_all(&[EXEC_ACK]).unwrap();
        drop(write);
        assert!(read_report(read, "tenant exec").is_ok());
    }

    #[test]
    fn read_report_parses_rejection_after_exec_ack() {
        use super::super::super::zygote::BuildResult;
        let (read, mut write) = pipe().unwrap();
        write.write_all(&[EXEC_ACK]).unwrap();
        let json = serde_json::to_vec(&BuildResult::Rejected {
            message: "permission denied".into(),
            exit_code: 126,
        })
        .unwrap();
        write.write_all(&json).unwrap();
        drop(write);
        match read_report(read, "tenant exec") {
            Err(RunError::Rejected(rejection)) => {
                assert_eq!(rejection.exit_code, 126);
                assert_eq!(rejection.message, "permission denied");
            }
            _ => panic!("expected Rejected"),
        }
    }

    #[test]
    fn read_report_parses_failed_without_exec_ack() {
        use super::super::super::zygote::BuildResult;
        let (read, mut write) = pipe().unwrap();
        let json = serde_json::to_vec(&BuildResult::Failed {
            error: "start gate closed".into(),
        })
        .unwrap();
        write.write_all(&json).unwrap();
        drop(write);
        match read_report(read, "init exec") {
            Err(RunError::Failed(msg)) => assert_eq!(msg, "start gate closed"),
            _ => panic!("expected Failed"),
        }
    }

    #[test]
    fn read_report_with_timeout_returns_timed_out_when_writer_stays_open() {
        let (read, _write) = pipe().unwrap();
        let err = read_report_with_timeout(read, "tenant exec", Duration::from_millis(50))
            .expect_err("expected timeout error");
        assert!(err.is_timeout());
        match err.into_run_error() {
            RunError::Failed(msg) => assert!(msg.contains("timed out"), "{msg}"),
            _ => panic!("expected Failed timeout"),
        }
    }

    #[test]
    fn read_report_detailed_marks_non_timeout_errors_as_not_timed_out() {
        let (read, write) = pipe().unwrap();
        drop(write);
        let err = read_report_detailed(read, "tenant exec").expect_err("expected pre-exec error");
        assert!(!err.is_timeout());
    }

    fn executable_fixture() -> (tempfile::TempDir, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let exe = root.path().join("workload");
        fs::write(&exe, "").unwrap();
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
        (root, exe)
    }

    fn home_entries(command: &Command) -> Vec<String> {
        command
            .env
            .iter()
            .filter_map(|entry| {
                let s = entry.to_str().unwrap();
                s.starts_with("HOME=").then(|| s.to_string())
            })
            .collect()
    }

    fn process_spec(root: &Path, uid: u32, home: Option<&str>) -> ProcessSpec {
        let mut env = std::collections::HashMap::from([
            ("PATH".into(), root.display().to_string()),
            ("FOO".into(), "bar".into()),
        ]);
        if let Some(home) = home {
            env.insert("HOME".into(), home.into());
        }
        ProcessSpec {
            args: vec!["workload".into()],
            env,
            cwd: root.into(),
            uid,
            gid: uid,
            capabilities: Default::default(),
        }
    }

    fn prepare_ok(spec: &ProcessSpec, passwd_path: &Path) -> Command {
        match Command::prepare_with_passwd(spec, passwd_path) {
            Ok(command) => command,
            Err(RunError::Failed(msg)) => panic!("expected ok, got Failed({msg})"),
            Err(RunError::Rejected(r)) => {
                panic!("expected ok, got Rejected({}, {})", r.exit_code, r.message)
            }
        }
    }

    #[test]
    fn prepare_populates_missing_and_empty_home_without_overwriting_custom() {
        let (root, _) = executable_fixture();
        let passwd = root.path().join("passwd");
        fs::write(
            &passwd,
            "root:x:0:0:root:/root:/bin/sh\napp:x:1000:1000::/home/app:/bin/sh\n",
        )
        .unwrap();

        let root_cmd = prepare_ok(&process_spec(root.path(), 0, None), &passwd);
        assert_eq!(home_entries(&root_cmd), vec!["HOME=/root"]);

        let app_cmd = prepare_ok(&process_spec(root.path(), 1000, None), &passwd);
        assert_eq!(home_entries(&app_cmd), vec!["HOME=/home/app"]);

        let custom_cmd = prepare_ok(
            &process_spec(root.path(), 1000, Some("/custom/home")),
            &passwd,
        );
        assert_eq!(home_entries(&custom_cmd), vec!["HOME=/custom/home"]);

        let empty_cmd = prepare_ok(&process_spec(root.path(), 1000, Some("")), &passwd);
        assert_eq!(home_entries(&empty_cmd), vec!["HOME=/home/app"]);
    }

    #[test]
    fn prepare_falls_back_to_root_dir_when_uid_or_passwd_missing() {
        let (root, _) = executable_fixture();
        let passwd = root.path().join("passwd");
        fs::write(&passwd, "root:x:0:0:root:/root:/bin/sh\n").unwrap();

        let unknown_cmd = prepare_ok(&process_spec(root.path(), 2000, None), &passwd);
        assert_eq!(home_entries(&unknown_cmd), vec!["HOME=/"]);

        let missing = root.path().join("does-not-exist");
        let missing_cmd = prepare_ok(&process_spec(root.path(), 0, None), &missing);
        assert_eq!(home_entries(&missing_cmd), vec!["HOME=/"]);
    }

    #[test]
    fn prepare_sets_home_for_init_and_exec_specs() {
        use crate::container::spec::{init_spec, ContainerCgroup, ContainerDevices, MountOverride};

        let (root, _) = executable_fixture();
        let passwd = root.path().join("passwd");
        fs::write(
            &passwd,
            "root:x:0:0:root:/root:/bin/sh\nworker:x:1001:1001::/home/worker:/bin/sh\n",
        )
        .unwrap();

        let sys = MountOverride {
            source: "sysfs".into(),
            options: Vec::new(),
        };
        let init = init_spec(
            root.path(),
            process_spec(root.path(), 0, None),
            &[],
            &sys,
            root.path(),
            &[],
            &ContainerDevices::default(),
            ContainerCgroup::default(),
        );
        let init_cmd = prepare_ok(&init.process, &passwd);
        assert_eq!(home_entries(&init_cmd), vec!["HOME=/root"]);

        let exec_spec = process_spec(root.path(), 1001, Some(""));
        let exec_cmd = prepare_ok(&exec_spec, &passwd);
        assert_eq!(home_entries(&exec_cmd), vec!["HOME=/home/worker"]);
    }
}
