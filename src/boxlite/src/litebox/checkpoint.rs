//! Runtime-owned disk generations and the blocking pause transaction.
use boxlite_shared::errors::{BoxliteError, BoxliteResult};
use std::fs::File;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

fn invalid() -> BoxliteError {
    BoxliteError::InvalidState("unverified VM checkpoint generation".into())
}

fn regular(path: &Path) -> BoxliteResult<File> {
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(invalid());
    }
    Ok(file)
}

fn directory(path: &Path) -> BoxliteResult<()> {
    if !path.symlink_metadata()?.is_dir() {
        return Err(invalid());
    }
    Ok(())
}

pub(crate) const READY: &str = "restore.ready";
pub(crate) const CLAIMED: &str = "restore.claimed";
pub(crate) type Token = [u8; 16];

mod restore;
pub(crate) use restore::RestoreOwner;

/// A stale whole-row database write cannot resurrect a consumed receipt.
#[cfg(test)]
pub(crate) fn claim_restore(
    layout: &crate::runtime::layout::BoxFilesystemLayout,
) -> BoxliteResult<()> {
    let dir = layout.checkpoint_dir();
    if dir.join(CLAIMED).try_exists()? {
        return Err(invalid());
    }
    std::fs::rename(dir.join(READY), dir.join(CLAIMED))?;
    File::open(dir)?.sync_all()?;
    Ok(())
}
