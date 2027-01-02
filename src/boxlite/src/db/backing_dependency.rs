//! Persistent direct edges between QCOW2 files and their backing files.

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};

use rusqlite::OptionalExtension;
use walkdir::WalkDir;

use boxlite_shared::errors::{BoxliteError, BoxliteResult};

use super::{Database, db_err, with_full_sync};

#[derive(Clone)]
pub(crate) struct BackingDependencyStore {
    db: Database,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BackingIntent(i64);

impl BackingDependencyStore {
    pub(crate) fn new(db: Database) -> Self {
        Self { db }
    }

    /// Record a pending edge before creating or publishing the child disk.
    pub(crate) fn begin(&self, child: &Path, backing: &Path) -> BoxliteResult<BackingIntent> {
        self.begin_inner(child, backing, true)
    }

    /// Record a new Box's rootfs edge even when legacy backfill is unavailable.
    /// Read-side graph operations remain fail-closed until the damaged legacy
    /// disk is repaired and the complete index is rebuilt.
    pub(crate) fn begin_for_new_disk(
        &self,
        child: &Path,
        backing: &Path,
    ) -> BoxliteResult<BackingIntent> {
        self.begin_inner(child, backing, false)
    }

    fn begin_inner(
        &self,
        child: &Path,
        backing: &Path,
        require_initialized: bool,
    ) -> BoxliteResult<BackingIntent> {
        let child = stored_path(child)?;
        let backing = stored_path(backing)?;
        let conn = self.db.conn();
        if require_initialized {
            ensure_initialized(&conn)?;
        }
        let id = with_full_sync(&conn, || {
            db_err!(conn.query_row(
                "INSERT INTO backing_dependency (child_path, backing_path, state)
                 VALUES (?1, ?2, 'intent') RETURNING id",
                rusqlite::params![child, backing],
                |row| row.get(0),
            ))
        })?;
        Ok(BackingIntent(id))
    }

    /// Record the source disk's current backing before copying or moving it.
    pub(crate) fn begin_from_disk(
        &self,
        child: &Path,
        source: &Path,
    ) -> BoxliteResult<Option<BackingIntent>> {
        let source = source
            .canonicalize()
            .map_err(|error| storage_path("resolve source disk", source, error))?;
        let Some(backing) = crate::disk::read_backing_file_path(&source)? else {
            return Ok(None);
        };
        let backing = resolve_backing_path(&source, &backing)?;
        self.begin(child, &backing).map(Some)
    }

    /// Point an intent at its final child path before a staging directory moves.
    pub(crate) fn retarget(&self, intent: BackingIntent, child: &Path) -> BoxliteResult<()> {
        let child = stored_path(child)?;
        let conn = self.db.conn();
        ensure_initialized(&conn)?;
        let changed = with_full_sync(&conn, || {
            db_err!(conn.execute(
                "UPDATE backing_dependency SET child_path = ?1
                 WHERE id = ?2 AND state = 'intent'",
                rusqlite::params![child, intent.0],
            ))
        })?;
        if changed != 1 {
            return Err(BoxliteError::Database(format!(
                "Backing dependency intent {} is missing",
                intent.0
            )));
        }
        Ok(())
    }

    /// Publish an edge and replace the prior backing edge for this child.
    pub(crate) fn commit(&self, intent: BackingIntent) -> BoxliteResult<()> {
        let conn = self.db.conn();
        with_full_sync(&conn, || {
            let tx = db_err!(conn.unchecked_transaction())?;
            let child: String = db_err!(tx.query_row(
                "SELECT child_path FROM backing_dependency WHERE id = ?1 AND state = 'intent'",
                [intent.0],
                |row| row.get(0),
            ))?;
            db_err!(tx.execute(
                "DELETE FROM backing_dependency
                 WHERE child_path = ?1 AND state = 'committed'",
                [&child],
            ))?;
            let changed = db_err!(tx.execute(
                "UPDATE backing_dependency SET state = 'committed' WHERE id = ?1",
                [intent.0],
            ))?;
            if changed != 1 {
                return Err(BoxliteError::Database(format!(
                    "Backing dependency intent {} is missing",
                    intent.0
                )));
            }
            db_err!(tx.commit())?;
            Ok(())
        })
    }

    /// Remove a pending operation that did not create its child disk.
    pub(crate) fn cancel(&self, intent: BackingIntent) -> BoxliteResult<()> {
        let conn = self.db.conn();
        db_err!(conn.execute(
            "DELETE FROM backing_dependency WHERE id = ?1 AND state = 'intent'",
            [intent.0],
        ))?;
        Ok(())
    }

    pub(crate) fn cancel_intents_under(&self, directory: &Path) -> BoxliteResult<()> {
        let directory = PathBuf::from(stored_path(directory)?);
        let conn = self.db.conn();
        let mut statement = db_err!(
            conn.prepare("SELECT id, child_path FROM backing_dependency WHERE state = 'intent'")
        )?;
        let rows = db_err!(statement.query_map([], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        }))?;
        let intents = rows
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|error| BoxliteError::Database(error.to_string()))?;
        drop(statement);
        for (id, child) in intents {
            if path_is_same_or_under(Path::new(&child), &directory) {
                db_err!(conn.execute(
                    "DELETE FROM backing_dependency WHERE id = ?1 AND state = 'intent'",
                    [id],
                ))?;
            }
        }
        Ok(())
    }

    pub(crate) fn reconcile_intent(&self, intent: BackingIntent) -> BoxliteResult<()> {
        let conn = self.db.conn();
        let record: Option<(String, String)> = db_err!(
            conn.query_row(
                "SELECT child_path, backing_path FROM backing_dependency
                 WHERE id = ?1 AND state = 'intent'",
                [intent.0],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
        )?;
        drop(conn);
        let Some((child, expected_backing)) = record else {
            return Ok(());
        };
        let child = PathBuf::from(child);
        let matches = if child
            .try_exists()
            .map_err(|error| storage_path("inspect pending child", &child, error))?
        {
            let header_path = child
                .canonicalize()
                .map_err(|error| storage_path("resolve pending child", &child, error))?;
            match crate::disk::read_backing_file_path(&header_path)? {
                Some(actual) => {
                    resolve_backing_path(&header_path, &actual)? == Path::new(&expected_backing)
                }
                None => false,
            }
        } else {
            false
        };
        if matches {
            self.commit(intent)
        } else {
            self.cancel(intent)
        }
    }

    pub(crate) fn has_dependents(&self, backing: &Path) -> BoxliteResult<bool> {
        let backing = stored_path(backing)?;
        let conn = self.db.conn();
        ensure_initialized(&conn)?;
        db_err!(conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM backing_dependency WHERE backing_path = ?1)",
            [backing],
            |row| row.get(0),
        ))
    }

    /// Return the direct backing edge for a committed child disk.
    pub(crate) fn backing_for_child(&self, child: &Path) -> BoxliteResult<Option<PathBuf>> {
        let child = stored_path(child)?;
        let conn = self.db.conn();
        ensure_initialized(&conn)?;
        let pending: bool = db_err!(conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM backing_dependency
             WHERE child_path = ?1 AND state = 'intent')",
            [&child],
            |row| row.get(0),
        ))?;
        if pending {
            return Err(BoxliteError::Storage(format!(
                "Backing dependency update for {} is still pending",
                child
            )));
        }
        let backing: Option<String> = db_err!(
            conn.query_row(
                "SELECT backing_path FROM backing_dependency
                 WHERE child_path = ?1 AND state = 'committed' LIMIT 1",
                [&child],
                |row| row.get(0),
            )
            .optional()
        )?;
        Ok(backing.map(PathBuf::from))
    }

    /// Resolve a path to the same key used by the dependency index, including
    /// paths whose final file has already been removed.
    pub(crate) fn normalized_path(&self, path: &Path) -> BoxliteResult<PathBuf> {
        Ok(PathBuf::from(stored_path(path)?))
    }

    pub(crate) fn referenced_paths(&self) -> BoxliteResult<HashSet<PathBuf>> {
        let conn = self.db.conn();
        ensure_initialized(&conn)?;
        let mut statement =
            db_err!(conn.prepare("SELECT DISTINCT backing_path FROM backing_dependency"))?;
        let rows = db_err!(statement.query_map([], |row| row.get::<_, String>(0)))?;
        let mut paths = HashSet::new();
        for row in rows {
            paths.insert(PathBuf::from(db_err!(row)?));
        }
        Ok(paths)
    }

    /// Backing files in `excluded_home` referenced by children outside it.
    pub(crate) fn external_backing_paths(
        &self,
        excluded_home: &Path,
    ) -> BoxliteResult<HashSet<PathBuf>> {
        let excluded_home = PathBuf::from(stored_path(excluded_home)?);
        let conn = self.db.conn();
        ensure_initialized(&conn)?;
        let mut statement = db_err!(
            conn.prepare("SELECT DISTINCT child_path, backing_path FROM backing_dependency",)
        )?;
        let rows = db_err!(statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        }))?;
        let mut edges = HashMap::<PathBuf, Vec<PathBuf>>::new();
        let mut pending = Vec::new();
        for row in rows {
            let (child, backing) = db_err!(row)?;
            let child = PathBuf::from(child);
            let backing = PathBuf::from(backing);
            edges
                .entry(child.clone())
                .or_default()
                .push(backing.clone());
            if !path_is_same_or_under(Path::new(&child), &excluded_home) {
                pending.push(backing);
            }
        }

        let mut paths = HashSet::new();
        while let Some(path) = pending.pop() {
            if !paths.insert(path.clone()) {
                continue;
            }
            if let Some(parents) = edges.get(&path) {
                pending.extend(parents.iter().cloned());
            }
        }
        Ok(paths)
    }

    /// Return child disks outside `excluded_home` whose backing chain reaches
    /// into that directory.
    ///
    /// Callers use this narrower result to admit only the boxes that can race
    /// cleanup of `excluded_home`. The query includes both intent and
    /// committed edges because an in-flight publish still owns the backing
    /// chain until its intent is resolved.
    pub(crate) fn external_child_paths(
        &self,
        excluded_home: &Path,
    ) -> BoxliteResult<HashSet<PathBuf>> {
        let excluded_home = PathBuf::from(stored_path(excluded_home)?);
        let conn = self.db.conn();
        ensure_initialized(&conn)?;
        let mut statement =
            db_err!(conn.prepare("SELECT child_path, backing_path FROM backing_dependency"))?;
        let rows = db_err!(statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        }))?;

        // Reverse the edge direction so one traversal from the excluded home
        // finds only its external descendants. This avoids scanning every Box
        // lock when the dependency graph is sparse.
        let mut children_by_backing = HashMap::<PathBuf, Vec<PathBuf>>::new();
        for row in rows {
            let (child, backing) = db_err!(row)?;
            children_by_backing
                .entry(PathBuf::from(backing))
                .or_default()
                .push(PathBuf::from(child));
        }

        let mut pending = children_by_backing
            .keys()
            .filter(|path| path_is_same_or_under(path, &excluded_home))
            .cloned()
            .collect::<Vec<_>>();
        let mut visited = HashSet::new();
        let mut external_children = HashSet::new();
        while let Some(backing) = pending.pop() {
            if !visited.insert(backing.clone()) {
                continue;
            }
            for child in children_by_backing.get(&backing).into_iter().flatten() {
                if !path_is_same_or_under(child, &excluded_home) {
                    external_children.insert(child.clone());
                }
                pending.push(child.clone());
            }
        }
        Ok(external_children)
    }

    /// Remove outgoing edges after the corresponding file or directory is gone.
    pub(crate) fn remove_child(&self, child: &Path) -> BoxliteResult<()> {
        let child = stored_path(child)?;
        let conn = self.db.conn();
        db_err!(conn.execute(
            "DELETE FROM backing_dependency WHERE child_path = ?1",
            [child],
        ))?;
        Ok(())
    }

    /// Refresh a single edge after crash recovery moved a disk to a new path.
    pub(crate) fn reconcile_child_from_disk(&self, child: &Path) -> BoxliteResult<()> {
        let child_key = stored_path(child)?;
        let backing = if child
            .try_exists()
            .map_err(|error| storage_path("inspect recovered child", child, error))?
        {
            let header_path = child
                .canonicalize()
                .map_err(|error| storage_path("resolve recovered child", child, error))?;
            crate::disk::read_backing_file_path(&header_path)?
                .map(|backing| resolve_backing_path(&header_path, &backing))
                .transpose()?
                .map(|backing| backing.to_string_lossy().into_owned())
        } else {
            None
        };

        let conn = self.db.conn();
        // Recovery has already moved the file into its final location. Keep
        // the matching index update durable before later cleanup trusts this
        // edge and considers the old backing path unreferenced.
        with_full_sync(&conn, || {
            let tx = db_err!(conn.unchecked_transaction())?;
            db_err!(tx.execute(
                "DELETE FROM backing_dependency WHERE child_path = ?1",
                [&child_key],
            ))?;
            if let Some(backing) = backing {
                db_err!(tx.execute(
                    "INSERT INTO backing_dependency (child_path, backing_path, state)
                     VALUES (?1, ?2, 'committed')",
                    rusqlite::params![child_key, backing],
                ))?;
            }
            db_err!(tx.commit())?;
            Ok(())
        })?;
        Ok(())
    }

    pub(crate) fn invalidate(&self) -> BoxliteResult<()> {
        let conn = self.db.conn();
        with_full_sync(&conn, || {
            db_err!(conn.execute(
                "UPDATE backing_dependency_state SET initialized = 0 WHERE id = 1",
                [],
            ))?;
            Ok(())
        })
    }

    pub(crate) fn remove_children_under(&self, directory: &Path) -> BoxliteResult<u64> {
        let directory = PathBuf::from(stored_path(directory)?);
        let conn = self.db.conn();
        let mut statement = db_err!(conn.prepare("SELECT id, child_path FROM backing_dependency"))?;
        let rows = db_err!(statement.query_map([], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        }))?;
        let children = rows
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|error| BoxliteError::Database(error.to_string()))?;
        drop(statement);
        let tx = db_err!(conn.unchecked_transaction())?;
        let mut removed = 0u64;
        for (id, child) in children {
            if path_is_same_or_under(Path::new(&child), &directory) {
                removed +=
                    db_err!(tx.execute("DELETE FROM backing_dependency WHERE id = ?1", [id],))?
                        as u64;
            }
        }
        db_err!(tx.commit())?;
        Ok(removed)
    }

    /// Build the index once for databases created before backing edges existed.
    pub(crate) fn initialize_from_filesystem(
        &self,
        boxes_dir: &Path,
        bases_dir: &Path,
    ) -> BoxliteResult<()> {
        if self.is_initialized()? {
            self.recover_intents()?;
            self.prune_missing_children()?;
            return Ok(());
        }

        let mut edges = Vec::new();
        let mut skipped_unpublished_bases = HashSet::new();
        let boxes = WalkDir::new(boxes_dir)
            .min_depth(1)
            .follow_links(true)
            .into_iter()
            .filter_entry(|entry| {
                if entry.depth() == 1 && entry.file_type().is_symlink() {
                    match std::fs::metadata(entry.path()) {
                        Ok(metadata) => metadata.is_dir(),
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
                        Err(_) => true,
                    }
                } else {
                    entry.depth() != 2
                        || entry.file_name() == "disks"
                        || entry.file_name() == "snapshots"
                }
            });
        let bases = WalkDir::new(bases_dir).min_depth(1).max_depth(1);
        for entry in boxes.chain(bases) {
            let entry = entry.map_err(|error| {
                BoxliteError::Storage(format!("Cannot walk QCOW2 dependency roots: {error}"))
            })?;
            let path = entry.path();
            if entry.file_type().is_dir()
                || !path
                    .extension()
                    .is_some_and(|extension| extension == "qcow2")
            {
                continue;
            }
            let is_symlink = std::fs::symlink_metadata(path)
                .map_err(|error| storage_path("inspect QCOW2 path", path, error))?
                .file_type()
                .is_symlink();
            let symlink_target = if is_symlink {
                let target = match path.canonicalize() {
                    Ok(target) => target,
                    Err(error) => return Err(storage_path("resolve QCOW2 symlink", path, error)),
                };
                if target.is_dir() {
                    continue;
                }
                edges.push((
                    stored_link_path(path)?,
                    target.to_string_lossy().into_owned(),
                ));
                Some(target)
            } else {
                None
            };
            let header_path = symlink_target.as_deref().unwrap_or(path);
            let mut current = header_path.to_path_buf();
            let mut visited = HashSet::new();
            let mut first = true;
            loop {
                let current_key = stored_path(&current)?;
                if !visited.insert(current_key.clone()) {
                    return Err(BoxliteError::Storage(format!(
                        "Cycle in QCOW2 backing chain at {}",
                        current.display()
                    )));
                }

                let unpublished_path = if first { path } else { &current };
                let backing = match crate::disk::read_backing_file_path(&current) {
                    Ok(backing) => backing,
                    Err(error) if is_unpublished_base(unpublished_path, bases_dir, &self.db)? => {
                        skipped_unpublished_bases.insert(stored_path(unpublished_path)?);
                        tracing::debug!(path = %unpublished_path.display(), %error, "Ignoring incomplete unpublished base during backing index initialization");
                        break;
                    }
                    Err(error) => return Err(error),
                };
                let Some(backing) = backing else {
                    break;
                };
                let backing = match resolve_backing_path(&current, &backing) {
                    Ok(backing) => backing,
                    Err(error) if is_unpublished_base(unpublished_path, bases_dir, &self.db)? => {
                        skipped_unpublished_bases.insert(stored_path(unpublished_path)?);
                        tracing::debug!(path = %unpublished_path.display(), %error, "Ignoring incomplete unpublished base during backing index initialization");
                        break;
                    }
                    Err(error) => return Err(error),
                };
                edges.push((current_key, stored_path(&backing)?));
                if !has_qcow2_magic(&backing)? {
                    break;
                }
                current = backing;
                first = false;
            }
        }

        edges.sort_unstable();
        edges.dedup();
        if let Some((_, referenced)) = edges
            .iter()
            .find(|(_, backing)| skipped_unpublished_bases.contains(backing))
        {
            return Err(BoxliteError::Storage(format!(
                "Cannot initialize QCOW2 backing dependency index: referenced unpublished base {} is incomplete",
                referenced
            )));
        }

        let conn = self.db.conn();
        let tx = db_err!(conn.unchecked_transaction())?;
        db_err!(tx.execute("DELETE FROM backing_dependency", []))?;
        for (child, backing) in edges {
            db_err!(tx.execute(
                "INSERT INTO backing_dependency (child_path, backing_path, state)
                 VALUES (?1, ?2, 'committed')",
                rusqlite::params![child, backing],
            ))?;
        }
        db_err!(tx.execute(
            "UPDATE backing_dependency_state SET initialized = 1 WHERE id = 1",
            [],
        ))?;
        db_err!(tx.commit())?;
        tracing::info!("Initialized QCOW2 backing dependency index");
        Ok(())
    }

    fn is_initialized(&self) -> BoxliteResult<bool> {
        let conn = self.db.conn();
        db_err!(conn.query_row(
            "SELECT initialized FROM backing_dependency_state WHERE id = 1",
            [],
            |row| row.get::<_, bool>(0),
        ))
    }

    pub(crate) fn recover_intents(&self) -> BoxliteResult<()> {
        let conn = self.db.conn();
        let intents = {
            let mut statement = db_err!(conn.prepare(
                "SELECT id, child_path, backing_path FROM backing_dependency WHERE state = 'intent'"
            ))?;
            let rows = db_err!(statement.query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            }))?;
            db_err!(rows.collect::<Result<Vec<_>, _>>())?
        };
        drop(conn);

        for (id, child, backing) in intents {
            let child_path = Path::new(&child);
            let matches = if child_path
                .try_exists()
                .map_err(|error| storage_path("inspect pending child", child_path, error))?
            {
                let header_path = child_path
                    .canonicalize()
                    .map_err(|error| storage_path("resolve pending child", child_path, error))?;
                match crate::disk::read_backing_file_path(&header_path)? {
                    Some(actual) => {
                        resolve_backing_path(&header_path, &actual)? == Path::new(&backing)
                    }
                    None => false,
                }
            } else {
                false
            };
            let intent = BackingIntent(id);
            if matches {
                self.commit(intent)?;
            } else {
                self.cancel(intent)?;
            }
        }
        Ok(())
    }

    fn prune_missing_children(&self) -> BoxliteResult<()> {
        let conn = self.db.conn();
        let children = {
            let mut statement = db_err!(conn.prepare(
                "SELECT DISTINCT child_path FROM backing_dependency WHERE state = 'committed'"
            ))?;
            let rows = db_err!(statement.query_map([], |row| row.get::<_, String>(0)))?;
            db_err!(rows.collect::<Result<Vec<_>, _>>())?
        };
        drop(conn);
        for child in children {
            let child_path = Path::new(&child);
            if !child_path
                .try_exists()
                .map_err(|error| storage_path("inspect indexed child", child_path, error))?
            {
                self.remove_child(child_path)?;
            }
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn rebuild_for_test(&self, boxes_dir: &Path, bases_dir: &Path) -> BoxliteResult<()> {
        let conn = self.db.conn();
        db_err!(conn.execute(
            "UPDATE backing_dependency_state SET initialized = 0 WHERE id = 1",
            [],
        ))?;
        drop(conn);
        self.initialize_from_filesystem(boxes_dir, bases_dir)
    }
}

fn ensure_initialized(conn: &rusqlite::Connection) -> BoxliteResult<()> {
    let initialized: bool = db_err!(conn.query_row(
        "SELECT initialized FROM backing_dependency_state WHERE id = 1",
        [],
        |row| row.get(0),
    ))?;
    if !initialized {
        return Err(BoxliteError::Storage(
            "QCOW2 backing dependency index has not been initialized".into(),
        ));
    }
    Ok(())
}

fn is_unpublished_base(path: &Path, bases_dir: &Path, db: &Database) -> BoxliteResult<bool> {
    if path.parent() != Some(bases_dir) {
        return Ok(false);
    }
    let lexical = path.to_string_lossy().into_owned();
    let canonical = match path.canonicalize() {
        Ok(path) => path.to_string_lossy().into_owned(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(storage_path("resolve base path", path, error)),
    };
    let conn = db.conn();
    let registered: bool = db_err!(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM base_disk WHERE base_path = ?1 OR base_path = ?2)",
        rusqlite::params![lexical, canonical],
        |row| row.get(0),
    ))?;
    Ok(!registered)
}

fn stored_path(path: &Path) -> BoxliteResult<String> {
    let path = if path
        .try_exists()
        .map_err(|error| storage_path("inspect disk path", path, error))?
    {
        path.canonicalize()
            .map_err(|error| storage_path("resolve disk path", path, error))?
    } else {
        let parent = path.parent().ok_or_else(|| {
            BoxliteError::Storage(format!("Disk path has no parent: {}", path.display()))
        })?;
        let file_name = path.file_name().ok_or_else(|| {
            BoxliteError::Storage(format!("Disk path has no filename: {}", path.display()))
        })?;
        let mut missing = vec![file_name.to_os_string()];
        let mut ancestor = parent;
        while !ancestor
            .try_exists()
            .map_err(|error| storage_path("inspect disk parent", ancestor, error))?
        {
            missing.push(
                ancestor
                    .file_name()
                    .ok_or_else(|| {
                        BoxliteError::Storage(format!(
                            "Cannot resolve disk path {}",
                            path.display()
                        ))
                    })?
                    .to_os_string(),
            );
            ancestor = ancestor.parent().ok_or_else(|| {
                BoxliteError::Storage(format!("Cannot resolve disk path {}", path.display()))
            })?;
        }
        let mut resolved = ancestor
            .canonicalize()
            .map_err(|error| storage_path("resolve disk directory", ancestor, error))?;
        for component in missing.iter().rev() {
            resolved.push(component);
        }
        resolved
    };
    Ok(path.to_string_lossy().into_owned())
}

fn path_is_same_or_under(path: &Path, directory: &Path) -> bool {
    path == directory || path.starts_with(directory)
}

fn stored_link_path(path: &Path) -> BoxliteResult<String> {
    let parent = path.parent().ok_or_else(|| {
        BoxliteError::Storage(format!("Disk link has no parent: {}", path.display()))
    })?;
    let name = path.file_name().ok_or_else(|| {
        BoxliteError::Storage(format!("Disk link has no filename: {}", path.display()))
    })?;
    Ok(parent
        .canonicalize()
        .map_err(|error| storage_path("resolve disk link directory", parent, error))?
        .join(name)
        .to_string_lossy()
        .into_owned())
}

fn resolve_backing_path(child: &Path, backing: &str) -> BoxliteResult<PathBuf> {
    let path = PathBuf::from(backing);
    let path = if path.is_absolute() {
        path
    } else {
        child.parent().unwrap_or(Path::new(".")).join(path)
    };
    path.canonicalize()
        .map_err(|error| storage_path("resolve backing file", &path, error))
}

fn has_qcow2_magic(path: &Path) -> BoxliteResult<bool> {
    let mut file = std::fs::File::open(path)
        .map_err(|error| storage_path("open backing file header", path, error))?;
    let mut magic = [0; 4];
    match file.read_exact(&mut magic) {
        Ok(()) => Ok(magic == 0x5146_49fbu32.to_be_bytes()),
        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => Ok(false),
        Err(error) => Err(storage_path("read backing file header", path, error)),
    }
}

fn storage_path(operation: &str, path: &Path, error: std::io::Error) -> BoxliteError {
    BoxliteError::Storage(format!("Failed to {operation} {}: {error}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn store(dir: &TempDir) -> BackingDependencyStore {
        let db = Database::open(&dir.path().join("db").join("boxlite.db")).unwrap();
        BackingDependencyStore::new(db)
    }

    fn write_qcow2(path: &Path, backing: Option<&Path>) {
        let mut header = vec![0; 1024];
        header[..4].copy_from_slice(&0x5146_49fbu32.to_be_bytes());
        header[4..8].copy_from_slice(&3u32.to_be_bytes());
        header[24..32].copy_from_slice(&4096u64.to_be_bytes());
        if let Some(backing) = backing {
            let backing = backing.to_string_lossy();
            let bytes = backing.as_bytes();
            header[8..16].copy_from_slice(&512u64.to_be_bytes());
            header[16..20].copy_from_slice(&(bytes.len() as u32).to_be_bytes());
            header[512..512 + bytes.len()].copy_from_slice(bytes);
        }
        std::fs::write(path, header).unwrap();
    }

    #[test]
    fn backing_edge_reconciliation_uses_full_sync_only_for_its_transaction() {
        let dir = TempDir::new().unwrap();
        let dependencies = store(&dir);
        let conn = dependencies.db.conn();
        let original: i64 = conn
            .pragma_query_value(None, "synchronous", |row| row.get(0))
            .unwrap();

        with_full_sync(&conn, || {
            let synchronous: i64 = conn
                .pragma_query_value(None, "synchronous", |row| row.get(0))
                .map_err(|error| BoxliteError::Database(error.to_string()))?;
            assert_eq!(synchronous, 2);
            Ok(())
        })
        .unwrap();

        let restored: i64 = conn
            .pragma_query_value(None, "synchronous", |row| row.get(0))
            .unwrap();
        assert_eq!(restored, original);
    }

    #[test]
    fn legacy_backing_edges_are_indexed_once_before_database_only_queries() {
        let dir = TempDir::new().unwrap();
        let boxes = dir.path().join("boxes");
        let bases = dir.path().join("bases");
        let disks = boxes.join("box-1/disks");
        std::fs::create_dir_all(&disks).unwrap();
        std::fs::create_dir_all(&bases).unwrap();
        let backing = bases.join("base.ext4");
        std::fs::write(&backing, b"base").unwrap();
        let child = disks.join("disk.qcow2");
        write_qcow2(&child, Some(&backing));

        let dependencies = store(&dir);
        assert!(dependencies.has_dependents(&backing).is_err());
        dependencies
            .initialize_from_filesystem(&boxes, &bases)
            .unwrap();
        assert!(dependencies.has_dependents(&backing).unwrap());

        let replacement = bases.join("replacement.ext4");
        std::fs::write(&replacement, b"new base").unwrap();
        write_qcow2(&child, Some(&replacement));
        dependencies
            .initialize_from_filesystem(&boxes, &bases)
            .unwrap();

        assert!(dependencies.has_dependents(&backing).unwrap());
        assert!(!dependencies.has_dependents(&replacement).unwrap());
    }

    #[test]
    fn legacy_initialization_indexes_backing_files_outside_runtime_roots() {
        let dir = TempDir::new().unwrap();
        let boxes = dir.path().join("boxes");
        let bases = dir.path().join("bases");
        let disks = boxes.join("box-1/disks");
        let external = dir.path().join("external/mid.qcow2");
        let terminal = bases.join("base.qcow2");
        std::fs::create_dir_all(&disks).unwrap();
        std::fs::create_dir_all(external.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&bases).unwrap();
        let child = disks.join("disk.qcow2");
        write_qcow2(&terminal, None);
        write_qcow2(&external, Some(&terminal));
        write_qcow2(&child, Some(&external));

        let dependencies = store(&dir);
        dependencies
            .initialize_from_filesystem(&boxes, &bases)
            .unwrap();

        assert_eq!(
            dependencies.backing_for_child(&child).unwrap(),
            Some(external.canonicalize().unwrap())
        );
        assert_eq!(
            dependencies.backing_for_child(&external).unwrap(),
            Some(terminal.canonicalize().unwrap())
        );
        assert!(dependencies.has_dependents(&terminal).unwrap());
    }

    #[test]
    fn legacy_initialization_rejects_backing_cycles() {
        let dir = TempDir::new().unwrap();
        let boxes = dir.path().join("boxes");
        let bases = dir.path().join("bases");
        let disks = boxes.join("box-1/disks");
        std::fs::create_dir_all(&disks).unwrap();
        std::fs::create_dir_all(&bases).unwrap();
        let first = bases.join("first.qcow2");
        let second = bases.join("second.qcow2");
        write_qcow2(&first, Some(&second));
        write_qcow2(&second, Some(&first));

        let dependencies = store(&dir);
        assert!(
            dependencies
                .initialize_from_filesystem(&boxes, &bases)
                .is_err()
        );
        assert!(dependencies.has_dependents(&first).is_err());
    }

    #[test]
    fn external_backing_paths_include_transitive_snapshot_ancestors() {
        let dir = TempDir::new().unwrap();
        let boxes = dir.path().join("boxes");
        let bases = dir.path().join("bases");
        let source_home = boxes.join("source");
        let source_snapshots = source_home.join("snapshots");
        let clone_disks = boxes.join("clone/disks");
        std::fs::create_dir_all(&source_snapshots.join("s1")).unwrap();
        std::fs::create_dir_all(&source_snapshots.join("s2")).unwrap();
        std::fs::create_dir_all(&clone_disks).unwrap();
        std::fs::create_dir_all(&bases).unwrap();

        let s1 = source_snapshots.join("s1/disk.qcow2");
        let s2 = source_snapshots.join("s2/disk.qcow2");
        let base = bases.join("base.qcow2");
        let clone = clone_disks.join("disk.qcow2");
        write_qcow2(&s1, None);
        write_qcow2(&s2, Some(&s1));
        write_qcow2(&base, Some(&s2));
        write_qcow2(&clone, Some(&base));

        let dependencies = store(&dir);
        dependencies
            .initialize_from_filesystem(&boxes, &bases)
            .unwrap();

        let retained = dependencies.external_backing_paths(&source_home).unwrap();
        assert!(retained.contains(&s2.canonicalize().unwrap()));
        assert!(retained.contains(&s1.canonicalize().unwrap()));

        let children = dependencies.external_child_paths(&source_home).unwrap();
        assert!(children.contains(&base.canonicalize().unwrap()));
        assert!(children.contains(&clone.canonicalize().unwrap()));
        assert!(!children.iter().any(|path| path.starts_with(&source_home)));
    }

    #[test]
    fn intents_protect_backings_and_startup_commits_only_matching_headers() {
        let dir = TempDir::new().unwrap();
        let boxes = dir.path().join("boxes");
        let bases = dir.path().join("bases");
        let disks = boxes.join("box-1/disks");
        std::fs::create_dir_all(&disks).unwrap();
        std::fs::create_dir_all(&bases).unwrap();
        let backing = bases.join("base.ext4");
        std::fs::write(&backing, b"base").unwrap();

        let dependencies = store(&dir);
        dependencies
            .initialize_from_filesystem(&boxes, &bases)
            .unwrap();
        let child = disks.join("disk.qcow2");
        let intent = dependencies.begin(&child, &backing).unwrap();
        assert!(dependencies.has_dependents(&backing).unwrap());
        write_qcow2(&child, Some(&backing));

        let missing_child = disks.join("never-created.qcow2");
        let stale_intent = dependencies.begin(&missing_child, &backing).unwrap();
        assert_ne!(intent, stale_intent);

        dependencies
            .initialize_from_filesystem(&boxes, &bases)
            .unwrap();
        assert_eq!(
            dependencies.backing_for_child(&child).unwrap(),
            Some(backing.canonicalize().unwrap())
        );
        assert_eq!(
            dependencies.backing_for_child(&missing_child).unwrap(),
            None
        );
        assert!(dependencies.has_dependents(&backing).unwrap());
    }

    #[test]
    fn recovered_disk_refreshes_its_backing_edge() {
        let dir = TempDir::new().unwrap();
        let boxes = dir.path().join("boxes");
        let bases = dir.path().join("bases");
        let disks = boxes.join("box-1/disks");
        std::fs::create_dir_all(&disks).unwrap();
        std::fs::create_dir_all(&bases).unwrap();
        let original_backing = bases.join("original.qcow2");
        let recovered_backing = bases.join("recovered.qcow2");
        write_qcow2(&original_backing, None);
        write_qcow2(&recovered_backing, None);
        let child = disks.join("disk.qcow2");
        write_qcow2(&child, Some(&original_backing));

        let dependencies = store(&dir);
        dependencies
            .initialize_from_filesystem(&boxes, &bases)
            .unwrap();
        write_qcow2(&child, Some(&recovered_backing));
        dependencies.reconcile_child_from_disk(&child).unwrap();

        assert!(!dependencies.has_dependents(&original_backing).unwrap());
        assert!(dependencies.has_dependents(&recovered_backing).unwrap());
        assert_eq!(
            dependencies.backing_for_child(&child).unwrap(),
            Some(recovered_backing.canonicalize().unwrap())
        );
    }

    #[test]
    fn an_incomplete_legacy_scan_leaves_the_index_unavailable() {
        let dir = TempDir::new().unwrap();
        let boxes = dir.path().join("boxes");
        let bases = dir.path().join("bases");
        let disks = boxes.join("box-1/disks");
        std::fs::create_dir_all(&disks).unwrap();
        std::fs::create_dir_all(&bases).unwrap();
        let backing = bases.join("base.ext4");
        std::fs::write(&backing, b"base").unwrap();
        std::fs::write(disks.join("broken.qcow2"), b"QFI\xfb").unwrap();

        let dependencies = store(&dir);
        assert!(
            dependencies
                .initialize_from_filesystem(&boxes, &bases)
                .is_err()
        );
        assert!(dependencies.has_dependents(&backing).is_err());
    }

    #[test]
    fn disk_edge_writes_remain_available_while_legacy_index_is_unavailable() {
        let dir = TempDir::new().unwrap();
        let boxes = dir.path().join("boxes");
        let bases = dir.path().join("bases");
        let disks = boxes.join("box-1/disks");
        std::fs::create_dir_all(&disks).unwrap();
        std::fs::create_dir_all(&bases).unwrap();
        let broken = disks.join("broken.qcow2");
        std::fs::write(&broken, b"QFI\xfb").unwrap();

        let dependencies = store(&dir);
        assert!(
            dependencies
                .initialize_from_filesystem(&boxes, &bases)
                .is_err()
        );

        let child = boxes.join("box-2/disks/disk.qcow2");
        let backing = bases.join("healthy.qcow2");
        std::fs::write(&backing, b"healthy").unwrap();
        let intent = dependencies.begin_for_new_disk(&child, &backing).unwrap();
        dependencies.commit(intent).unwrap();

        let conn = dependencies.db.conn();
        let state: bool = conn
            .query_row(
                "SELECT initialized FROM backing_dependency_state WHERE id = 1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(!state);
        let rows: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM backing_dependency WHERE child_path = ?1 AND state = 'committed'",
                [dependencies.normalized_path(&child).unwrap().to_string_lossy().as_ref()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(rows, 1);
    }

    #[test]
    fn a_referenced_incomplete_unpublished_base_keeps_the_index_unavailable() {
        let dir = TempDir::new().unwrap();
        let boxes = dir.path().join("boxes");
        let bases = dir.path().join("bases");
        let disks = boxes.join("box-1/disks");
        std::fs::create_dir_all(&disks).unwrap();
        std::fs::create_dir_all(&bases).unwrap();
        let incomplete_base = bases.join("incomplete.qcow2");
        std::fs::write(&incomplete_base, b"QFI\xfb").unwrap();
        write_qcow2(&disks.join("disk.qcow2"), Some(&incomplete_base));

        let dependencies = store(&dir);
        assert!(
            dependencies
                .initialize_from_filesystem(&boxes, &bases)
                .is_err()
        );
        assert!(dependencies.has_dependents(&incomplete_base).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_legacy_disk_resolves_relative_backing_from_its_target() {
        let dir = TempDir::new().unwrap();
        let boxes = dir.path().join("boxes");
        let bases = dir.path().join("bases");
        let real_disks = dir.path().join("real-disks");
        std::fs::create_dir_all(&boxes).unwrap();
        std::fs::create_dir_all(&bases).unwrap();
        std::fs::create_dir_all(&real_disks).unwrap();
        let backing = real_disks.join("snapshot.qcow2");
        write_qcow2(&backing, None);
        let target = real_disks.join("clone-base.qcow2");
        write_qcow2(&target, Some(Path::new("snapshot.qcow2")));
        std::os::unix::fs::symlink(&target, bases.join("clone-base-link.qcow2")).unwrap();

        let dependencies = store(&dir);
        dependencies
            .initialize_from_filesystem(&boxes, &bases)
            .unwrap();

        assert!(dependencies.has_dependents(&backing).unwrap());
        assert_eq!(
            dependencies.backing_for_child(&target).unwrap(),
            Some(backing.canonicalize().unwrap())
        );
    }

    #[test]
    fn child_prefix_operations_do_not_match_case_sibling_paths() {
        let dir = TempDir::new().unwrap();
        let dependencies = store(&dir);
        let boxes = dir.path().join("boxes");
        let bases = dir.path().join("bases");
        std::fs::create_dir_all(&boxes).unwrap();
        std::fs::create_dir_all(&bases).unwrap();
        dependencies
            .initialize_from_filesystem(&boxes, &bases)
            .unwrap();

        let upper_backing = bases.join("upper.qcow2");
        let lower_backing = bases.join("lower.qcow2");
        dependencies
            .begin(&boxes.join("Foo/disks/pending.qcow2"), &upper_backing)
            .unwrap();
        let lower_pending = dependencies
            .begin(&boxes.join("foo/disks/pending.qcow2"), &lower_backing)
            .unwrap();
        dependencies
            .cancel_intents_under(&boxes.join("Foo"))
            .unwrap();
        assert!(!dependencies.has_dependents(&upper_backing).unwrap());
        assert!(dependencies.has_dependents(&lower_backing).unwrap());
        dependencies.cancel(lower_pending).unwrap();

        let upper_child = boxes.join("Foo/disks/disk.qcow2");
        let lower_child = boxes.join("foo/disks/disk.qcow2");
        let upper = dependencies.begin(&upper_child, &upper_backing).unwrap();
        dependencies.commit(upper).unwrap();
        let lower = dependencies.begin(&lower_child, &lower_backing).unwrap();
        dependencies.commit(lower).unwrap();

        dependencies
            .remove_children_under(&boxes.join("Foo"))
            .unwrap();

        assert!(!dependencies.has_dependents(&upper_backing).unwrap());
        assert!(dependencies.has_dependents(&lower_backing).unwrap());
        assert_eq!(
            dependencies
                .external_backing_paths(&boxes.join("Foo"))
                .unwrap(),
            HashSet::from([stored_path(&lower_backing).unwrap().into()])
        );
    }
}
