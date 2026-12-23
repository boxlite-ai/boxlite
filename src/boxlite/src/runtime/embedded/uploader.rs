//! Resolve the uploader without initializing the VM runtime cache.
use super::{EmbeddedRuntime, MANIFEST};
use crate::runtime::constants::filenames::TELEMETRY_UPLOADER as NAME;
use std::{
    fs::{self, File},
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

pub(crate) fn resolve() -> Option<PathBuf> {
    let (_, _, bytes) = MANIFEST.iter().find(|(name, _, _)| *name == NAME)?;
    let full = EmbeddedRuntime::versioned_dir().ok()?;
    let existing = full.join(NAME);
    if full.join(".complete").is_file() && usable(&existing, bytes.len()).ok()? {
        return Some(existing);
    }

    let parent = full.parent()?.with_file_name("uploaders");
    cached(&parent, full.file_name()?, bytes).ok()
}

fn private_dir(dir: &Path) -> io::Result<()> {
    match fs::DirBuilder::new().mode(0o700).create(dir) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        result => result?,
    }
    let meta = fs::symlink_metadata(dir)?;
    // SAFETY: geteuid has no arguments or memory preconditions.
    if !meta.is_dir() || meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o077 != 0 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

fn usable(path: &Path, len: usize) -> io::Result<bool> {
    let meta = match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        result => result?,
    };
    // Never replace an untrusted entry, even when it has the wrong size.
    // SAFETY: geteuid has no arguments or memory preconditions.
    if !meta.is_file() || meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o7777 != 0o700
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(meta.len() == len as u64)
}

fn cached(parent: &Path, version: &std::ffi::OsStr, bytes: &[u8]) -> io::Result<PathBuf> {
    private_dir(parent)?;
    // Publishers can run together. Only a stale-cache sweep takes the
    // exclusive lock. A paused cleaner must not stall a business call.
    let guard = File::open(parent)?;
    let start = Instant::now();
    loop {
        match guard.try_lock_shared() {
            Ok(()) => break,
            Err(fs::TryLockError::WouldBlock) if start.elapsed() < Duration::from_millis(1) => {
                std::thread::sleep(Duration::from_micros(50));
            }
            Err(e) => return Err(e.into()),
        }
    }
    let cache = EmbeddedRuntime {
        dir: parent.join(version),
    };
    private_dir(&cache.dir)?;
    let path = cache.dir.join(NAME);
    let ready = usable(&path, bytes.len())?;

    // Only retention uses this stamp. The executable itself signals readiness.
    let stamp = cache.dir.join(".complete");
    match File::create_new(&stamp) {
        Ok(mut file) => file.write_all(EmbeddedRuntime::stamp_body().as_bytes())?,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            filetime::set_symlink_file_times(
                &stamp,
                filetime::FileTime::now(),
                filetime::FileTime::now(),
            )?;
        }
        Err(e) => return Err(e),
    }
    if !ready {
        let mut file = tempfile::Builder::new()
            .prefix(".partial-")
            .tempfile_in(&cache.dir)?;
        file.write_all(bytes)?;
        file.as_file()
            .set_permissions(fs::Permissions::from_mode(0o700))?;
        // Close before publication so another client can immediately exec it.
        let staging = file.into_temp_path();
        if !usable(&path, bytes.len())? {
            staging.persist(&path).map_err(|e| e.error)?;
        }
    }
    guard.unlock()?;
    if guard.try_lock().is_ok() {
        // No publisher owns a staging file now, even in another process.
        if let Ok(entries) = fs::read_dir(&cache.dir) {
            for entry in entries.flatten() {
                if entry
                    .file_name()
                    .as_encoded_bytes()
                    .starts_with(b".partial-")
                {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
        cache.cleanup_stale();
    }
    Ok(path)
}
