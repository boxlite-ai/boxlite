//! Prove that a detached sandbox is empty after its launcher exited.
//! Scans can outlive cancellation. Only the caller holding admission can signal.
use crate::BoxID;
use crate::runtime::layout::BoxFilesystemLayout;
use crate::util::{PidRecord, process_start_time};
use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{self, Error, ErrorKind};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::time::{Duration, Instant, sleep, timeout_at};

type Inode = (u64, u64);

fn inode(path: &Path) -> io::Result<Inode> {
    let meta = fs::metadata(path)?;
    Ok((meta.dev(), meta.ino()))
}

struct Sandbox {
    group: PathBuf,
    directory: Option<File>,
    mounts: [PathBuf; 2],
    mount_names: [Vec<u8>; 2],
    launcher: PidRecord,
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Member {
    pid: u32,
    started: u64,
    executable: Inode,
    shim: bool,
}

impl Sandbox {
    fn open(id: &BoxID, layout: &BoxFilesystemLayout, launcher: PidRecord) -> io::Result<Self> {
        let group = super::cgroup::cgroup_path(id.as_str());
        let directory = match File::open(&group) {
            Err(e) if e.kind() == ErrorKind::NotFound => None,
            result => Some(result?),
        };
        let mounts = [
            layout.tmp_dir().canonicalize()?,
            layout.logs_dir().canonicalize()?,
        ];
        Ok(Self {
            group,
            directory,
            mount_names: mounts.each_ref().map(|path| {
                let mut name = Vec::new();
                for &byte in path.as_os_str().as_encoded_bytes() {
                    match byte {
                        b' ' | b'\t' | b'\n' | b'\\' => {
                            name.extend(format!("\\{byte:03o}").bytes())
                        }
                        _ => name.push(byte),
                    }
                }
                name
            }),
            mounts,
            launcher,
        })
    }

    fn pinned(&self) -> io::Result<Option<PathBuf>> {
        let Some(directory) = &self.directory else {
            if self.group.try_exists()? {
                return Err(Error::other("new sandbox cgroup during cleanup"));
            }
            return Ok(None);
        };
        let pinned = PathBuf::from(format!("/proc/self/fd/{}", directory.as_raw_fd()));
        if inode(&pinned)? != inode(&self.group)? {
            return Err(Error::other("sandbox cgroup replaced"));
        }
        Ok(Some(pinned))
    }

    fn members(&self) -> io::Result<BTreeSet<u32>> {
        let Some(group) = self.pinned()? else {
            return Ok(BTreeSet::new());
        };
        let pids = fs::read_to_string(group.join("cgroup.procs"))?
            .lines()
            .map(|line| line.parse().map_err(Error::other))
            .collect::<io::Result<BTreeSet<u32>>>()?;
        let events = fs::read_to_string(group.join("cgroup.events"))?;
        let expected = if pids.is_empty() {
            "populated 0"
        } else {
            "populated 1"
        };
        if !events.lines().any(|line| line == expected) {
            return Err(Error::new(
                ErrorKind::WouldBlock,
                "inconsistent sandbox population",
            ));
        }
        Ok(pids)
    }

    // A failed cgroup join can leave the shim in its parent's group. Check
    // independent mount evidence even when cgroup.events says populated 0.
    fn inspect(&self, pid: u32, member: bool) -> io::Result<Option<Member>> {
        let proc = PathBuf::from(format!("/proc/{pid}"));
        if !member {
            // SAFETY: geteuid has no preconditions.
            let uid = unsafe { libc::geteuid() };
            if uid != 0 && proc.metadata()?.uid() != uid {
                return Ok(None);
            }
        }
        // Linux returns EINVAL for mountinfo while waitid(WNOWAIT) keeps the
        // exited launcher visible. A live process with unreadable mounts is unsafe.
        let info = match fs::read(proc.join("mountinfo")) {
            Err(e)
                if !member
                    && e.raw_os_error() == Some(libc::EINVAL)
                    && crate::util::process::is_process_zombie_linux(pid) =>
            {
                return Ok(None);
            }
            result => result?,
        };
        let mut mounted = [false; 2];
        for line in info.split(|&b| b == b'\n') {
            if let Some(target) = line.split(|&b| b == b' ').nth(4) {
                for (seen, name) in mounted.iter_mut().zip(&self.mount_names) {
                    *seen |= name == target;
                }
            }
        }
        match (member, mounted) {
            (false, [false, false]) => return Ok(None),
            (false, _) => {
                return Err(Error::other(format!(
                    "sandbox process {pid} outside cgroup"
                )));
            }
            (true, [true, true]) => {}
            _ => return Err(Error::other("missing sandbox bind mount")),
        }
        let started =
            process_start_time(pid).ok_or_else(|| Error::other("missing process identity"))?;
        if self.launcher.start_time.is_none_or(|time| started < time) {
            return Err(Error::other("unverified sandbox process age"));
        }
        let membership = fs::read_to_string(proc.join("cgroup"))?;
        let relative = membership
            .lines()
            .find_map(|line| line.strip_prefix("0::/"))
            .ok_or_else(|| Error::other("missing process cgroup"))?;
        if inode(&Path::new("/sys/fs/cgroup").join(relative))? != inode(&self.group)? {
            return Err(Error::other("sandbox membership changed"));
        }
        for path in &self.mounts {
            let inside = proc
                .join("root")
                .join(path.strip_prefix("/").map_err(Error::other)?);
            if inode(&inside)? != inode(path)? {
                return Err(Error::other("unverified sandbox bind mount"));
            }
        }
        let exe = proc.join("exe");
        let binary = fs::read_link(&exe)?;
        let shim = match binary.file_name().and_then(|s| s.to_str()) {
            Some("boxlite-shim") => true,
            Some("bwrap") => false,
            _ => return Err(Error::other("unexpected executable in sandbox")),
        };
        let executable = inode(&exe)?;
        if executable != inode(&binary)? || process_start_time(pid) != Some(started) {
            return Err(Error::other("sandbox process changed"));
        }
        Ok(Some(Member {
            pid,
            started,
            executable,
            shim,
        }))
    }

    fn scan(&self) -> io::Result<BTreeSet<Member>> {
        let members = self.members()?;
        let mut found = BTreeSet::new();
        for entry in fs::read_dir("/proc")? {
            let entry = entry?;
            let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
                continue;
            };
            match self.inspect(pid, members.contains(&pid)) {
                Ok(Some(process)) => {
                    found.insert(process);
                }
                Ok(None) => {}
                Err(e)
                    if matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ESRCH))
                        && !entry.path().try_exists()? => {}
                Err(e)
                    if matches!(
                        e.raw_os_error(),
                        Some(libc::EINVAL | libc::ENOENT | libc::ESRCH)
                    ) =>
                {
                    return Err(Error::new(
                        ErrorKind::WouldBlock,
                        format!("checking pid {pid}: {e}"),
                    ));
                }
                Err(e) => return Err(Error::other(format!("checking pid {pid}: {e}"))),
            }
        }
        if found.len() != members.len() || self.members()? != members {
            return Err(Error::new(
                ErrorKind::WouldBlock,
                "sandbox changed during scan",
            ));
        }
        Ok(found)
    }
}

fn pin(pid: u32) -> io::Result<OwnedFd> {
    // SAFETY: flags are zero. A successful syscall returns a new owned fd.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
    if fd < 0 {
        return Err(Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd as i32) })
}

fn terminate(fd: &OwnedFd) -> io::Result<()> {
    // SAFETY: the pidfd remains open and null requests ordinary SIGTERM delivery.
    let result = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            fd.as_raw_fd(),
            libc::SIGTERM,
            std::ptr::null::<libc::siginfo_t>(),
            0,
        )
    };
    if result < 0 {
        return Err(Error::last_os_error());
    }
    Ok(())
}

async fn scan(tree: &Arc<Sandbox>) -> io::Result<BTreeSet<Member>> {
    // Process exit can invalidate procfs entries before membership changes
    // become visible. Retry the whole scan against the same pinned directory.
    let mut retries = 3;
    loop {
        let tree = tree.clone();
        match tokio::task::spawn_blocking(move || tree.scan())
            .await
            .map_err(Error::other)?
        {
            Err(e) if retries > 0 && e.kind() == ErrorKind::WouldBlock => {
                retries -= 1;
                sleep(Duration::from_millis(30)).await;
            }
            result => return result,
        }
    }
}

pub(crate) async fn settle(
    id: &BoxID,
    layout: &BoxFilesystemLayout,
    launcher: PidRecord,
    current: impl Fn() -> bool,
) -> io::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(5);
    let grace = Duration::from_secs(3);
    let tree = Arc::new(Sandbox::open(id, layout, launcher)?);
    timeout_at(deadline, async {
        let initial = scan(&tree).await?;
        if initial.is_empty() {
            return Ok(());
        }
        let mut shims = initial.iter().filter(|m| m.shim);
        let Some(shim) = shims.next() else {
            return Err(Error::other("no surviving shim"));
        };
        if shims.next().is_some() {
            return Err(Error::other("ambiguous shim ownership"));
        }
        let signal = async {
            let fd = pin(shim.pid)?;
            if scan(&tree).await? != initial || !current() || Instant::now() + grace >= deadline {
                return Err(Error::other("sandbox changed before shutdown"));
            }
            terminate(&fd)
        }
        .await;
        if let Err(err) = signal {
            if err.raw_os_error() == Some(libc::ESRCH) && scan(&tree).await?.is_empty() {
                return Ok(());
            }
            return Err(err);
        }
        let until = Instant::now() + grace;
        while Instant::now() < until && !tree.members()?.is_empty() {
            sleep(Duration::from_millis(50)).await;
        }
        let remaining = scan(&tree).await?;
        if remaining.is_empty() {
            return Ok(());
        }
        if Instant::now() < until
            || !remaining.is_subset(&initial)
            || !current()
            || Instant::now() >= deadline
        {
            return Err(Error::other("unverified survivors after shutdown"));
        }
        let group = tree
            .pinned()?
            .ok_or_else(|| Error::other("missing sandbox group"))?;
        tracing::warn!(%id, "Forcing detached sandbox shutdown after grace period");
        fs::write(group.join("cgroup.kill"), "1")?;
        while !tree.members()?.is_empty() {
            sleep(Duration::from_millis(50)).await;
        }
        if !scan(&tree).await?.is_empty() {
            return Err(Error::other("sandbox still live"));
        }
        Ok(())
    })
    .await
    .map_err(|_| Error::other("sandbox cleanup timed out"))?
}
