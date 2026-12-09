//! Local immutable replicas. The Runner owns access order and remote I/O.
use super::*;
use std::sync::Weak;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CacheAccess {
    Bound,
    Start,
    Guest,
}

#[derive(Default)]
pub(super) struct ColdState {
    locks: Mutex<HashMap<PathBuf, Weak<Mutex<()>>>>,
    // A managed first boot must use the exact OCI resolution prepared by its caller.
    pub(super) prepared: Mutex<HashMap<String, crate::images::ImageObject>>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RecoveryRef {
    pub scope: String,
    pub digest: String,
    pub uri: String,
    pub object_version: String,
    pub archive_sha: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CacheCandidate {
    pub scope: String,
    pub version: String,
    pub digest: String,
    pub size: u64,
    pub path: PathBuf,
    pub allocated_bytes: u64,
    stamp: Option<FileStamp>,
    pub source: Option<RecoveryRef>,
    pub recovery: Option<RecoveryRef>,
}

#[derive(Debug, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum EvictResult {
    Evicted { released_bytes: u64 },
    AlreadyAbsent,
    Skipped { reason: &'static str },
}

impl CacheCandidate {
    fn version(&self) -> ArtifactVersion {
        ArtifactVersion {
            scope: self.scope.clone(),
            version: self.version.clone(),
        }
    }
}

impl ImmutableCache {
    pub(crate) fn record_checkpoint_source(
        &self,
        key: &ArtifactVersion,
        object_version: &str,
        sha: &str,
    ) -> BoxliteResult<()> {
        let count = db_err!(self.db.conn().execute(
            "INSERT INTO immutable_checkpoint_source(scope, version, object_version, archive_sha) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(scope, version) DO UPDATE SET version = excluded.version
             WHERE object_version = excluded.object_version AND archive_sha = excluded.archive_sha",
            params![key.scope, key.version, object_version, sha],
        ))?;
        if count != 1 {
            return Err(version_conflict());
        }
        Ok(())
    }
    pub(super) fn content_lock(&self, path: &Path) -> Arc<Mutex<()>> {
        let mut locks = self.cold.locks.lock();
        locks.retain(|_, lock| lock.strong_count() > 0);
        if let Some(lock) = locks.get(path).and_then(Weak::upgrade) {
            return lock;
        }
        let lock = Arc::new(Mutex::new(()));
        locks.insert(path.into(), Arc::downgrade(&lock));
        lock
    }

    // A clone or snapshot without a version binding can still name the candidate in its
    // qcow2 chain. Preserve it unless every such chain can be inspected successfully.
    fn unbound_dependency(&self, path: &Path) -> BoxliteResult<bool> {
        let roots = {
            let conn = self.db.conn();
            let mut stmt = db_err!(conn.prepare("SELECT json_extract(c.json,'$.box_home'),1 FROM box_config c
                LEFT JOIN immutable_box_parent p ON p.box_id=c.id WHERE p.box_id IS NULL
                UNION ALL SELECT d.base_path,0 FROM base_disk d WHERE d.kind!='rootfs' AND (
                NOT EXISTS(SELECT 1 FROM immutable_box_parent p WHERE p.box_id=d.source_box_id)
                OR EXISTS(SELECT 1 FROM base_disk_ref r LEFT JOIN immutable_box_parent p ON p.box_id=r.box_id
                WHERE r.base_disk_id=d.id AND p.box_id IS NULL))"))?;
            let rows = db_err!(stmt.query_map([], |r| Ok((
                PathBuf::from(r.get::<_, String>(0)?),
                r.get::<_, bool>(1)?
            ))))?;
            db_err!(rows.collect::<Result<Vec<_>, _>>())?
        };
        let canonical = path.canonicalize()?;
        for (mut root, box_home) in roots {
            if box_home {
                root = root
                    .join(crate::runtime::layout::dirs::DISKS_DIR)
                    .join(crate::disk::constants::filenames::CONTAINER_DISK);
                if !root.try_exists()? {
                    continue;
                }
            }
            if crate::disk::qcow2::chain_references(&root, &canonical)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn in_use(&self, key: &ArtifactVersion, digest: &str) -> BoxliteResult<bool> {
        db_err!(self.db.conn().query_row(
            "SELECT EXISTS(SELECT 1 FROM immutable_artifact a
             JOIN immutable_box_parent b ON b.scope=a.scope AND b.version=a.version
             LEFT JOIN box_state s ON s.id=b.box_id
             WHERE a.scope=?1 AND json_extract(a.members,'$.disk.content')=?2 AND
             (s.id IS NULL OR s.status NOT IN ('stopped','configured') OR s.pid IS NOT NULL))",
            params![key.scope, digest],
            |r| r.get(0),
        ))
    }

    fn recovery(&self, scope: &str, digest: &str) -> BoxliteResult<Option<RecoveryRef>> {
        db_err!(self.db.conn().query_row(
            "SELECT uri,object_version,archive_sha FROM immutable_cold_member WHERE scope=?1 AND content=?2",
            params![scope,digest], |r| Ok(RecoveryRef {
                scope: scope.to_owned(),
                digest: digest.to_owned(),
                uri: r.get(0)?,
                object_version: r.get(1)?,
                archive_sha: r.get(2)?,
            }),
        ).optional())
    }

    pub(super) fn cold_reference_exists(
        &self,
        key: &ArtifactVersion,
        digest: &str,
    ) -> BoxliteResult<bool> {
        Ok(self.recovery(&key.scope, digest)?.is_some())
    }

    pub(crate) fn prepare_image(&self, box_id: &str, image: crate::images::ImageObject) {
        self.cold.prepared.lock().insert(box_id.to_owned(), image);
    }

    pub(crate) fn take_prepared_image(&self, box_id: &str) -> Option<crate::images::ImageObject> {
        self.cold.prepared.lock().remove(box_id)
    }

    pub(crate) fn describe(&self, key: &ArtifactVersion) -> BoxliteResult<Option<CacheCandidate>> {
        let Some(mut manifest) = self.manifest(key)? else {
            return Ok(None);
        };
        let Some(member) = manifest.remove("disk") else {
            return Ok(None);
        };
        if !manifest.is_empty() {
            return Ok(None);
        }
        let source = match (member.format.as_str(), key.scope.split_once(':')) {
            ("ext4", Some(("image", _))) => None,
            ("qcow2", Some(("checkpoint", uri))) => {
                db_err!(self.db.conn().query_row(
                    "SELECT object_version,archive_sha FROM immutable_checkpoint_source WHERE scope=?1 AND version=?2",
                    params![key.scope,key.version],|r| Ok(RecoveryRef {
                        scope: key.scope.clone(),
                        digest: member.content.0.clone(),
                        uri: uri.into(),
                        object_version: r.get(0)?,
                        archive_sha: Some(r.get(1)?),
                    }),
                ).optional())?
            }
            _ => return Ok(None),
        };
        let digest = member.content.0;
        if digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(BoxliteError::Database(
                "Invalid immutable content digest".into(),
            ));
        }
        let path = self.directory(key).join(&digest);
        let (stamp, allocated_bytes) = match open_regular(&path) {
            Ok(f) => (Some(FileStamp::of(&f)?), f.metadata()?.blocks() * 512),
            Err(e) if e.kind() == ErrorKind::NotFound => (None, 0),
            Err(e) => return Err(e.into()),
        };
        let recovery = self.recovery(&key.scope, &digest)?;
        Ok(Some(CacheCandidate {
            scope: key.scope.clone(),
            version: key.version.clone(),
            digest,
            size: member.size,
            path,
            allocated_bytes,
            stamp,
            source,
            recovery,
        }))
    }

    pub(crate) fn inventory(&self) -> BoxliteResult<Vec<CacheCandidate>> {
        let versions = {
            let conn = self.db.conn();
            let mut stmt = db_err!(
                conn.prepare("SELECT scope,version FROM immutable_artifact ORDER BY scope,version")
            )?;
            let rows = db_err!(stmt.query_map([], |r| Ok(ArtifactVersion {
                scope: r.get(0)?,
                version: r.get(1)?
            })))?;
            db_err!(rows.collect::<Result<Vec<_>, _>>())?
        };
        let mut files: BTreeMap<PathBuf, CacheCandidate> = BTreeMap::new();
        for key in versions {
            if let Some(candidate) = self.describe(&key)?
                && candidate.stamp.is_some()
            {
                let entry = files.entry(candidate.path.clone());
                if candidate.source.is_some() {
                    entry.insert_entry(candidate);
                } else {
                    entry.or_insert(candidate);
                }
            }
        }
        Ok(files.into_values().collect())
    }

    pub(crate) fn eligible(&self, candidate: &CacheCandidate) -> BoxliteResult<bool> {
        let key = candidate.version();
        let Some(current) = self.describe(&key)? else {
            return Ok(false);
        };
        if (current.scope.starts_with("checkpoint:") && current.source.is_none())
            || current.stamp.is_none()
            || current.stamp != candidate.stamp
            || current.digest != candidate.digest
        {
            return Ok(false);
        }
        let file = match open_regular(&current.path) {
            Ok(file) => file,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e.into()),
        };
        Ok(lock_file(&file, libc::LOCK_EX | libc::LOCK_NB).is_ok()
            && file.metadata()?.nlink() == 1
            && !self.in_use(&key, &current.digest)?
            && !self.unbound_dependency(&current.path)?)
    }

    pub(crate) fn evict_local(
        &self,
        candidate: &CacheCandidate,
        receipt: &RecoveryRef,
    ) -> BoxliteResult<EvictResult> {
        let key = candidate.version();
        let Some(current) = self.describe(&key)? else {
            return Ok(EvictResult::AlreadyAbsent);
        };
        let Some(stamp) = current.stamp.as_ref() else {
            return Ok(EvictResult::AlreadyAbsent);
        };
        if current.digest != candidate.digest || candidate.stamp.as_ref() != Some(stamp) {
            return Ok(EvictResult::Skipped { reason: "replaced" });
        }
        if receipt.scope != current.scope
            || receipt.digest != current.digest
            || receipt.object_version.is_empty()
            || !(receipt.uri.starts_with("gs://") || receipt.uri.starts_with("s3://"))
            || (key.scope.starts_with("checkpoint:") && current.source.as_ref() != Some(receipt))
            || (key.scope.starts_with("image:") && receipt.archive_sha.is_some())
        {
            return Err(BoxliteError::InvalidArgument(
                "Recovery reference does not match immutable content".into(),
            ));
        }
        let gate = self.content_lock(&current.path);
        let Some(_guard) = gate.try_lock() else {
            return Ok(EvictResult::Skipped { reason: "in_use" });
        };
        let directory = File::open(self.directory(&key))?;
        let file = match open_regular(&current.path) {
            Ok(file) => file,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(EvictResult::AlreadyAbsent),
            Err(e) => return Err(e.into()),
        };
        if lock_file(&directory, libc::LOCK_EX | libc::LOCK_NB).is_err()
            || lock_file(&file, libc::LOCK_EX | libc::LOCK_NB).is_err()
            || self.in_use(&key, &current.digest)?
            || self.unbound_dependency(&current.path)?
        {
            return Ok(EvictResult::Skipped { reason: "in_use" });
        }
        let metadata = file.metadata()?;
        if &FileStamp::of(&open_regular(&current.path)?)? != stamp
            || &FileStamp::of(&file)? != stamp
            || metadata.nlink() != 1
            || metadata.len() != current.size
            || metadata.permissions().mode() & 0o222 != 0
        {
            return Ok(EvictResult::Skipped {
                reason: "replaced_or_shared",
            });
        }
        // Commit the exact recovery reference before unlink. A crash may leave both replicas.
        db_err!(self.db.conn().execute(
            "INSERT INTO immutable_cold_member(scope,content,uri,object_version,archive_sha) VALUES(?1,?2,?3,?4,?5)
             ON CONFLICT(scope,content) DO UPDATE SET uri=excluded.uri,object_version=excluded.object_version,archive_sha=excluded.archive_sha",
            params![key.scope,current.digest,receipt.uri,receipt.object_version,receipt.archive_sha],
        ))?;
        fs::remove_file(&current.path)?;
        directory.sync_all()?;
        self.verified.lock().remove(&current.path);
        Ok(EvictResult::Evicted {
            released_bytes: metadata.blocks() * 512,
        })
    }

    pub(crate) fn register_local(
        &self,
        candidate: &CacheCandidate,
        receipt: &RecoveryRef,
        download: &Path,
    ) -> BoxliteResult<()> {
        let key = candidate.version();
        let current = self
            .describe(&key)?
            .ok_or_else(|| BoxliteError::NotFound("Immutable member".into()))?;
        if candidate.digest != current.digest || current.recovery.as_ref() != Some(receipt) {
            return Err(version_conflict());
        }
        let directory = self.directory(&key);
        fs::create_dir_all(&directory)?;
        let dir_handle = File::open(&directory)?;
        lock_file(&dir_handle, libc::LOCK_EX)?;
        let gate = self.content_lock(&current.path);
        let _guard = gate.lock();
        match open_regular(&current.path) {
            Ok(file) => {
                let metadata = file.metadata()?;
                if metadata.permissions().mode() & 0o222 == 0
                    && metadata.len() == current.size
                    && hash_file(&file)?.0 == current.digest
                {
                    return Ok(());
                }
                return Err(version_conflict());
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let staging;
        let payload = if let Some(archive_sha) = &receipt.archive_sha {
            if hash_file(&open_regular(download)?)?.0 != *archive_sha {
                return Err(version_conflict());
            }
            let download_dir = download.parent().ok_or_else(|| {
                BoxliteError::InvalidArgument("Missing download directory".into())
            })?;
            staging = tempfile::tempdir_in(download_dir)?;
            crate::litebox::archive::extract_archive_with_manifest(
                download,
                staging.path(),
                |_| Ok(()),
            )?;
            staging
                .path()
                .join(crate::disk::constants::filenames::CONTAINER_DISK)
        } else {
            download.to_path_buf()
        };
        let file = open_regular(&payload)?;
        let stamp = FileStamp::of(&file)?;
        if stamp.size != current.size
            || file.metadata()?.nlink() != 1
            || hash_file(&file)?.0 != current.digest
            || FileStamp::of(&open_regular(&payload)?)? != stamp
        {
            return Err(BoxliteError::Storage(
                "Restored immutable member failed verification".into(),
            ));
        }
        file.set_permissions(fs::Permissions::from_mode(0o400))?;
        file.sync_all()?;
        tempfile::TempPath::try_from_path(payload)?
            .persist_noclobber(&current.path)
            .map_err(|e| BoxliteError::Storage(e.to_string()))?;
        dir_handle.sync_all()?;
        Ok(())
    }
}
