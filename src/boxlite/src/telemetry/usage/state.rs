//! The private per-user directory and its small immutable files. Only the
//! flush thread, an uploader and the CLI touch it, never a recording call.
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use serde::{Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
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

// Publish immutable client data in a single rename. Durability across power
// loss is best effort. Concurrent creators reuse the winner.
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

/// Create the directory for this user only, or refuse one that others can use.
pub(super) fn prepare(root: &Path) -> io::Result<()> {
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
    Ok(())
}

// The first creator wins. A damaged file is an error, never a new value.
fn random(path: &Path) -> io::Result<Uuid> {
    if let Some(id) = read::<Uuid>(path)? {
        return Ok(id);
    }
    publish(path, &serde_json::to_vec(&Uuid::new_v4())?)?;
    read(path)?.ok_or_else(|| io::Error::other("missing telemetry identity"))
}

pub(super) fn identity(root: &Path) -> io::Result<Uuid> {
    random(&root.join("identity.json"))
}

/// A private random seed gives each user a different pseudonym, even for the
/// same public Box ID. Never put the seed or raw ID on the wire.
pub(super) struct Salt(Uuid);

impl Salt {
    pub fn load(root: &Path) -> io::Result<Self> {
        random(&root.join("salt.json")).map(Self)
    }

    pub fn reference(&self, namespace: &str, id: &str) -> Uuid {
        let hash = Sha256::new()
            .chain_update(self.0.as_bytes())
            .chain_update(namespace.as_bytes())
            .chain_update([0])
            .chain_update(id.as_bytes())
            .finalize();
        let mut bytes = [0; 16];
        bytes.copy_from_slice(&hash[..16]);
        uuid::Builder::from_random_bytes(bytes).into_uuid()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_identity_survives_contention_and_restart() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("state");
        prepare(&root).unwrap();
        let id = std::thread::scope(|s| {
            let tasks: Vec<_> = (0..8)
                .map(|_| s.spawn(|| identity(&root).unwrap()))
                .collect();
            let ids: Vec<_> = tasks.into_iter().map(|task| task.join().unwrap()).collect();
            assert!(ids.iter().all(|id| *id == ids[0]));
            ids[0]
        });
        assert_eq!(identity(&root).unwrap(), id);
    }

    #[test]
    fn damaged_identity_and_symlink_are_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("state");
        prepare(&root).unwrap();
        fs::write(root.join("identity.json"), b"bad").unwrap();
        assert!(identity(&root).is_err());
        let alias = tmp.path().join("alias");
        std::os::unix::fs::symlink(&root, &alias).unwrap();
        assert!(prepare(&alias).is_err());
    }

    #[test]
    fn references_are_stable_and_scoped() {
        let tmp = tempfile::tempdir().unwrap();
        let salt = Salt::load(tmp.path()).unwrap();
        let id = salt.reference("local", "original-box-id");
        assert_eq!(
            id,
            Salt::load(tmp.path())
                .unwrap()
                .reference("local", "original-box-id")
        );
        assert_ne!(id, salt.reference("cloud", "original-box-id"));
    }
}
