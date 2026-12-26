//! The private per-user directory and its small immutable files. Only the
//! flush thread and the CLI touch it, never a recording call.
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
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

/// Create the directory for this user only. A directory the user made by hand
/// is closed to others. One that others can write is refused: its files, such
/// as a `config.json` naming another receiver, may not be the user's.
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
    if meta.mode() & 0o022 != 0 || meta.uid() != unsafe { libc::geteuid() } {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    if meta.mode() & 0o077 != 0 {
        dir.set_permissions(fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// What identifies this user, in `identity.json`. `installation_id` goes on
/// the wire. `salt` is a private seed that gives each user a different
/// pseudonym, even for the same public Box ID. Never put the seed or a raw ID
/// on the wire.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Identity {
    pub installation_id: Uuid,
    salt: Uuid,
}

impl Identity {
    /// The first creator wins. A damaged file is an error, never a new value.
    pub fn load(root: &Path) -> io::Result<Self> {
        let path = root.join("identity.json");
        if let Some(identity) = read(&path)? {
            return Ok(identity);
        }
        let new = Self {
            installation_id: Uuid::new_v4(),
            salt: Uuid::new_v4(),
        };
        publish(&path, &serde_json::to_vec(&new)?)?;
        read(&path)?.ok_or_else(|| io::Error::other("missing telemetry identity"))
    }

    pub fn reference(&self, namespace: &str, id: &str) -> Uuid {
        let hash = Sha256::new()
            .chain_update(self.salt.as_bytes())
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
        let identity = std::thread::scope(|s| {
            let tasks: Vec<_> = (0..8)
                .map(|_| s.spawn(|| Identity::load(&root).unwrap()))
                .collect();
            let all: Vec<_> = tasks.into_iter().map(|task| task.join().unwrap()).collect();
            assert!(all.iter().all(|identity| *identity == all[0]));
            all[0]
        });
        assert_eq!(Identity::load(&root).unwrap(), identity);
        assert_ne!(identity.installation_id, identity.salt);
        let file: serde_json::Value =
            serde_json::from_slice(&fs::read(root.join("identity.json")).unwrap()).unwrap();
        assert_eq!(file.as_object().unwrap().len(), 2);
        assert!(!root.join("salt.json").exists());
    }

    #[test]
    fn damaged_identity_and_symlink_are_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("state");
        prepare(&root).unwrap();
        fs::write(root.join("identity.json"), b"bad").unwrap();
        assert!(Identity::load(&root).is_err());
        assert_eq!(fs::read(root.join("identity.json")).unwrap(), b"bad");
        let alias = tmp.path().join("alias");
        std::os::unix::fs::symlink(&root, &alias).unwrap();
        assert!(prepare(&alias).is_err());
    }

    #[test]
    fn a_hand_made_directory_is_closed_and_a_shared_one_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let mode = |path: &Path| fs::metadata(path).unwrap().mode() & 0o777;
        // What `mkdir` gives a user who adds `config.json` before first use.
        let own = tmp.path().join("own");
        fs::create_dir(&own).unwrap();
        fs::set_permissions(&own, fs::Permissions::from_mode(0o755)).unwrap();
        prepare(&own).unwrap();
        assert_eq!(mode(&own), 0o700);
        for open in [0o775, 0o757, 0o777] {
            let shared = tmp.path().join(format!("shared-{open:o}"));
            fs::create_dir(&shared).unwrap();
            fs::set_permissions(&shared, fs::Permissions::from_mode(open)).unwrap();
            let err = prepare(&shared).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
            assert_eq!(mode(&shared), open);
        }
    }

    #[test]
    fn references_are_stable_and_scoped() {
        let tmp = tempfile::tempdir().unwrap();
        let identity = Identity::load(tmp.path()).unwrap();
        let id = identity.reference("local", "original-box-id");
        let again = Identity::load(tmp.path()).unwrap();
        assert_eq!(id, again.reference("local", "original-box-id"));
        assert_ne!(id, identity.reference("cloud", "original-box-id"));
        assert_ne!(id, identity.installation_id);
    }
}
