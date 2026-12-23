//! Disk backing relation storage (`disk_backing` table).
//!
//! Records the raw qcow2 header relation between a disk and the file it backs
//! onto, so dependency questions can be answered from the DB instead of
//! scanning every qcow2 header. Every COW-child creation writes a row here;
//! snapshot/base/box deletion queries by `backing_path` to find live
//! dependents.
//!
//! See `schema::DISK_BACKING_TABLE` for the column contract.

use super::{Database, db_err};
use boxlite_shared::errors::{BoxliteError, BoxliteResult};

/// What owns a disk in the backing relation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackingOwnerKind {
    Box,
    Snapshot,
    Base,
}

impl BackingOwnerKind {
    pub fn as_str(self) -> &'static str {
        match self {
            BackingOwnerKind::Box => "box",
            BackingOwnerKind::Snapshot => "snapshot",
            BackingOwnerKind::Base => "base",
        }
    }
}

/// One owner of a backing file: `(owner_kind, owner_id)` whose disk at
/// `owner_disk_path` points at the queried `backing_path`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackingOwner {
    pub owner_kind: String,
    pub owner_id: String,
    pub owner_disk_path: String,
    pub state: String,
}

/// One intended relation recorded as `pending` before a disk mutation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NewBackingRelation {
    pub backing_path: String,
    pub owner_kind: BackingOwnerKind,
    pub owner_id: String,
    pub owner_disk_path: String,
}

#[derive(Debug, Clone)]
struct BackingRowSnapshot {
    backing_path: String,
    owner_kind: String,
    owner_id: String,
    owner_disk_path: String,
    state: String,
    op_id: Option<String>,
}

/// Guard for a two-phase disk relation mutation.
///
/// `begin_relation_op` marks all existing rows of the affected owner disks as
/// `pending` and inserts the intended new relations as `pending` *before* the
/// caller touches files. `commit` finalizes the intended rows and drops the
/// superseded ones; `abort_before_fs` restores the snapshot of existing rows.
/// Dropping without either leaves rows `pending`, so later checks fail closed
/// and fall back to header scans until startup recovery resolves them.
pub(crate) struct PendingRelationOp {
    store: DiskBackingStore,
    op_id: String,
    affected_owner_disks: Vec<String>,
    new_relations: Vec<NewBackingRelation>,
    backup: Vec<BackingRowSnapshot>,
    auto_abort: bool,
}

/// Storage for the `disk_backing` table.
#[derive(Clone)]
pub(crate) struct DiskBackingStore {
    db: Database,
}

impl PendingRelationOp {
    /// Arm automatic rollback if this operation is dropped before commit/abort
    /// (for cancellable callers whose filesystem mutation may never start).
    pub(crate) fn arm_auto_abort(mut self) -> Self {
        self.auto_abort = true;
        self
    }

    /// Disable automatic rollback once the filesystem change is committed
    /// (e.g. after an atomic temp dir/file is kept in place).
    pub(crate) fn disarm_auto_abort(&mut self) {
        self.auto_abort = false;
    }

    /// Finalize the pending rows after the filesystem operation succeeded.
    pub(crate) fn commit(self) -> BoxliteResult<()> {
        let store = self.store.clone();
        store.commit_relation_op(self)
    }

    /// Restore pre-operation rows; only valid before any filesystem change.
    pub(crate) fn abort_before_fs(self) -> BoxliteResult<()> {
        let store = self.store.clone();
        store.abort_relation_before_fs(self)
    }
}

impl Drop for PendingRelationOp {
    fn drop(&mut self) {
        if self.auto_abort {
            self.auto_abort = false;
            if let Err(error) = self.store.abort_pending_rows(self) {
                tracing::warn!(op_id = %self.op_id, %error, "Failed to auto-abort pending disk backing relation");
            }
        }
    }
}

impl DiskBackingStore {
    pub(crate) fn new(db: Database) -> Self {
        Self { db }
    }

    /// Record that `owner_disk_path` (owned by `owner_kind`/`owner_id`) has a
    /// header backing onto `backing_path`.
    ///
    /// One disk has at most one current backing, so recording replaces any
    /// previous relation for `owner_disk_path` (a box disk re-pointed by
    /// snapshot create/restore must not keep a stale dependency edge).
    ///
    /// Both paths are stored as given; callers pass canonical paths so that
    /// queries match the canonical backing references written into headers.
    pub(crate) fn record(
        &self,
        backing_path: &str,
        owner_kind: BackingOwnerKind,
        owner_id: &str,
        owner_disk_path: &str,
    ) -> BoxliteResult<()> {
        let conn = self.db.conn();
        let tx = db_err!(conn.unchecked_transaction())?;
        db_err!(tx.execute(
            "DELETE FROM disk_backing WHERE owner_disk_path = ?1",
            rusqlite::params![owner_disk_path],
        ))?;
        db_err!(tx.execute(
            "INSERT OR REPLACE INTO disk_backing \
             (backing_path, owner_kind, owner_id, owner_disk_path, state, op_id) \
             VALUES (?1, ?2, ?3, ?4, 'committed', NULL)",
            rusqlite::params![backing_path, owner_kind.as_str(), owner_id, owner_disk_path],
        ))?;
        db_err!(tx.commit())?;
        Ok(())
    }

    /// Start a two-phase relation mutation. Existing rows for the affected
    /// owner disks become `pending`; new intended relations are inserted as
    /// `pending` in the same transaction. Call before touching files on disk.
    pub(crate) fn begin_relation_op(
        &self,
        affected_owner_disks: &[String],
        new_relations: &[NewBackingRelation],
    ) -> BoxliteResult<PendingRelationOp> {
        let mut affected: Vec<String> = affected_owner_disks
            .iter()
            .map(|path| canonical_path_string(std::path::Path::new(path)))
            .collect();
        let normalized_new: Vec<NewBackingRelation> = new_relations
            .iter()
            .map(|rel| NewBackingRelation {
                backing_path: canonical_path_string(std::path::Path::new(&rel.backing_path)),
                owner_kind: rel.owner_kind,
                owner_id: rel.owner_id.clone(),
                owner_disk_path: canonical_path_string(std::path::Path::new(&rel.owner_disk_path)),
            })
            .collect();
        for rel in &normalized_new {
            if !affected.contains(&rel.owner_disk_path) {
                affected.push(rel.owner_disk_path.clone());
            }
        }
        let op_id = nanoid::nanoid!(8);
        let conn = self.db.conn();
        let mut backup = Vec::new();
        for owner in &affected {
            let mut stmt = db_err!(conn.prepare(
                "SELECT backing_path, owner_kind, owner_id, owner_disk_path, state, op_id \
                 FROM disk_backing WHERE owner_disk_path = ?1"
            ))?;
            let rows = db_err!(stmt.query_map(rusqlite::params![owner], |row| {
                Ok(BackingRowSnapshot {
                    backing_path: row.get(0)?,
                    owner_kind: row.get(1)?,
                    owner_id: row.get(2)?,
                    owner_disk_path: row.get(3)?,
                    state: row.get(4)?,
                    op_id: row.get(5)?,
                })
            }))?;
            for row in rows {
                backup.push(db_err!(row)?);
            }
        }

        // The pending intent must survive a host power loss before any disk
        // file is mutated; use FULL sync for just this commit, then restore.
        db_err!(conn.execute_batch("PRAGMA synchronous=FULL;"))?;
        let tx_result = (|| -> BoxliteResult<()> {
            let tx = db_err!(conn.unchecked_transaction())?;
            for owner in &affected {
                db_err!(tx.execute(
                    "UPDATE disk_backing SET state = 'pending', op_id = ?1 \
                     WHERE owner_disk_path = ?2",
                    rusqlite::params![op_id, owner],
                ))?;
            }
            for rel in &normalized_new {
                db_err!(tx.execute(
                    "INSERT INTO disk_backing \
                     (backing_path, owner_kind, owner_id, owner_disk_path, state, op_id) \
                     VALUES (?1, ?2, ?3, ?4, 'pending', ?5) \
                     ON CONFLICT(backing_path, owner_disk_path) DO UPDATE SET \
                     owner_kind = excluded.owner_kind, owner_id = excluded.owner_id, \
                     state = 'pending', op_id = excluded.op_id",
                    rusqlite::params![
                        rel.backing_path,
                        rel.owner_kind.as_str(),
                        rel.owner_id,
                        rel.owner_disk_path,
                        op_id
                    ],
                ))?;
            }
            db_err!(tx.commit())?;
            Ok(())
        })();
        let restore_result = db_err!(conn.execute_batch("PRAGMA synchronous=NORMAL;"));
        tx_result?;
        restore_result?;
        Ok(PendingRelationOp {
            store: self.clone(),
            op_id,
            affected_owner_disks: affected,
            new_relations: normalized_new,
            backup,
            auto_abort: false,
        })
    }

    /// Finalize a pending relation operation after the filesystem change.
    pub(crate) fn commit_relation_op(&self, mut op: PendingRelationOp) -> BoxliteResult<()> {
        op.auto_abort = false;
        let conn = self.db.conn();
        let tx = db_err!(conn.unchecked_transaction())?;
        for owner in &op.affected_owner_disks {
            let mut stmt = db_err!(tx.prepare(
                "SELECT backing_path, owner_kind, owner_id FROM disk_backing \
                 WHERE owner_disk_path = ?1"
            ))?;
            let rows = db_err!(stmt.query_map(rusqlite::params![owner], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            }))?;
            let mut existing = Vec::new();
            for row in rows {
                existing.push(db_err!(row)?);
            }
            drop(stmt);
            for (backing, kind, id) in existing {
                let intended = op.new_relations.iter().any(|rel| {
                    rel.backing_path == backing
                        && rel.owner_kind.as_str() == kind
                        && rel.owner_id == id
                        && rel.owner_disk_path == *owner
                });
                if intended {
                    db_err!(tx.execute(
                        "UPDATE disk_backing SET state = 'committed', op_id = NULL \
                         WHERE backing_path = ?1 AND owner_disk_path = ?2",
                        rusqlite::params![backing, owner],
                    ))?;
                } else {
                    db_err!(tx.execute(
                        "DELETE FROM disk_backing WHERE backing_path = ?1 AND owner_disk_path = ?2",
                        rusqlite::params![backing, owner],
                    ))?;
                }
            }
            // A pending new relation that was missing for some reason is still
            // inserted as committed.
            for rel in &op.new_relations {
                if rel.owner_disk_path != *owner {
                    continue;
                }
                db_err!(tx.execute(
                    "INSERT OR REPLACE INTO disk_backing \
                     (backing_path, owner_kind, owner_id, owner_disk_path, state, op_id) \
                     VALUES (?1, ?2, ?3, ?4, 'committed', NULL)",
                    rusqlite::params![
                        rel.backing_path,
                        rel.owner_kind.as_str(),
                        rel.owner_id,
                        rel.owner_disk_path
                    ],
                ))?;
            }
        }
        db_err!(tx.commit())?;
        Ok(())
    }

    /// Restore the pre-operation rows. Only call when no filesystem change was
    /// made; otherwise leave the operation pending for recovery/scan fallback.
    pub(crate) fn abort_relation_before_fs(&self, mut op: PendingRelationOp) -> BoxliteResult<()> {
        op.auto_abort = false;
        self.abort_pending_rows(&op)
    }

    fn abort_pending_rows(&self, op: &PendingRelationOp) -> BoxliteResult<()> {
        let conn = self.db.conn();
        let tx = db_err!(conn.unchecked_transaction())?;
        for owner in &op.affected_owner_disks {
            db_err!(tx.execute(
                "DELETE FROM disk_backing WHERE owner_disk_path = ?1 AND op_id = ?2",
                rusqlite::params![owner, op.op_id],
            ))?;
        }
        for row in &op.backup {
            db_err!(tx.execute(
                "INSERT OR REPLACE INTO disk_backing \
                 (backing_path, owner_kind, owner_id, owner_disk_path, state, op_id) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                rusqlite::params![
                    row.backing_path,
                    row.owner_kind,
                    row.owner_id,
                    row.owner_disk_path,
                    row.state,
                    row.op_id
                ],
            ))?;
        }
        db_err!(tx.commit())?;
        Ok(())
    }

    /// Resolve leftover `pending` rows after a crash/restart by reading only
    /// the affected disk headers. Unreadable headers keep their pending rows.
    pub(crate) fn resolve_pending_relations(&self) -> BoxliteResult<usize> {
        let owners: Vec<String> = {
            let conn = self.db.conn();
            let mut stmt = db_err!(conn.prepare(
                "SELECT DISTINCT owner_disk_path FROM disk_backing WHERE state = 'pending'"
            ))?;
            let rows = db_err!(stmt.query_map([], |row| row.get::<_, String>(0)))?;
            let mut result = Vec::new();
            for row in rows {
                result.push(db_err!(row)?);
            }
            result
        };
        let mut resolved = 0;
        for owner in owners {
            let rows: Vec<BackingRowSnapshot> = {
                let conn = self.db.conn();
                let mut stmt = db_err!(conn.prepare(
                    "SELECT backing_path, owner_kind, owner_id, owner_disk_path, state, op_id \
                     FROM disk_backing WHERE owner_disk_path = ?1"
                ))?;
                let rows = db_err!(stmt.query_map(rusqlite::params![&owner], |row| {
                    Ok(BackingRowSnapshot {
                        backing_path: row.get(0)?,
                        owner_kind: row.get(1)?,
                        owner_id: row.get(2)?,
                        owner_disk_path: row.get(3)?,
                        state: row.get(4)?,
                        op_id: row.get(5)?,
                    })
                }))?;
                let mut result = Vec::new();
                for row in rows {
                    result.push(db_err!(row)?);
                }
                result
            };
            let owner_path = std::path::Path::new(&owner);
            // A marker remaining on disk means runtime recovery deliberately
            // skipped this box (live shim, pending restore, checkpoint, or
            // read error). Keep its pending rows until the move is recovered.
            let marker_protected = owner_path.ancestors().skip(1).any(|ancestor| {
                !matches!(
                    ancestor.join(".snapshot_pending").try_exists(),
                    Ok(false)
                )
            });
            if marker_protected {
                tracing::info!(
                    path = %owner,
                    "Keeping pending backing rows while snapshot marker recovery is deferred"
                );
                continue;
            }
            let exists = match owner_path.try_exists() {
                Ok(exists) => exists,
                Err(error) => {
                    tracing::warn!(
                        path = %owner,
                        %error,
                        "Keeping pending backing rows: existence unknown"
                    );
                    continue;
                }
            };
            if !exists {
                let conn = self.db.conn();
                if let Err(error) = db_err!(conn.execute(
                    "DELETE FROM disk_backing WHERE owner_disk_path = ?1",
                    rusqlite::params![&owner],
                )) {
                    tracing::warn!(path = %owner, %error, "Failed to clean pending rows");
                    continue;
                }
                resolved += 1;
                continue;
            }
            match crate::disk::read_backing_file_path(owner_path) {
                Ok(Some(backing)) => {
                    let actual = canonical_path_string(std::path::Path::new(&backing));
                    let chosen = rows
                        .iter()
                        .find(|row| row.backing_path == actual)
                        .or_else(|| rows.iter().find(|row| row.state == "pending"))
                        .or_else(|| rows.first());
                    let Some(chosen) = chosen else { continue };
                    let conn = self.db.conn();
                    let tx = db_err!(conn.unchecked_transaction())?;
                    db_err!(tx.execute(
                        "DELETE FROM disk_backing WHERE owner_disk_path = ?1",
                        rusqlite::params![&owner],
                    ))?;
                    db_err!(tx.execute(
                        "INSERT INTO disk_backing \
                         (backing_path, owner_kind, owner_id, owner_disk_path, state, op_id) \
                         VALUES (?1, ?2, ?3, ?4, 'committed', NULL)",
                        rusqlite::params![actual, chosen.owner_kind, chosen.owner_id, owner],
                    ))?;
                    db_err!(tx.commit())?;
                    resolved += 1;
                }
                Ok(None) => {
                    let conn = self.db.conn();
                    if db_err!(conn.execute(
                        "DELETE FROM disk_backing WHERE owner_disk_path = ?1",
                        rusqlite::params![&owner],
                    ))
                    .is_ok()
                    {
                        resolved += 1;
                    }
                }
                Err(error) => {
                    tracing::warn!(
                        path = %owner,
                        %error,
                        "Keeping pending backing rows: header unreadable"
                    );
                }
            }
        }
        Ok(resolved)
    }

    /// Distinct owner disk paths recorded for `(owner_kind, owner_id)`.
    pub(crate) fn owner_disks_for_owner(
        &self,
        owner_kind: BackingOwnerKind,
        owner_id: &str,
    ) -> BoxliteResult<Vec<String>> {
        let conn = self.db.conn();
        let mut stmt = db_err!(conn.prepare(
            "SELECT DISTINCT owner_disk_path FROM disk_backing \
             WHERE owner_kind = ?1 AND owner_id = ?2"
        ))?;
        let rows = db_err!(
            stmt.query_map(rusqlite::params![owner_kind.as_str(), owner_id], |row| {
                row.get::<_, String>(0)
            })
        )?;
        let mut result = Vec::new();
        for row in rows {
            result.push(db_err!(row)?);
        }
        Ok(result)
    }

    /// Remove every backing row owned by `(owner_kind, owner_id)`.
    ///
    /// Called when the owner's disk is deleted or re-pointed at a new backing
    /// (e.g. a box restored from a different snapshot, or a box removed).
    #[cfg(test)]
    pub(crate) fn remove_for_owner(
        &self,
        owner_kind: BackingOwnerKind,
        owner_id: &str,
    ) -> BoxliteResult<u64> {
        let conn = self.db.conn();
        let rows = db_err!(conn.execute(
            "DELETE FROM disk_backing WHERE owner_kind = ?1 AND owner_id = ?2",
            rusqlite::params![owner_kind.as_str(), owner_id],
        ))?;
        Ok(rows as u64)
    }

    /// Remove a single owner's backing row for a specific disk path.
    pub(crate) fn remove_for_owner_disk(&self, owner_disk_path: &str) -> BoxliteResult<u64> {
        let conn = self.db.conn();
        let rows = db_err!(conn.execute(
            "DELETE FROM disk_backing WHERE owner_disk_path = ?1",
            rusqlite::params![owner_disk_path],
        ))?;
        Ok(rows as u64)
    }

    /// Every owner whose disk backs onto `backing_path` (canonical).
    ///
    /// This is the sole dependency lookup: every managed COW child has a row
    /// synchronized from its disk creation/repoint entry.
    pub(crate) fn owners_depending_on(
        &self,
        backing_path: &str,
    ) -> BoxliteResult<Vec<BackingOwner>> {
        let conn = self.db.conn();
        let mut stmt = db_err!(conn.prepare(
            "SELECT owner_kind, owner_id, owner_disk_path, state FROM disk_backing \
             WHERE backing_path = ?1"
        ))?;
        let rows = db_err!(stmt.query_map(rusqlite::params![backing_path], |row| {
            Ok(BackingOwner {
                owner_kind: row.get(0)?,
                owner_id: row.get(1)?,
                owner_disk_path: row.get(2)?,
                state: row.get(3)?,
            })
        }))?;

        let mut result = Vec::new();
        for row in rows {
            result.push(db_err!(row)?);
        }
        Ok(result)
    }

    /// Owners that can still keep `backing_path` alive.
    ///
    /// Committed rows whose owner disk file no longer exists are stale and are
    /// pruned. Pending rows are always kept (they force header-scan fallback),
    /// and existing owner files are kept without reading their headers.
    pub(crate) fn live_owners_depending_on(
        &self,
        backing_path: &str,
    ) -> BoxliteResult<Vec<BackingOwner>> {
        let owners = self.owners_depending_on(backing_path)?;
        let mut live = Vec::new();
        for owner in owners {
            if owner.state == "committed"
                && matches!(
                    std::path::Path::new(&owner.owner_disk_path).try_exists(),
                    Ok(false)
                )
            {
                let conn = self.db.conn();
                let _ = db_err!(conn.execute(
                    "DELETE FROM disk_backing \
                     WHERE backing_path = ?1 AND owner_disk_path = ?2 AND state = 'committed'",
                    rusqlite::params![backing_path, owner.owner_disk_path],
                ));
                continue;
            }
            live.push(owner);
        }
        Ok(live)
    }

    /// Synchronize the backing row for one managed disk after its header was
    /// created, copied, forked, or replaced.
    ///
    /// This is the single write entry for disk dependency relations: it reads
    /// that one disk's header to learn its parent, then upserts the row (or
    /// drops it when the disk has no backing). Deletion/GC decisions read only
    /// the database.
    pub(crate) fn sync_from_disk(
        &self,
        owner_kind: BackingOwnerKind,
        owner_id: &str,
        owner_disk_path: &std::path::Path,
    ) -> BoxliteResult<()> {
        let owner = canonical_path_string(owner_disk_path);
        match crate::disk::read_backing_file_path(owner_disk_path) {
            Ok(Some(backing)) => self.record(
                &canonical_path_string(std::path::Path::new(&backing)),
                owner_kind,
                owner_id,
                &owner,
            ),
            Ok(None) => {
                self.remove_for_owner_disk(&owner)?;
                Ok(())
            }
            Err(error) => {
                // Leave any existing row in place (fail closed); the disk
                // header may be mid-write or the disk may be replaced later.
                tracing::warn!(
                    path = %owner_disk_path.display(),
                    %error,
                    "Could not read disk header while syncing backing index"
                );
                Ok(())
            }
        }
    }

    /// The parent `backing_path` recorded for one disk path, if any.
    pub(crate) fn backing_of_owner_disk(
        &self,
        owner_disk_path: &str,
    ) -> BoxliteResult<Option<String>> {
        let conn = self.db.conn();
        use rusqlite::OptionalExtension;
        let backing = db_err!(
            conn.query_row(
                "SELECT backing_path FROM disk_backing WHERE owner_disk_path = ?1 LIMIT 1",
                rusqlite::params![owner_disk_path],
                |row| row.get(0),
            )
            .optional()
        )?;
        Ok(backing)
    }

    /// True if anything (any owner) backs onto `backing_path`.
    #[cfg(test)]
    pub(crate) fn has_dependents(&self, backing_path: &str) -> BoxliteResult<bool> {
        let conn = self.db.conn();
        let exists: bool = db_err!(conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM disk_backing WHERE backing_path = ?1)",
            rusqlite::params![backing_path],
            |row| row.get(0),
        ))?;
        Ok(exists)
    }

    /// True when any relation mutation is currently pending (or crashed
    /// before commit). Callers fall back to qcow2 header scans while true.
    pub(crate) fn has_pending(&self) -> BoxliteResult<bool> {
        let conn = self.db.conn();
        let exists: bool = db_err!(conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM disk_backing WHERE state = 'pending')",
            [],
            |row| row.get(0),
        ))?;
        Ok(exists)
    }

    /// Distinct owner disk paths recorded beneath `dir` (canonical path).
    pub(crate) fn owner_disks_under(&self, dir: &str) -> BoxliteResult<Vec<String>> {
        let prefix = format!("{dir}{}", std::path::MAIN_SEPARATOR);
        let escaped = prefix
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_");
        let conn = self.db.conn();
        let mut stmt = db_err!(conn.prepare(
            "SELECT DISTINCT owner_disk_path FROM disk_backing \
             WHERE owner_disk_path LIKE ?1 ESCAPE '\\'"
        ))?;
        let rows = db_err!(
            stmt.query_map(rusqlite::params![format!("{escaped}%")], |row| {
                row.get::<_, String>(0)
            })
        )?;
        let mut result = Vec::new();
        for row in rows {
            result.push(db_err!(row)?);
        }
        Ok(result)
    }

    /// Like [`Self::remove_owner_disks_under`], returning the distinct backing
    /// paths of the removed rows so callers can re-run parent base GC.
    pub(crate) fn remove_owner_disks_under_with_backings(
        &self,
        dir: &str,
    ) -> BoxliteResult<Vec<String>> {
        let prefix = format!("{dir}{}", std::path::MAIN_SEPARATOR);
        let escaped = prefix
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_");
        let like = format!("{escaped}%");
        let conn = self.db.conn();
        let tx = db_err!(conn.unchecked_transaction())?;
        let paths = {
            let mut stmt = db_err!(tx.prepare(
                "SELECT DISTINCT backing_path FROM disk_backing \
                 WHERE owner_disk_path LIKE ?1 ESCAPE '\\'"
            ))?;
            let rows = db_err!(stmt.query_map(rusqlite::params![&like], |row| row.get::<_, String>(0)))?;
            let mut result = Vec::new();
            for row in rows {
                result.push(db_err!(row)?);
            }
            result
        };
        db_err!(tx.execute(
            "DELETE FROM disk_backing WHERE owner_disk_path LIKE ?1 ESCAPE '\\'",
            rusqlite::params![like],
        ))?;
        db_err!(tx.commit())?;
        Ok(paths)
    }

    /// Drop every backing row owned by a disk path beneath `dir`.
    /// Used when an orphaned box directory is finally removed.
    #[cfg(test)]
    pub(crate) fn remove_owner_disks_under(&self, dir: &str) -> BoxliteResult<u64> {
        let prefix = format!("{dir}{}", std::path::MAIN_SEPARATOR);
        let escaped = prefix
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_");
        let conn = self.db.conn();
        let rows = db_err!(conn.execute(
            "DELETE FROM disk_backing WHERE owner_disk_path LIKE ?1 ESCAPE '\\'",
            rusqlite::params![format!("{escaped}%")],
        ))?;
        Ok(rows as u64)
    }

    #[cfg(test)]
    pub(crate) fn all_backing_paths(&self) -> BoxliteResult<Vec<String>> {
        let conn = self.db.conn();
        let mut stmt = db_err!(conn.prepare("SELECT DISTINCT backing_path FROM disk_backing"))?;
        let rows = db_err!(stmt.query_map([], |row| row.get::<_, String>(0)))?;
        let mut result = Vec::new();
        for row in rows {
            result.push(db_err!(row)?);
        }
        Ok(result)
    }

    /// Backing paths from rows that still have a live owner. Committed rows
    /// whose owner disk no longer exists are stale and ignored; pending rows
    /// and files whose existence cannot be checked stay conservative.
    pub(crate) fn live_backing_paths(&self) -> BoxliteResult<Vec<String>> {
        let conn = self.db.conn();
        let mut stmt = db_err!(conn.prepare(
            "SELECT DISTINCT backing_path, owner_disk_path, state FROM disk_backing"
        ))?;
        let rows = db_err!(stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        }))?;
        let mut result = std::collections::HashSet::new();
        for row in rows {
            let (backing, owner, state) = db_err!(row)?;
            if state == "committed"
                && matches!(std::path::Path::new(&owner).try_exists(), Ok(false))
            {
                continue;
            }
            result.insert(backing);
        }
        Ok(result.into_iter().collect())
    }

    /// True if an owner disk outside `dir` points at a backing path inside
    /// `dir`. Internal snapshot-to-snapshot edges inside the same directory do
    /// not keep the orphan directory alive.
    pub(crate) fn has_external_backing_under(&self, dir: &str) -> BoxliteResult<bool> {
        let prefix = format!("{dir}{}", std::path::MAIN_SEPARATOR);
        let escaped = prefix
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_");
        let like = format!("{escaped}%");
        let conn = self.db.conn();
        let exists: bool = db_err!(conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM disk_backing \
             WHERE backing_path LIKE ?1 ESCAPE '\\' \
               AND owner_disk_path NOT LIKE ?1 ESCAPE '\\')",
            rusqlite::params![like],
            |row| row.get(0),
        ))?;
        Ok(exists)
    }

    /// True if any recorded backing path lives beneath `dir` (canonical path).
    #[cfg(test)]
    /// Used at recovery to keep an orphaned box directory whose retained
    /// snapshots are still referenced.
    pub(crate) fn has_backing_under(&self, dir: &str) -> BoxliteResult<bool> {
        let prefix = format!("{dir}{}", std::path::MAIN_SEPARATOR);
        let escaped = prefix
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_");
        let conn = self.db.conn();
        let exists: bool = db_err!(conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM disk_backing WHERE backing_path LIKE ?1 ESCAPE '\\')",
            rusqlite::params![format!("{escaped}%")],
            |row| row.get(0),
        ))?;
        Ok(exists)
    }
}

/// Convenience: canonicalize a path for storage/query. When the file itself
/// is missing (e.g. just unlinked), canonicalize its existing parent so the
/// result still matches the canonical path stored earlier (macOS `/tmp` vs
/// `/private/tmp`, symlinked home directories).
pub(crate) fn canonical_path_string(path: &std::path::Path) -> String {
    if let Ok(canonical) = path.canonicalize() {
        return canonical.to_string_lossy().into_owned();
    }
    // Resolve the deepest existing ancestor so paths whose directory does not
    // exist yet (e.g. a not-yet-moved box home) still match later canonical
    // queries once created.
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut current = path;
    while let Some(parent) = current.parent() {
        if let Some(name) = current.file_name() {
            tail.push(name.to_os_string());
        }
        if let Ok(mut canonical) = parent.canonicalize() {
            for component in tail.iter().rev() {
                canonical.push(component);
            }
            return canonical.to_string_lossy().into_owned();
        }
        current = parent;
    }
    path.to_string_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn store() -> DiskBackingStore {
        let dir = TempDir::new().unwrap();
        let db = Database::open(&dir.keep().join("t.db")).unwrap();
        DiskBackingStore::new(db)
    }

    #[test]
    fn record_and_query_roundtrip() {
        let s = store();
        s.record(
            "/bases/x.qcow2",
            BackingOwnerKind::Box,
            "box-3",
            "/boxes/box-3/disks/disk.qcow2",
        )
        .unwrap();
        assert!(s.has_dependents("/bases/x.qcow2").unwrap());
        let owners = s.owners_depending_on("/bases/x.qcow2").unwrap();
        assert_eq!(owners.len(), 1);
        assert_eq!(owners[0].owner_id, "box-3");
        assert_eq!(owners[0].owner_kind, "box");
        assert!(!s.has_backing_under("/boxes").unwrap());
        s.record(
            "/boxes/box-3/snapshots/S1/disk.qcow2",
            BackingOwnerKind::Base,
            "base-1",
            "/bases/base-1.qcow2",
        )
        .unwrap();
        assert!(s.has_backing_under("/boxes").unwrap());
        assert!(s.has_backing_under("/boxes/box-3").unwrap());
        assert!(!s.has_backing_under("/box").unwrap());
        assert_eq!(s.remove_owner_disks_under("/boxes/box-3").unwrap(), 1);
        assert!(s.owners_depending_on("/bases/x.qcow2").unwrap().is_empty());
    }

    #[test]
    fn record_is_idempotent() {
        let s = store();
        s.record("/b", BackingOwnerKind::Snapshot, "s1", "/o")
            .unwrap();
        s.record("/b", BackingOwnerKind::Snapshot, "s1", "/o")
            .unwrap();
        assert_eq!(s.owners_depending_on("/b").unwrap().len(), 1);
    }

    #[test]
    fn record_replaces_previous_backing_for_same_disk() {
        let s = store();
        s.record("/old", BackingOwnerKind::Box, "box-1", "/disk")
            .unwrap();
        s.record("/new", BackingOwnerKind::Box, "box-1", "/disk")
            .unwrap();
        assert!(!s.has_dependents("/old").unwrap());
        assert!(s.has_dependents("/new").unwrap());
        assert_eq!(s.owners_depending_on("/new").unwrap().len(), 1);
    }

    #[test]
    fn remove_for_owner_clears_rows() {
        let s = store();
        s.record("/b", BackingOwnerKind::Box, "box-1", "/o")
            .unwrap();
        assert_eq!(
            s.remove_for_owner(BackingOwnerKind::Box, "box-1").unwrap(),
            1
        );
        assert!(!s.has_dependents("/b").unwrap());
    }

    #[test]
    fn remove_for_owner_disk_clears_row() {
        let s = store();
        s.record("/b", BackingOwnerKind::Box, "box-1", "/o")
            .unwrap();
        assert_eq!(s.remove_for_owner_disk("/o").unwrap(), 1);
        assert!(!s.has_dependents("/b").unwrap());
    }

    #[test]
    fn sync_from_disk_tracks_backing_and_clears_when_detached() {
        use crate::disk::{BackingFormat, Qcow2Helper};

        let dir = TempDir::new().unwrap();
        let db = Database::open(&dir.path().join("t.db")).unwrap();
        let s = DiskBackingStore::new(db);
        let base = dir.path().join("base.qcow2");
        Qcow2Helper::create_disk(&base, true).unwrap();
        let child = dir.path().join("disk.qcow2");
        Qcow2Helper::create_cow_child_disk(&base, BackingFormat::Qcow2, &child, 1024 * 1024)
            .unwrap()
            .leak();

        s.sync_from_disk(BackingOwnerKind::Box, "box-1", &child)
            .unwrap();
        let base_canonical = canonical_path_string(&base);
        let child_canonical = canonical_path_string(&child);
        assert_eq!(
            s.backing_of_owner_disk(&child_canonical).unwrap(),
            Some(base_canonical.clone())
        );
        assert!(s.has_dependents(&base_canonical).unwrap());

        // Replace the child with a standalone disk (detached backing); sync
        // drops the old edge instead of keeping a stale dependency.
        std::fs::remove_file(&child).unwrap();
        Qcow2Helper::create_disk(&child, true).unwrap();
        s.sync_from_disk(BackingOwnerKind::Box, "box-1", &child)
            .unwrap();
        assert!(s.backing_of_owner_disk(&child_canonical).unwrap().is_none());
        assert!(!s.has_dependents(&base_canonical).unwrap());
    }

    #[test]
    fn sync_from_disk_keeps_existing_row_on_unreadable_header() {
        use crate::disk::{BackingFormat, Qcow2Helper};

        let dir = TempDir::new().unwrap();
        let db = Database::open(&dir.path().join("t.db")).unwrap();
        let s = DiskBackingStore::new(db);
        let base = dir.path().join("base.qcow2");
        Qcow2Helper::create_disk(&base, true).unwrap();
        let child = dir.path().join("disk.qcow2");
        Qcow2Helper::create_cow_child_disk(&base, BackingFormat::Qcow2, &child, 1024 * 1024)
            .unwrap()
            .leak();
        s.sync_from_disk(BackingOwnerKind::Box, "box-1", &child)
            .unwrap();
        let base_canonical = canonical_path_string(&base);

        // Truncated header: sync fails closed and keeps the recorded edge.
        std::fs::write(&child, b"QFI\xfb").unwrap();
        s.sync_from_disk(BackingOwnerKind::Box, "box-1", &child)
            .unwrap();
        assert!(s.has_dependents(&base_canonical).unwrap());
        assert_eq!(
            s.backing_of_owner_disk(&canonical_path_string(&child))
                .unwrap(),
            Some(base_canonical)
        );
    }

    #[test]
    fn all_backing_paths_lists_distinct_targets() {
        let s = store();
        s.record("/b1", BackingOwnerKind::Box, "b1", "/o1").unwrap();
        s.record("/b1", BackingOwnerKind::Box, "b2", "/o2").unwrap();
        s.record("/b2", BackingOwnerKind::Box, "b3", "/o3").unwrap();
        let mut paths = s.all_backing_paths().unwrap();
        paths.sort();
        assert_eq!(paths, vec!["/b1", "/b2"]);
    }

    #[test]
    fn pending_relation_op_commit_finalizes_new_and_drops_old_rows() {
        let s = store();
        s.record("/old-parent", BackingOwnerKind::Box, "box-1", "/disk")
            .unwrap();
        let new_rel = NewBackingRelation {
            backing_path: "/new-parent".into(),
            owner_kind: BackingOwnerKind::Box,
            owner_id: "box-1".into(),
            owner_disk_path: "/disk".into(),
        };
        let op = s.begin_relation_op(&["/disk".into()], &[new_rel]).unwrap();
        assert!(s.has_pending().unwrap());
        let old_owners = s.owners_depending_on("/old-parent").unwrap();
        assert_eq!(old_owners.len(), 1);
        assert_eq!(old_owners[0].state, "pending");
        let new_owners = s.owners_depending_on("/new-parent").unwrap();
        assert_eq!(new_owners.len(), 1);
        assert_eq!(new_owners[0].state, "pending");

        op.commit().unwrap();
        assert!(!s.has_pending().unwrap());
        assert!(s.owners_depending_on("/old-parent").unwrap().is_empty());
        let new_owners = s.owners_depending_on("/new-parent").unwrap();
        assert_eq!(new_owners.len(), 1);
        assert_eq!(new_owners[0].state, "committed");
    }

    #[test]
    fn pending_relation_op_abort_restores_previous_rows() {
        let s = store();
        s.record("/parent", BackingOwnerKind::Box, "box-1", "/disk")
            .unwrap();
        let new_rel = NewBackingRelation {
            backing_path: "/other".into(),
            owner_kind: BackingOwnerKind::Box,
            owner_id: "box-1".into(),
            owner_disk_path: "/disk".into(),
        };
        let op = s.begin_relation_op(&["/disk".into()], &[new_rel]).unwrap();
        assert!(s.has_pending().unwrap());
        op.abort_before_fs().unwrap();
        assert!(!s.has_pending().unwrap());
        let owners = s.owners_depending_on("/parent").unwrap();
        assert_eq!(owners.len(), 1);
        assert_eq!(owners[0].state, "committed");
        assert!(s.owners_depending_on("/other").unwrap().is_empty());
    }

    #[test]
    fn resolve_pending_relations_commits_matching_header_and_drops_missing() {
        use crate::disk::{BackingFormat, Qcow2Helper};

        let dir = TempDir::new().unwrap();
        let db = Database::open(&dir.path().join("t.db")).unwrap();
        let s = DiskBackingStore::new(db);
        let base = dir.path().join("base.qcow2");
        Qcow2Helper::create_disk(&base, true).unwrap();
        let child = dir.path().join("disk.qcow2");
        Qcow2Helper::create_cow_child_disk(&base, BackingFormat::Qcow2, &child, 1024 * 1024)
            .unwrap()
            .leak();
        let base_canonical = canonical_path_string(&base);
        let child_canonical = canonical_path_string(&child);
        let op = s
            .begin_relation_op(
                std::slice::from_ref(&child_canonical),
                &[NewBackingRelation {
                    backing_path: base_canonical.clone(),
                    owner_kind: BackingOwnerKind::Box,
                    owner_id: "box-1".into(),
                    owner_disk_path: child_canonical.clone(),
                }],
            )
            .unwrap();
        drop(op);
        assert!(s.has_pending().unwrap());

        // A pending row whose disk file does not exist is stale and removed.
        let missing = canonical_path_string(&dir.path().join("missing.qcow2"));
        let stale = s
            .begin_relation_op(
                std::slice::from_ref(&missing),
                &[NewBackingRelation {
                    backing_path: base_canonical.clone(),
                    owner_kind: BackingOwnerKind::Box,
                    owner_id: "box-2".into(),
                    owner_disk_path: missing.clone(),
                }],
            )
            .unwrap();
        drop(stale);

        assert_eq!(s.resolve_pending_relations().unwrap(), 2);
        assert!(!s.has_pending().unwrap());
        let owners = s.owners_depending_on(&base_canonical).unwrap();
        assert_eq!(owners.len(), 1);
        assert_eq!(owners[0].owner_id, "box-1");
        assert_eq!(owners[0].state, "committed");
        assert_eq!(
            s.backing_of_owner_disk(&child_canonical).unwrap(),
            Some(base_canonical)
        );
    }

    #[test]
    fn dropped_pending_op_stays_pending_until_resolved() {
        let s = store();
        s.record("/parent", BackingOwnerKind::Box, "box-1", "/disk")
            .unwrap();
        let op = s.begin_relation_op(&["/disk".into()], &[]).unwrap();
        assert!(s.has_pending().unwrap());
        drop(op);
        assert!(s.has_pending().unwrap());
        let owners = s.owners_depending_on("/parent").unwrap();
        assert_eq!(owners.len(), 1);
        assert_eq!(owners[0].state, "pending");
    }

    #[test]
    fn resolve_pending_relations_keeps_row_when_header_unreadable() {
        use crate::disk::{BackingFormat, Qcow2Helper};

        let dir = TempDir::new().unwrap();
        let db = Database::open(&dir.path().join("t.db")).unwrap();
        let s = DiskBackingStore::new(db);
        let base = dir.path().join("base.qcow2");
        Qcow2Helper::create_disk(&base, true).unwrap();
        let child = dir.path().join("disk.qcow2");
        Qcow2Helper::create_cow_child_disk(&base, BackingFormat::Qcow2, &child, 1024 * 1024)
            .unwrap()
            .leak();
        let base_canonical = canonical_path_string(&base);
        let child_canonical = canonical_path_string(&child);
        let op = s
            .begin_relation_op(
                std::slice::from_ref(&child_canonical),
                &[NewBackingRelation {
                    backing_path: base_canonical.clone(),
                    owner_kind: BackingOwnerKind::Box,
                    owner_id: "box-1".into(),
                    owner_disk_path: child_canonical.clone(),
                }],
            )
            .unwrap();
        drop(op);
        // Corrupt the affected header: recovery must leave the row pending.
        std::fs::write(&child, b"QFI\xfb").unwrap();
        assert_eq!(s.resolve_pending_relations().unwrap(), 0);
        assert!(s.has_pending().unwrap());
        let owners = s.owners_depending_on(&base_canonical).unwrap();
        assert_eq!(owners.len(), 1);
        assert_eq!(owners[0].state, "pending");
    }

    #[test]
    fn live_owners_prunes_missing_committed_owner_after_recovery() {
        use crate::disk::{BackingFormat, Qcow2Helper};

        let dir = TempDir::new().unwrap();
        let db = Database::open(&dir.path().join("t.db")).unwrap();
        let s = DiskBackingStore::new(db);
        let base = dir.path().join("base.qcow2");
        Qcow2Helper::create_disk(&base, true).unwrap();
        let child = dir.path().join("disk.qcow2");
        Qcow2Helper::create_cow_child_disk(&base, BackingFormat::Qcow2, &child, 1024 * 1024)
            .unwrap()
            .leak();
        let base_canonical = canonical_path_string(&base);
        let child_canonical = canonical_path_string(&child);
        let op = s
            .begin_relation_op(
                std::slice::from_ref(&child_canonical),
                &[NewBackingRelation {
                    backing_path: base_canonical.clone(),
                    owner_kind: BackingOwnerKind::Box,
                    owner_id: "box-1".into(),
                    owner_disk_path: child_canonical.clone(),
                }],
            )
            .unwrap();
        drop(op);
        // Recovery commits the row for the existing owner file.
        s.resolve_pending_relations().unwrap();
        assert_eq!(
            s.live_owners_depending_on(&base_canonical).unwrap().len(),
            1
        );

        // The orphan owner disk disappears (e.g. orphan cleanup). The next
        // dependency check prunes the stale committed row instead of blocking
        // the parent forever.
        std::fs::remove_file(&child).unwrap();
        assert!(
            s.live_owners_depending_on(&base_canonical)
                .unwrap()
                .is_empty()
        );
        assert!(
            s.owners_depending_on(&base_canonical).unwrap().is_empty(),
            "missing committed owner row should be pruned"
        );
    }

    #[test]
    fn live_owners_keeps_committed_row_when_existing_owner_is_unreadable() {
        let dir = TempDir::new().unwrap();
        let db = Database::open(&dir.path().join("t.db")).unwrap();
        let s = DiskBackingStore::new(db);
        let owner = dir.path().join("disk.qcow2");
        std::fs::write(&owner, b"unreadable").unwrap();
        let owner_canonical = canonical_path_string(&owner);
        s.record("/parent", BackingOwnerKind::Box, "box-1", &owner_canonical)
            .unwrap();
        assert_eq!(s.live_owners_depending_on("/parent").unwrap().len(), 1);
    }

    #[test]
    fn has_external_backing_under_ignores_internal_edges() {
        let s = store();
        let dir = "/orphan/snapshots";
        // Internal edge S2 -> S1 while both owner and backing live in the dir.
        s.record(
            "/orphan/snapshots/S1/disk.qcow2",
            BackingOwnerKind::Snapshot,
            "S2",
            "/orphan/snapshots/S2/disk.qcow2",
        )
        .unwrap();
        assert!(s.has_backing_under(dir).unwrap());
        assert!(!s.has_external_backing_under(dir).unwrap());

        // External owner pointing into the dir must keep it alive.
        s.record(
            "/orphan/snapshots/S2/disk.qcow2",
            BackingOwnerKind::Base,
            "base0001",
            "/bases/base0001.qcow2",
        )
        .unwrap();
        assert!(s.has_external_backing_under(dir).unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn live_owners_keeps_row_when_owner_existence_cannot_be_checked() {
        use std::os::unix::fs::PermissionsExt;

        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let dir = TempDir::new().unwrap();
        let db = Database::open(&dir.path().join("t.db")).unwrap();
        let s = DiskBackingStore::new(db);
        let parent = dir.path().join("restricted");
        std::fs::create_dir(&parent).unwrap();
        let owner = parent.join("disk.qcow2");
        std::fs::write(&owner, b"owner").unwrap();
        let owner_canonical = canonical_path_string(&owner);
        s.record("/parent", BackingOwnerKind::Box, "box-1", &owner_canonical)
            .unwrap();

        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o000)).unwrap();
        let result = s.live_owners_depending_on("/parent").unwrap();
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            result.len(),
            1,
            "permission error must keep the committed dependency row"
        );
    }

    #[test]
    fn begin_relation_op_restores_connection_synchronous_mode() {
        let dir = TempDir::new().unwrap();
        let db = Database::open(&dir.path().join("t.db")).unwrap();
        let before: i64 = db
            .conn()
            .query_row("PRAGMA synchronous", [], |row| row.get(0))
            .unwrap();
        let s = DiskBackingStore::new(db);
        let op = s
            .begin_relation_op(
                &["/disk".into()],
                &[NewBackingRelation {
                    backing_path: "/parent".into(),
                    owner_kind: BackingOwnerKind::Box,
                    owner_id: "box-1".into(),
                    owner_disk_path: "/disk".into(),
                }],
            )
            .unwrap();
        op.abort_before_fs().unwrap();
        let after: i64 =
            s.db.conn()
                .query_row("PRAGMA synchronous", [], |row| row.get(0))
                .unwrap();
        assert_eq!(before, after);
    }

    #[test]
    fn live_backing_paths_prunes_missing_committed_owner_only() {
        let dir = TempDir::new().unwrap();
        let db = Database::open(&dir.path().join("t.db")).unwrap();
        let s = DiskBackingStore::new(db);
        let existing = dir.path().join("owner.qcow2");
        std::fs::write(&existing, b"owner").unwrap();
        let existing = canonical_path_string(&existing);
        let missing = canonical_path_string(&dir.path().join("missing.qcow2"));
        s.record("/base-a", BackingOwnerKind::Box, "box-1", &existing)
            .unwrap();
        s.record("/base-b", BackingOwnerKind::Box, "box-2", &missing)
            .unwrap();
        let live = s.live_backing_paths().unwrap();
        assert!(live.contains(&"/base-a".to_string()));
        assert!(!live.contains(&"/base-b".to_string()));

        // Pending rows stay conservative even when the owner path is absent.
        let op = s
            .begin_relation_op(
                std::slice::from_ref(&missing),
                &[NewBackingRelation {
                    backing_path: "/base-c".into(),
                    owner_kind: BackingOwnerKind::Box,
                    owner_id: "box-2".into(),
                    owner_disk_path: missing.clone(),
                }],
            )
            .unwrap();
        let live = s.live_backing_paths().unwrap();
        assert!(live.contains(&"/base-c".to_string()));
        op.abort_before_fs().unwrap();
    }

    #[test]
    fn resolve_pending_relations_skips_owners_with_snapshot_marker() {
        use crate::disk::{BackingFormat, Qcow2Helper};

        let dir = TempDir::new().unwrap();
        let db = Database::open(&dir.path().join("t.db")).unwrap();
        let s = DiskBackingStore::new(db);
        let box_home = dir.path().join("boxes/b1");
        std::fs::create_dir_all(box_home.join("snapshots/S2")).unwrap();
        std::fs::create_dir_all(box_home.join("disks")).unwrap();
        let base = dir.path().join("base.qcow2");
        Qcow2Helper::create_disk(&base, true).unwrap();
        let snap_disk = box_home.join("snapshots/S2/disk.qcow2");
        Qcow2Helper::create_cow_child_disk(&base, BackingFormat::Qcow2, &snap_disk, 1024 * 1024)
            .unwrap()
            .leak();
        let container = box_home.join("disks/disk.qcow2");
        std::fs::write(
            box_home.join(".snapshot_pending"),
            serde_json::json!({
                "snapshot_dir": snap_disk.parent().unwrap().to_string_lossy(),
                "container_disk": container.to_string_lossy(),
            })
            .to_string(),
        )
        .unwrap();
        let base_canonical = canonical_path_string(&base);
        let snap_canonical = canonical_path_string(&snap_disk);
        let container_canonical = canonical_path_string(&container);
        let op = s
            .begin_relation_op(
                &[snap_canonical.clone(), container_canonical.clone()],
                &[
                    NewBackingRelation {
                        backing_path: base_canonical.clone(),
                        owner_kind: BackingOwnerKind::Snapshot,
                        owner_id: "snap-s2".into(),
                        owner_disk_path: snap_canonical.clone(),
                    },
                    NewBackingRelation {
                        backing_path: base_canonical.clone(),
                        owner_kind: BackingOwnerKind::Box,
                        owner_id: "b1".into(),
                        owner_disk_path: container_canonical,
                    },
                ],
            )
            .unwrap();
        drop(op);
        assert_eq!(s.resolve_pending_relations().unwrap(), 0);
        assert!(
            s.owners_depending_on(&base_canonical)
                .unwrap()
                .iter()
                .all(|owner| owner.state == "pending"),
            "marker-protected owners must stay pending"
        );

        std::fs::remove_file(box_home.join(".snapshot_pending")).unwrap();
        assert_eq!(s.resolve_pending_relations().unwrap(), 2);
        let owners = s.owners_depending_on(&base_canonical).unwrap();
        assert_eq!(owners.len(), 1, "missing container row is dropped");
        assert_eq!(owners[0].owner_id, "snap-s2");
        assert_eq!(owners[0].state, "committed");
        assert!(!s.has_pending().unwrap());
    }
}
