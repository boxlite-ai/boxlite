//! Local immutable artifacts. A version names a fixed manifest, independent of where its bytes live.
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use boxlite_shared::errors::{BoxliteError, BoxliteResult};
use parking_lot::Mutex;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::db::{Database, db_err};

#[cfg(test)]
mod tests;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct BoundImageConfig {
    pub config: crate::images::ContainerImageConfig,
    pub resolved: Option<crate::images::ResolvedImage>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ArtifactVersion {
    pub scope: String,
    pub version: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct ContentId(String);

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Member {
    content: ContentId,
    size: u64,
    format: String,
}

pub(crate) struct StagedMember<'a> {
    pub role: &'a str,
    pub format: &'a str,
    pub path: &'a Path,
}

type Manifest = BTreeMap<String, Member>;

/// File descriptions hold shared locks until the caller finishes using every member.
#[derive(Debug)]
pub(crate) struct ReadLease {
    pub version: ArtifactVersion,
    files: BTreeMap<String, (PathBuf, File)>,
}

impl ReadLease {
    pub fn path(&self, role: &str) -> BoxliteResult<&Path> {
        self.files
            .get(role)
            .map(|(path, _)| path.as_path())
            .ok_or_else(|| {
                BoxliteError::Storage(format!("Immutable artifact has no {role} member"))
            })
    }
}

// A fast hit must identify the inode whose actual bytes were previously verified.
#[derive(PartialEq, Eq)]
struct FileStamp(u64, u64, u64, i64, i64);

impl FileStamp {
    fn of(file: &File) -> io::Result<Self> {
        let m = file.metadata()?;
        Ok(Self(m.dev(), m.ino(), m.len(), m.ctime(), m.ctime_nsec()))
    }
}

#[derive(Clone)]
pub(crate) struct ImmutableCache {
    root: PathBuf,
    db: Database,
    verified: Arc<Mutex<HashMap<PathBuf, FileStamp>>>,
}

impl ImmutableCache {
    pub fn new(root: PathBuf, db: Database) -> Self {
        Self {
            root,
            db,
            verified: Default::default(),
        }
    }

    fn directory(&self, version: &ArtifactVersion) -> PathBuf {
        self.root
            .join(hex::encode(Sha256::digest(version.scope.as_bytes())))
    }

    fn manifest(&self, key: &ArtifactVersion) -> BoxliteResult<Option<Manifest>> {
        let encoded: Option<String> = db_err!(
            self.db
                .conn()
                .query_row(
                    "SELECT members FROM immutable_artifact WHERE scope=?1 AND version=?2",
                    params![key.scope, key.version],
                    |row| row.get(0)
                )
                .optional()
        )?;
        encoded
            .map(|s| serde_json::from_str(&s).map_err(|e| BoxliteError::Database(e.to_string())))
            .transpose()
    }

    /// Reopen the published version. Missing local bytes can be materialized again by the producer.
    pub fn acquire(&self, key: &ArtifactVersion) -> BoxliteResult<Option<ReadLease>> {
        let Some(members) = self.manifest(key)? else {
            return Ok(None);
        };
        if members.is_empty() {
            return Err(BoxliteError::Database("Empty immutable manifest".into()));
        }
        let directory = self.directory(key);
        let mut files = BTreeMap::new();
        for (role, member) in members {
            if member.content.0.len() != 64
                || !member.content.0.bytes().all(|b| b.is_ascii_hexdigit())
            {
                return Err(BoxliteError::Database(
                    "Invalid cached content digest".into(),
                ));
            }
            let path = directory.join(&member.content.0);
            let file = match open_regular(&path) {
                Ok(file) => file,
                Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(e.into()),
            };
            lock_file(&file, libc::LOCK_SH)?;
            let stamp = FileStamp::of(&file)?;
            if stamp.2 != member.size || file.metadata()?.permissions().mode() & 0o222 != 0 {
                return Err(BoxliteError::Storage(format!(
                    "Invalid local immutable member {role}"
                )));
            }
            let known = self.verified.lock().get(&path) == Some(&stamp);
            if !known {
                if hash_file(&file)? != member.content || FileStamp::of(&file)? != stamp {
                    return Err(BoxliteError::Storage(format!(
                        "Digest mismatch for local immutable member {role}"
                    )));
                }
                self.verified.lock().insert(path.clone(), stamp);
            }
            files.insert(role, (path, file));
        }
        db_err!(self.db.conn().execute(
            "UPDATE immutable_artifact SET last_used=unixepoch() WHERE scope=?1 AND version=?2",
            params![key.scope, key.version]
        ))?;
        Ok(Some(ReadLease {
            version: key.clone(),
            files,
        }))
    }

    /// Producers own the staged files exclusively until publication completes.
    pub fn publish(
        &self,
        key: &ArtifactVersion,
        input: &[StagedMember<'_>],
    ) -> BoxliteResult<ReadLease> {
        let mut members = Manifest::new();
        if input.is_empty() {
            return Err(BoxliteError::InvalidArgument(
                "Immutable artifacts require members".into(),
            ));
        }
        for staged in input {
            let file = open_regular(staged.path)?;
            let member = Member {
                content: hash_file(&file)?,
                size: file.metadata()?.len(),
                format: staged.format.into(),
            };
            if members.insert(staged.role.into(), member).is_some() {
                return Err(BoxliteError::InvalidArgument(format!(
                    "Duplicate immutable member {}",
                    staged.role
                )));
            }
        }
        let directory = self.directory(key);
        fs::create_dir_all(&directory)?;
        let publication = File::open(&directory)?;
        lock_file(&publication, libc::LOCK_EX)?;
        if self.manifest(key)?.is_some_and(|old| old != members) {
            return Err(version_conflict());
        }
        let mut pending = PendingLinks::default();
        for staged in input {
            let dest = directory.join(&members[staged.role].content.0);
            let file = open_regular(staged.path)?;
            if file.metadata()?.permissions().mode() & 0o777 != 0o400 {
                file.set_permissions(fs::Permissions::from_mode(0o400))?;
            }
            file.sync_all()?;
            match fs::hard_link(staged.path, &dest) {
                Ok(()) => pending.0.push(dest),
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                    if hash_file(&open_regular(&dest)?)? != members[staged.role].content {
                        return Err(BoxliteError::Storage(
                            "Existing immutable object failed verification".into(),
                        ));
                    }
                }
                Err(e) => return Err(e.into()),
            }
        }
        File::open(&directory)?.sync_all()?;
        File::open(&self.root)?.sync_all()?;
        let encoded =
            serde_json::to_string(&members).map_err(|e| BoxliteError::Database(e.to_string()))?;
        db_err!(self.db.conn().execute(
            "INSERT INTO immutable_artifact(scope,version,members,last_used) VALUES (?1,?2,?3,unixepoch())
             ON CONFLICT(scope,version) DO NOTHING", params![key.scope,key.version,encoded]))?;
        pending.0.clear();
        if self.manifest(key)?.as_ref() != Some(&members) {
            return Err(version_conflict());
        }
        self.acquire(key)?
            .ok_or_else(|| BoxliteError::Storage("Published immutable files are missing".into()))
    }

    pub fn bind_image(
        &self,
        box_id: &str,
        key: &ArtifactVersion,
        image: &BoundImageConfig,
    ) -> BoxliteResult<()> {
        let json =
            serde_json::to_string(image).map_err(|e| BoxliteError::Database(e.to_string()))?;
        Self::record_binding(&self.db.conn(), box_id, key, Some(&json))
    }

    pub fn bound_image(&self, box_id: &str) -> BoxliteResult<Option<BoundImageConfig>> {
        let image: Option<String> = db_err!(
            self.db
                .conn()
                .query_row(
                    "SELECT image_config FROM immutable_box_parent WHERE box_id=?1",
                    [box_id],
                    |row| row.get::<_, Option<String>>(0)
                )
                .optional()
        )?
        .flatten();
        image
            .map(|s| serde_json::from_str(&s).map_err(|e| BoxliteError::Database(e.to_string())))
            .transpose()
    }

    pub fn bind_on(conn: &Connection, box_id: &str, key: &ArtifactVersion) -> BoxliteResult<()> {
        Self::record_binding(conn, box_id, key, None)
    }

    fn record_binding(
        conn: &Connection,
        box_id: &str,
        key: &ArtifactVersion,
        image: Option<&str>,
    ) -> BoxliteResult<()> {
        let count=db_err!(conn.execute("INSERT INTO immutable_box_parent(box_id,scope,version,image_config) VALUES (?1,?2,?3,?4)
        ON CONFLICT(box_id) DO UPDATE SET version=excluded.version WHERE scope=excluded.scope AND version=excluded.version AND image_config IS excluded.image_config",params![box_id,key.scope,key.version,image]))?;
        if count != 1 {
            return Err(version_conflict());
        }
        Ok(())
    }

    pub async fn acquire_parent(&self, box_id: &str) -> BoxliteResult<Option<ReadLease>> {
        let cache = self.clone();
        let id = box_id.to_owned();
        tokio::task::spawn_blocking(move || {
            cache
                .parent(&id)?
                .map(|key| {
                    cache.acquire(&key)?.ok_or_else(|| {
                        BoxliteError::Storage("Bound immutable parent is missing locally".into())
                    })
                })
                .transpose()
        })
        .await
        .map_err(|e| BoxliteError::Internal(e.to_string()))?
    }

    pub fn parent(&self, box_id: &str) -> BoxliteResult<Option<ArtifactVersion>> {
        db_err!(
            self.db
                .conn()
                .query_row(
                    "SELECT scope,version FROM immutable_box_parent WHERE box_id=?1",
                    [box_id],
                    |row| Ok(ArtifactVersion {
                        scope: row.get(0)?,
                        version: row.get(1)?
                    })
                )
                .optional()
        )
    }
}

// flock releases the lock when the owning file description is closed.
fn lock_file(file: &File, operation: libc::c_int) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    loop {
        if unsafe { libc::flock(file.as_raw_fd(), operation) } == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.kind() != ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

#[derive(Default)]
struct PendingLinks(Vec<PathBuf>);

impl Drop for PendingLinks {
    fn drop(&mut self) {
        for path in &self.0 {
            if let Err(error) = fs::remove_file(path) {
                tracing::warn!(?error, ?path, "Failed to remove uncommitted cache file");
            }
        }
    }
}

fn version_conflict() -> BoxliteError {
    BoxliteError::InvalidState("Immutable version already bound to different content".into())
}

fn open_regular(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "Expected a regular immutable file",
        ));
    }
    Ok(file)
}

fn hash_file(mut file: &File) -> BoxliteResult<ContentId> {
    let mut digest = Sha256::new();
    use std::io::Read;
    let mut buffer = [0u8; 65536];
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        digest.update(&buffer[..n]);
    }
    Ok(ContentId(hex::encode(digest.finalize())))
}
