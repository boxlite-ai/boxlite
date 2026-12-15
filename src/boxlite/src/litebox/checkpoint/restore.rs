//! Restore receipt ownership and lifecycle fencing.
use super::{CLAIMED, READY, Token, directory, invalid, regular};
use crate::runtime::layout::BoxFilesystemLayout;
use crate::util::PidRecord;
use boxlite_shared::errors::BoxliteResult;
use std::path::Path;

#[derive(serde::Deserialize)]
enum Claim {
    DirectV1 {
        #[allow(dead_code, reason = "verified by RunningDisks::confirm in later PR")]
        run: Token,
        process: PidRecord,
    },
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
