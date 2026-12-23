//! Producers share a read lock. Only preference changes exclude them.
//! Uploader bookkeeping uses a separate lock, including during durable writes.
//! All paths used below are generated locally. No network work holds this lock.
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Serialize, de::DeserializeOwned};
use uuid::Uuid;

pub fn directory() -> io::Result<PathBuf> {
    let base = if cfg!(target_os = "macos") {
        dirs::data_dir().map(|path| path.join("BoxLite"))
    } else {
        dirs::state_dir().map(|path| path.join("boxlite"))
    };
    base.filter(|path| path.is_absolute())
        .map(|path| path.join("telemetry"))
        .ok_or_else(|| io::Error::other("no user state directory"))
}

pub(super) struct State {
    _lock: File,
    pub root: PathBuf,
}

pub(super) fn open_private(path: &Path) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .mode(0o600);
    match opts.open(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => opts.create(true).open(path),
        result => result,
    }
}

pub(super) fn read<T: DeserializeOwned>(path: &Path) -> io::Result<Option<T>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

// Publish immutable client data in a single rename. As with the counters,
// durability across power loss is best effort. Concurrent creators reuse the winner.
pub(super) fn publish(path: &Path, bytes: &[u8]) -> io::Result<bool> {
    let mut tmp = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
    tmp.write_all(bytes)?;
    match tmp.persist_noclobber(path) {
        Ok(_) => Ok(true),
        Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => Ok(false),
        Err(e) => Err(e.into()),
    }
}

pub(super) fn replace(path: &Path, record: &impl Serialize) -> io::Result<()> {
    let mut tmp = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
    tmp.write_all(&serde_json::to_vec(record)?)?;
    tmp.persist(path)?;
    Ok(())
}

pub(super) fn save(path: &Path, record: &impl Serialize) -> io::Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| io::Error::other("missing parent"))?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(&serde_json::to_vec(record)?)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path)?;
    File::open(dir)?.sync_all()
}

impl State {
    pub(super) fn prepare(root: &Path) -> io::Result<File> {
        let open = || {
            OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
                .open(root)
        };
        let dir = match open() {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(root)?;
                open()?
            }
            other => other?,
        };
        let meta = dir.metadata()?;
        // SAFETY: geteuid has no arguments or memory preconditions.
        if meta.mode() & 0o077 != 0 || meta.uid() != unsafe { libc::geteuid() } {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(dir)
    }

    pub fn producer(root: &Path) -> io::Result<Self> {
        Self::prepare(root)?;
        let file = open_private(&root.join("writers.lock"))?;
        file.try_lock_shared()?;
        Ok(Self {
            _lock: file,
            root: root.to_owned(),
        })
    }

    pub fn pause_writers(&self) -> io::Result<File> {
        let file = open_private(&self.root.join("writers.lock"))?;
        file.lock()?;
        Ok(file)
    }

    pub fn acquire(root: &Path) -> io::Result<Self> {
        Self::prepare(root)?;
        let file = open_private(&root.join("state.lock"))?;
        let start = Instant::now();
        loop {
            match file.try_lock() {
                Ok(()) => {
                    return Ok(Self {
                        _lock: file,
                        root: root.to_owned(),
                    });
                }
                Err(fs::TryLockError::WouldBlock)
                    if start.elapsed() < Duration::from_millis(250) =>
                {
                    std::thread::sleep(Duration::from_millis(1))
                }
                Err(std::fs::TryLockError::WouldBlock) => {
                    let _ = open_private(&root.join("dropped"));
                    return Err(io::Error::other("telemetry state busy"));
                }
                Err(e) => return Err(e.into()),
            }
        }
    }

    // One creator writes the immutable file. Shared waiters can all proceed
    // as soon as the creator publishes it, without forming a writer convoy.
    pub fn initialize(
        &self,
        path: &Path,
        create: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        let file = open_private(&self.root.join("init.lock"))?;
        if file.try_lock().is_err() {
            file.lock_shared()?;
            if path.try_exists()? {
                return Ok(());
            }
            file.unlock()?;
            file.lock()?;
        }
        if !path.try_exists()? {
            create()?;
        }
        Ok(())
    }

    pub fn identity(&self) -> io::Result<Uuid> {
        let path = self.root.join("identity.json");
        if let Some(id) = read::<Uuid>(&path)? {
            return Ok(id);
        }
        if self.root.join("pending").try_exists()? {
            return read(&path)?
                .ok_or_else(|| io::Error::other("missing identity for pending telemetry"));
        }
        publish(&path, &serde_json::to_vec(&Uuid::new_v4())?)?;
        read(&path)?.ok_or_else(|| io::Error::other("missing identity"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn one_identity_survives_contention_and_restart() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("state");
        let id = std::thread::scope(|s| {
            let tasks: Vec<_> = (0..8)
                .map(|_| s.spawn(|| State::acquire(&root).unwrap().identity().unwrap()))
                .collect();
            let ids: Vec<_> = tasks.into_iter().map(|task| task.join().unwrap()).collect();
            assert!(ids.iter().all(|id| *id == ids[0]));
            ids[0]
        });
        assert_eq!(State::acquire(&root).unwrap().identity().unwrap(), id);
        fs::create_dir(root.join("pending")).unwrap();
        fs::remove_file(root.join("identity.json")).unwrap();
        assert!(State::acquire(&root).unwrap().identity().is_err());
    }

    #[test]
    fn damaged_identity_and_symlink_are_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("state");
        let state = State::acquire(&root).unwrap();
        fs::write(root.join("identity.json"), b"bad").unwrap();
        assert!(state.identity().is_err());
        let alias = tmp.path().join("alias");
        std::os::unix::fs::symlink(&root, &alias).unwrap();
        assert!(State::acquire(&alias).is_err());
    }
}
