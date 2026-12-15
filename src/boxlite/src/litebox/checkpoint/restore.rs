//! Single-use delivery authority. Only a direct child can be represented by
//! this record. Older claims carry no process-tree evidence and stay fenced.
use super::*;

struct Generation {
    path: PathBuf,
    file: File,
    len: u64,
    modified: SystemTime,
}

pub(crate) struct VerifiedRestore(Vec<Generation>);

impl VerifiedRestore {
    pub(super) fn pin(layout: &BoxFilesystemLayout) -> BoxliteResult<Self> {
        let dir = layout.checkpoint_dir();
        if RestoreOwner::read(layout.root())? != RestoreOwner::Ready {
            return Err(invalid());
        }
        let mut files = Vec::new();
        for path in [
            dir.join(READY),
            dir.join(VMSTATE_FILENAME),
            dir.join(GUEST_ROOTFS_FILENAME),
            layout.disk_path(),
        ] {
            let file = regular(&path)?;
            let metadata = file.metadata()?;
            files.push(Generation {
                path,
                file,
                len: metadata.len(),
                modified: metadata.modified()?,
            });
        }
        Ok(Self(files))
    }

    pub(super) fn check(&self) -> BoxliteResult<()> {
        for generation in &self.0 {
            let current = regular(&generation.path)?;
            let metadata = current.metadata()?;
            if identity(&current)? != identity(&generation.file)?
                || metadata.len() != generation.len
                || metadata.modified()? != generation.modified
            {
                return Err(invalid());
            }
        }
        Ok(())
    }

    /// Called synchronously with an open, still empty config pipe. The
    /// no-clobber claim takes precedence over READY, even after a DB failure.
    pub(crate) fn deliver(
        self,
        layout: &BoxFilesystemLayout,
        disks: LaunchDisks,
        pid: u32,
    ) -> BoxliteResult<RunningDisks> {
        let dir = layout.checkpoint_dir();
        directory(&dir)?;
        self.check()?;
        if disks.guest != dir.join(GUEST_ROOTFS_FILENAME) || !disks.bases.is_empty() {
            return Err(invalid());
        }
        let running = disks.bind(layout, pid)?;
        let tmp = tempfile::NamedTempFile::new_in(&dir)?;
        serde_json::to_writer(tmp.as_file(), &running.claim()).map_err(|_| invalid())?;
        tmp.as_file().sync_all()?;
        tmp.persist_noclobber(dir.join(CLAIMED))
            .map_err(|e| e.error)?;
        File::open(dir)?.sync_all()?;
        Ok(running)
    }
}

#[derive(serde::Serialize, serde::Deserialize, PartialEq)]
enum Claim {
    DirectV1 { run: Token, process: PidRecord },
}

impl RunningDisks {
    fn claim(&self) -> Claim {
        Claim::DirectV1 {
            run: self.disks.run,
            process: self.record,
        }
    }

    pub(crate) fn confirm(&self, layout: &BoxFilesystemLayout, pid: u32) -> BoxliteResult<()> {
        self.verify(layout, pid)?;
        directory(&layout.checkpoint_dir())?;
        if identity(&regular(&self.disks.guest)?)? != identity(&self.disks.vdb)?
            || read_claim(&layout.checkpoint_dir())? != self.claim()
        {
            return Err(invalid());
        }
        Ok(())
    }
}

fn read_claim(dir: &Path) -> BoxliteResult<Claim> {
    serde_json::from_reader(regular(&dir.join(CLAIMED))?).map_err(|_| invalid())
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum RestoreOwner {
    None,
    Ready,
    Live(PidRecord),
    Exited,
}

fn present(path: &Path) -> BoxliteResult<bool> {
    match path.symlink_metadata() {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

impl RestoreOwner {
    /// Unknown is an error, not evidence of absence. In particular, a stale
    /// shim.pid is neither a delivery record nor proof of a descendant's exit.
    pub(crate) fn read(home: &Path) -> BoxliteResult<Self> {
        let dir = BoxFilesystemLayout::checkpoint_dir_for(home);
        if !present(&dir)? {
            return Ok(Self::None);
        }
        directory(&dir)?;
        if !present(&dir.join(CLAIMED))? {
            return Ok(if present(&dir.join(READY))? {
                Self::Ready
            } else {
                Self::None
            });
        }
        let Claim::DirectV1 { process, .. } = read_claim(&dir)?;
        let pid = i32::try_from(process.pid).map_err(|_| invalid())?;
        if pid <= 0 || process.start_time.is_none() {
            return Err(invalid());
        }
        // SAFETY: positive PID and signal zero only query process existence.
        if unsafe { libc::kill(pid, 0) } != 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
                return Ok(Self::Exited);
            }
            return Err(invalid());
        }
        if crate::util::process_start_time(process.pid) != process.start_time {
            return Err(invalid());
        }
        if crate::util::process::is_process_zombie(process.pid) {
            return Ok(Self::Exited);
        }
        Ok(Self::Live(process))
    }

    pub(crate) fn require_inactive(home: &Path) -> BoxliteResult<()> {
        if matches!(Self::read(home)?, Self::Live(_)) {
            return Err(invalid());
        }
        Ok(())
    }
}
