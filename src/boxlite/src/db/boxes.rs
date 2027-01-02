//! Box storage operations using JSON blob pattern.
//!
//! Follows Podman's design:
//! - BoxConfig: Immutable configuration (stored once at creation)
//! - BoxState: Mutable state (updated during lifecycle)
//!
//! Each table has queryable columns for filtering + JSON blob for full struct.

pub(crate) mod mounts;
pub(crate) mod outbound;
pub(crate) mod proxy;

use chrono::Utc;
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
#[cfg(any(test, feature = "test-support"))]
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

use crate::BaseDiskID;
use crate::litebox::config::BoxConfig;
use crate::runtime::id::BoxID;
use crate::runtime::types::BoxState;
use boxlite_shared::errors::{BoxliteError, BoxliteResult};

use super::{Database, db_err};

const SQL_LOAD_PAIR_BY_ID: &str =
    "SELECT c.json, s.json FROM box_config c JOIN box_state s ON c.id = s.id WHERE c.id = ?1";
const SQL_LOAD_PAIR_BY_NAME: &str = "SELECT c.json, s.json FROM box_config c JOIN box_state s ON c.id = s.id WHERE c.name = ?1 LIMIT 1";
const SQL_FIND_ID_BY_EXACT_ID: &str =
    "SELECT c.id FROM box_config c JOIN box_state s ON c.id = s.id WHERE c.id = ?1";
const SQL_FIND_ID_BY_NAME: &str =
    "SELECT c.id FROM box_config c JOIN box_state s ON c.id = s.id WHERE c.name = ?1 LIMIT 1";
const SQL_FIND_IDS_ALL: &str = "SELECT c.id FROM box_config c JOIN box_state s ON c.id = s.id ORDER BY c.created_at DESC, c.rowid DESC";
const SQL_FIND_IDS_BY_PREFIX_BOUNDED: &str = "SELECT c.id FROM box_config c JOIN box_state s ON c.id = s.id WHERE c.id >= ?1 AND c.id < ?2 ORDER BY c.created_at DESC, c.rowid DESC";
const SQL_FIND_IDS_BY_PREFIX_UNBOUNDED: &str = "SELECT c.id FROM box_config c JOIN box_state s ON c.id = s.id WHERE c.id >= ?1 ORDER BY c.created_at DESC, c.rowid DESC";
const SQL_EXISTS_BY_ID: &str =
    "SELECT 1 FROM box_config c JOIN box_state s ON c.id = s.id WHERE c.id = ?1 LIMIT 1";

/// Host-only provenance supplied when persisting a new native Box.
#[derive(Clone, Copy)]
pub(crate) enum BoxOrigin<'a> {
    Clone(&'a BaseDiskID),
    Restore(&'a str),
}

/// Box storage wrapping Database.
///
/// Manages BoxConfig (immutable) and BoxState (mutable) tables.
/// Uses JSON blob pattern for flexibility with queryable columns for performance.
#[derive(Clone)]
pub struct BoxStore {
    db: Database,
    #[cfg(test)]
    pub(crate) hide_outbound_result: Arc<std::sync::atomic::AtomicBool>,
    #[cfg(test)]
    pub(crate) before_outbound_read: Arc<parking_lot::Mutex<Option<outbound::ReadProbe>>>,
    #[cfg(any(test, feature = "test-support"))]
    config_reads: Arc<AtomicUsize>,
    #[cfg(any(test, feature = "test-support"))]
    state_reads: Arc<AtomicUsize>,
}

struct SyncFullGuard<'a>(parking_lot::MutexGuard<'a, rusqlite::Connection>);
impl Drop for SyncFullGuard<'_> {
    fn drop(&mut self) {
        let _ = self.0.execute_batch("PRAGMA synchronous=NORMAL;");
    }
}

impl BoxStore {
    /// Create a new BoxStore from a Database.
    pub fn new(db: Database) -> Self {
        Self {
            db,
            #[cfg(test)]
            hide_outbound_result: Default::default(),
            #[cfg(test)]
            before_outbound_read: Default::default(),
            #[cfg(any(test, feature = "test-support"))]
            config_reads: Arc::new(AtomicUsize::new(0)),
            #[cfg(any(test, feature = "test-support"))]
            state_reads: Arc::new(AtomicUsize::new(0)),
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    #[cfg_attr(not(test), expect(dead_code, reason = "unit-test instrumentation"))]
    pub fn reset_read_counts(&self) {
        self.config_reads.store(0, Ordering::Relaxed);
        self.state_reads.store(0, Ordering::Relaxed);
    }

    #[cfg(any(test, feature = "test-support"))]
    #[cfg_attr(not(test), expect(dead_code, reason = "unit-test instrumentation"))]
    pub fn read_counts(&self) -> (usize, usize) {
        (
            self.config_reads.load(Ordering::Relaxed),
            self.state_reads.load(Ordering::Relaxed),
        )
    }

    /// Get a reference to the underlying database.
    #[allow(dead_code)] // Used by snapshots (temporarily disabled)
    pub(crate) fn db(&self) -> Database {
        self.db.clone()
    }

    // ========================================================================
    // BoxConfig operations (immutable after creation)
    // ========================================================================

    /// Load box configuration by ID.
    #[allow(dead_code)] // API symmetry with load_state
    pub fn load_config(&self, box_id: &str) -> BoxliteResult<Option<BoxConfig>> {
        #[cfg(any(test, feature = "test-support"))]
        self.config_reads.fetch_add(1, Ordering::Relaxed);
        let conn = self.db.conn();

        let json: Option<String> = db_err!(
            conn.query_row(
                "SELECT json FROM box_config WHERE id = ?1",
                params![box_id],
                |row| row.get(0),
            )
            .optional()
        )?;

        match json {
            Some(j) => {
                let config: BoxConfig = serde_json::from_str(&j).map_err(|e| {
                    BoxliteError::Database(format!("Failed to deserialize config: {}", e))
                })?;
                Ok(Some(config))
            }
            None => Ok(None),
        }
    }

    /// Delete box configuration (and state via CASCADE).
    pub fn delete(&self, box_id: &str) -> BoxliteResult<bool> {
        let conn = self.db.conn();
        let rows_affected =
            db_err!(conn.execute("DELETE FROM box_config WHERE id = ?1", params![box_id],))?;
        Ok(rows_affected > 0)
    }

    // ========================================================================
    // BoxState operations (mutable)
    // ========================================================================

    /// Load box state by ID.
    pub fn load_state(&self, box_id: &str) -> BoxliteResult<Option<BoxState>> {
        let json = db_err!(self.state_json(&self.db.conn(), box_id))?;
        Self::parse_state(json)
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub(crate) fn try_load_state(&self, box_id: &str) -> BoxliteResult<BoxState> {
        let json = self
            .db
            .try_operation(|conn| self.state_json(conn, box_id))?;
        Self::parse_state(json)?.ok_or_else(|| BoxliteError::NotFound(box_id.to_owned()))
    }

    fn state_json(&self, conn: &Connection, box_id: &str) -> rusqlite::Result<Option<String>> {
        #[cfg(any(test, feature = "test-support"))]
        self.state_reads.fetch_add(1, Ordering::Relaxed);
        conn.query_row(
            "SELECT json FROM box_state WHERE id = ?1",
            [box_id],
            |row| row.get(0),
        )
        .optional()
    }

    fn parse_state(json: Option<String>) -> BoxliteResult<Option<BoxState>> {
        match json {
            Some(j) => {
                let state: BoxState = serde_json::from_str(&j).map_err(|e| {
                    BoxliteError::Database(format!("Failed to deserialize state: {}", e))
                })?;
                Ok(Some(state))
            }
            None => Ok(None),
        }
    }

    /// Update box state.
    ///
    /// Updates queryable columns and JSON while preserving runtime overrides from the row.
    /// Returns error if box doesn't exist (Podman pattern: verify RowsAffected).
    pub fn update_state(&self, box_id: &str, state: &BoxState) -> BoxliteResult<()> {
        Self::write_state(&self.db.conn(), box_id, state, None)
    }

    /// The lifecycle owner sets the restriction before releasing a captured
    /// disk. An older state snapshot must neither clear it nor resurrect it.
    pub(crate) fn change_migration_source(
        &self,
        box_id: &str,
        expected: Option<&str>,
        next: Option<&str>,
    ) -> BoxliteResult<()> {
        let guard = SyncFullGuard(self.db.conn());
        db_err!(guard.0.execute_batch("PRAGMA synchronous=FULL;"))?;
        let changed = db_err!(guard.0.execute(
            "UPDATE box_state SET json = json_set(json, '$.migration_source', ?3)
             WHERE id = ?1 AND json_extract(json, '$.migration_source') IS ?2",
            params![box_id, expected, next],
        ))?;
        if changed != 1 {
            return Err(BoxliteError::InvalidState(
                "migration source changed".into(),
            ));
        }
        Ok(())
    }

    /// The exit watcher retries after releasing lifecycle admission. A busy
    /// writer must therefore yield here without holding the SDK connection.
    pub(crate) fn try_write_exit(
        db_path: &std::path::Path,
        box_id: &str,
        state: &BoxState,
    ) -> BoxliteResult<()> {
        let conn = db_err!(rusqlite::Connection::open_with_flags(
            db_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE,
        ))?;
        db_err!(conn.busy_timeout(std::time::Duration::ZERO))?;
        db_err!(conn.execute_batch("PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON;"))?;
        Self::write_state(&conn, box_id, state, None)
    }

    /// Atomically consume a pending memory checkpoint restore latch for `box_id`
    /// and bind it to `shim_pid` before the shim reads its launch config.
    ///
    /// Temporarily raises SQLite `PRAGMA synchronous=FULL` (restored to `NORMAL`
    /// on drop) and runs inside an `IMMEDIATE` transaction so power loss cannot
    /// roll back consumption and concurrent starts cannot consume twice.
    pub fn consume_memory_restore(&self, box_id: &str, shim_pid: u32) -> BoxliteResult<BoxState> {
        let mut guard = SyncFullGuard(self.db.conn());
        db_err!(guard.0.execute_batch("PRAGMA synchronous=FULL;"))?;

        let tx = db_err!(
            guard
                .0
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        )?;
        let json: Option<String> = db_err!(
            tx.query_row(
                "SELECT json FROM box_state WHERE id = ?1",
                params![box_id],
                |row| row.get(0),
            )
            .optional()
        )?;
        let Some(json) = json else {
            return Err(BoxliteError::NotFound(box_id.to_string()));
        };
        let mut state: BoxState = serde_json::from_str(&json)
            .map_err(|e| BoxliteError::Database(format!("Failed to deserialize state: {e}")))?;

        if !state.pending_memory_restore || state.status.is_active() || state.pid.is_some() {
            return Err(BoxliteError::InvalidState(
                "memory restore already consumed".into(),
            ));
        }

        state.pending_memory_restore = false;
        state.pending_memory_restore_guest_rootfs = None;
        state.set_pid(Some(shim_pid));
        state.started_at = None;
        state.rootfs_initialized = Some(true);

        Self::write_state(&tx, box_id, &state, None)?;
        db_err!(tx.commit())?;
        Ok(state)
    }

    /// Write the lifecycle state, keeping what the row holds besides it: the
    /// runtime overrides, and the directory mounts unless `mounts` replaces
    /// them. A handle that read an older state cannot replace them with its
    /// copy.
    fn write_state(
        conn: &rusqlite::Connection,
        box_id: &str,
        state: &BoxState,
        mounts: Option<&str>,
    ) -> BoxliteResult<()> {
        let json = serde_json::to_string(state)
            .map_err(|e| BoxliteError::Database(format!("Failed to serialize state: {}", e)))?;

        let rows_affected = db_err!(conn.execute(
            "UPDATE box_state SET status = ?1, pid = ?2, \
             json = json_set( \
                 CASE WHEN json_type(json, '$.outbound_control') IS NULL THEN ?3 \
                      ELSE json_set(?3, '$.outbound_control', json -> '$.outbound_control') END, \
                 '$.protected_boot', json_extract(json, '$.protected_boot'), \
                 '$.proxy_abort', CASE WHEN ?2 IS NULL OR pid IS ?2 THEN json_extract(json, '$.proxy_abort') END, \
                 '$.proxy_direct', CASE WHEN ?2 IS NULL OR pid IS ?2 THEN json_extract(json, '$.proxy_direct') END, \
                 '$.outbound_policy', json_extract(json, '$.outbound_policy'), \
                 '$.disk_size_gb', json_extract(json, '$.disk_size_gb'), \
                 '$.memory_mib', json_extract(json, '$.memory_mib'), \
                 '$.migration_source', json_extract(json, '$.migration_source'), \
                 '$.memory_resize', json_extract(json, '$.memory_resize'), \
                 '$.cpu_allocation', json_extract(json, '$.cpu_allocation'), \
                 '$.mounts', coalesce(json(?5), json(coalesce(json_extract(json, '$.mounts'), '{}')))) \
             WHERE id = ?4",
            params![state.status.as_str(), state.pid, json, box_id, mounts],
        ))?;

        // Podman pattern: verify rows were actually updated
        if rows_affected == 0 {
            return Err(BoxliteError::NotFound(box_id.to_string()));
        }

        Ok(())
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    fn memory_resize_startup_connection(&self) -> rusqlite::Result<Connection> {
        let conn = self.db.open_separate(
            OpenFlags::SQLITE_OPEN_READ_WRITE,
            Duration::from_millis(500),
        )?;
        conn.execute_batch("PRAGMA synchronous=NORMAL; PRAGMA foreign_keys=ON;")?;
        Ok(conn)
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    fn parse_memory_resize(
        body: Option<String>,
    ) -> BoxliteResult<Option<crate::litebox::state::MemoryResizeState>> {
        body.map(|json| {
            serde_json::from_str(&json).map_err(|error| BoxliteError::Database(error.to_string()))
        })
        .transpose()
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub(crate) fn memory_resize(
        &self,
        box_id: &str,
    ) -> BoxliteResult<Option<crate::litebox::state::MemoryResizeState>> {
        let body: Option<String> = self.db.try_operation(|conn| {
            conn.query_row(
                "SELECT json_extract(json, '$.memory_resize') FROM box_state WHERE id = ?1",
                [box_id],
                |row| row.get(0),
            )
        })?;
        Self::parse_memory_resize(body)
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub(crate) fn memory_resize_for_startup(
        &self,
        box_id: &str,
    ) -> BoxliteResult<Option<crate::litebox::state::MemoryResizeState>> {
        let conn = db_err!(self.memory_resize_startup_connection())?;
        let body: Option<String> = db_err!(conn.query_row(
            "SELECT json_extract(json, '$.memory_resize') FROM box_state WHERE id = ?1",
            [box_id],
            |row| row.get(0),
        ))?;
        Self::parse_memory_resize(body)
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub(crate) fn update_cpu_resize(
        &self,
        box_id: &str,
        pid: u32,
        allocation: crate::runtime::cpu_count::CpuCount,
    ) -> BoxliteResult<()> {
        let changed = self.db.try_operation(|conn| {
            conn.execute(
                "UPDATE box_state SET json=json_set(json,'$.cpu_allocation',?1)
                 WHERE id=?2 AND pid=?3 AND status='running'",
                params![allocation.cores(), box_id, pid],
            )
        })?;
        if changed == 0 {
            return Err(BoxliteError::InvalidState("CPU resize run changed".into()));
        }
        Ok(())
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub(crate) fn update_cpu_resize_offline(
        &self,
        box_id: &str,
        allocation: crate::runtime::cpu_count::CpuCount,
    ) -> BoxliteResult<()> {
        let changed = self.db.try_operation(|conn| {
            conn.execute(
                "UPDATE box_state SET json=json_set(json,'$.cpu_allocation',?1)
                 WHERE id=?2 AND status IN ('configured', 'stopped')",
                params![allocation.cores(), box_id],
            )
        })?;
        if changed == 0 {
            return Err(BoxliteError::InvalidState(
                "CPU offline resize requires a configured or stopped box".into(),
            ));
        }
        Ok(())
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub(crate) fn update_memory_resize_offline(
        &self,
        box_id: &str,
        memory_mib: u32,
    ) -> BoxliteResult<()> {
        let changed = self.db.try_operation(|conn| {
            conn.execute(
                "UPDATE box_state SET json=json_set(json_remove(json,'$.memory_resize'),'$.memory_mib',?1)
                 WHERE id=?2 AND status IN ('configured', 'stopped')",
                params![memory_mib, box_id],
            )
        })?;
        if changed == 0 {
            return Err(BoxliteError::InvalidState(
                "memory offline resize requires a configured or stopped box".into(),
            ));
        }
        Ok(())
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub(crate) fn update_memory_resize(
        &self,
        box_id: &str,
        state: crate::litebox::state::MemoryResizeState,
    ) -> BoxliteResult<()> {
        let body = serde_json::to_string(&state)
            .map_err(|error| BoxliteError::Database(error.to_string()))?;
        let changed = self.db.try_operation(|conn| {
            conn.execute(
                "UPDATE box_state SET json = json_set(json, '$.memory_resize', json(?1)) WHERE id = ?2",
                params![body, box_id],
            )
        })?;
        if changed == 0 {
            return Err(BoxliteError::NotFound(box_id.into()));
        }
        Ok(())
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub(crate) fn update_memory_resize_for_startup(
        &self,
        box_id: &str,
        state: crate::litebox::state::MemoryResizeState,
    ) -> BoxliteResult<()> {
        let body = serde_json::to_string(&state)
            .map_err(|error| BoxliteError::Database(error.to_string()))?;
        let conn = db_err!(self.memory_resize_startup_connection())?;
        let changed = db_err!(conn.execute(
            "UPDATE box_state SET json = json_set(json, '$.memory_resize', json(?1)) WHERE id = ?2",
            params![body, box_id],
        ))?;
        if changed == 0 {
            return Err(BoxliteError::NotFound(box_id.into()));
        }
        Ok(())
    }

    /// Mark a box's container rootfs disk as initialized without touching
    /// lifecycle columns (`status`, `pid`) or unrelated state fields.
    ///
    /// When `resolved_image` is `Some`, persists it in the same atomic SQL
    /// update so a crash after disk publish cannot leave an initialized disk
    /// without its matching image digest.
    pub fn mark_rootfs_initialized(
        &self,
        box_id: &str,
        resolved_image: Option<&crate::images::ResolvedImage>,
    ) -> BoxliteResult<()> {
        let changed = match resolved_image {
            Some(img) => {
                let image_json = serde_json::to_string(img).map_err(|e| {
                    BoxliteError::Database(format!("Failed to serialize resolved_image: {e}"))
                })?;
                db_err!(self.db.conn().execute(
                    "UPDATE box_state SET json = json_set(json, '$.rootfs_initialized', json('true'), '$.resolved_image', json(?1)) WHERE id = ?2",
                    params![image_json, box_id],
                ))?
            }
            None => db_err!(self.db.conn().execute(
                "UPDATE box_state SET json = json_set(json, '$.rootfs_initialized', json('true')) WHERE id = ?1",
                params![box_id],
            ))?,
        };
        if changed == 0 {
            return Err(BoxliteError::NotFound(box_id.to_string()));
        }
        Ok(())
    }

    /// Atomically persist or clear the active container ID override in box state
    /// without modifying lifecycle columns (`status`, `pid`) or unrelated fields.
    pub fn set_container_id(
        &self,
        box_id: &str,
        container_id: Option<&crate::runtime::types::ContainerID>,
    ) -> BoxliteResult<()> {
        let changed = match container_id {
            Some(cid) => db_err!(self.db.conn().execute(
                "UPDATE box_state SET json = json_set(json, '$.container_id', ?1) WHERE id = ?2",
                params![cid.as_str(), box_id],
            ))?,
            None => db_err!(self.db.conn().execute(
                "UPDATE box_state SET json = json_set(json, '$.container_id', json('null')) WHERE id = ?1",
                params![box_id],
            ))?,
        };
        if changed == 0 {
            return Err(BoxliteError::NotFound(box_id.to_string()));
        }
        Ok(())
    }

    /// Atomically record app-snapshot restore launch metadata (`container_id`,
    /// `rootfs_initialized = true`, and `resolved_image` when present) before
    /// launching the detached restore shim.
    pub fn record_app_restore_launch(
        &self,
        box_id: &str,
        container_id: &crate::runtime::types::ContainerID,
        resolved_image: Option<&crate::images::ResolvedImage>,
    ) -> BoxliteResult<()> {
        let changed = match resolved_image {
            Some(img) => {
                let image_json = serde_json::to_string(img).map_err(|e| {
                    BoxliteError::Database(format!("Failed to serialize resolved_image: {e}"))
                })?;
                db_err!(self.db.conn().execute(
                    "UPDATE box_state SET json = json_set(json, '$.container_id', ?1, '$.rootfs_initialized', json('true'), '$.resolved_image', json(?2), '$.pending_app_restore', json('true')) WHERE id = ?3",
                    params![container_id.as_str(), image_json, box_id],
                ))?
            }
            None => db_err!(self.db.conn().execute(
                "UPDATE box_state SET json = json_set(json, '$.container_id', ?1, '$.rootfs_initialized', json('true'), '$.pending_app_restore', json('true')) WHERE id = ?2",
                params![container_id.as_str(), box_id],
            ))?,
        };
        if changed == 0 {
            return Err(BoxliteError::NotFound(box_id.to_string()));
        }
        Ok(())
    }

    /// Atomically reset app-snapshot restore launch metadata (`container_id`,
    /// `rootfs_initialized`, and `resolved_image`) after confirmed stop and
    /// disk removal ahead of cold-boot fallback.
    pub fn clear_app_restore_launch(&self, box_id: &str) -> BoxliteResult<()> {
        let changed = db_err!(self.db.conn().execute(
            "UPDATE box_state SET json = json_set(json, '$.container_id', json('null'), '$.rootfs_initialized', json('false'), '$.resolved_image', json('null'), '$.pending_app_restore', json('false')) WHERE id = ?1",
            params![box_id],
        ))?;
        if changed == 0 {
            return Err(BoxliteError::NotFound(box_id.to_string()));
        }
        Ok(())
    }

    /// Save a completed resize target in box state.
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub fn update_disk_size(&self, box_id: &str, disk_size_gb: u64) -> BoxliteResult<()> {
        let disk_size_gb = i64::try_from(disk_size_gb)
            .map_err(|_| BoxliteError::InvalidArgument("disk size exceeds SQLite range".into()))?;
        let changed = db_err!(self.db.conn().execute(
            "UPDATE box_state SET json = json_set(json, '$.disk_size_gb', ?1) WHERE id = ?2",
            params![disk_size_gb, box_id],
        ))?;
        if changed == 0 {
            return Err(BoxliteError::NotFound(box_id.to_string()));
        }
        Ok(())
    }

    // ========================================================================
    // Combined operations
    // ========================================================================

    /// Save both config and initial state atomically.
    ///
    /// Uses a transaction to ensure both inserts succeed or neither does.
    /// Follows Podman pattern of explicit transactions for multi-statement operations.
    pub fn save(&self, config: &BoxConfig, state: &BoxState) -> BoxliteResult<()> {
        self.save_with_origin(config, state, None)
    }

    #[cfg(any(test, feature = "runner-internal"))]
    pub(crate) fn matches_restore(&self, id: &BoxID, key: &str) -> BoxliteResult<bool> {
        if key.is_empty() {
            return Ok(false);
        }
        let conn = self.db.conn();
        Ok(db_err!(conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM box_config WHERE id = ?1 AND json_extract(json, '$.restore_key') = ?2)",
            params![id, key],
            |row| row.get(0),
        ))?)
    }

    pub(crate) fn save_with_origin(
        &self,
        config: &BoxConfig,
        state: &BoxState,
        origin: Option<BoxOrigin<'_>>,
    ) -> BoxliteResult<()> {
        if matches!(origin, Some(BoxOrigin::Restore(""))) {
            return Err(BoxliteError::InvalidArgument("empty restore key".into()));
        }
        let mut conn = self.db.conn();
        let tx = db_err!(conn.transaction())?;

        // Serialize config
        let config_json = serde_json::to_string(config)
            .map_err(|e| BoxliteError::Database(format!("Failed to serialize config: {}", e)))?;

        // Serialize state
        let state_json = serde_json::to_string(state)
            .map_err(|e| BoxliteError::Database(format!("Failed to serialize state: {}", e)))?;

        // Keep provenance outside BoxOptions and archive serialization.
        let restore_key = match origin {
            Some(BoxOrigin::Restore(key)) => Some(key),
            _ => None,
        };
        db_err!(tx.execute(
            "INSERT INTO box_config (id, name, created_at, json) VALUES (?1, ?2, ?3, CASE WHEN ?5 IS NULL THEN ?4 ELSE json_set(?4, '$.restore_key', ?5) END)",
            params![
                config.id,
                config.name.as_deref(),
                config.created_at.timestamp(),
                config_json, restore_key
            ],
        ))?;

        // Insert state
        db_err!(tx.execute(
            "INSERT INTO box_state (id, status, pid, json) VALUES (?1, ?2, ?3, ?4)",
            params![config.id, state.status.as_str(), state.pid, state_json],
        ))?;

        // A clone and its backing-disk dependency become visible together.
        if let Some(BoxOrigin::Clone(base_disk_id)) = origin {
            db_err!(tx.execute(
                "INSERT INTO base_disk_ref (base_disk_id, box_id) VALUES (?1, ?2)",
                params![base_disk_id, config.id],
            ))?;
        }

        // Commit transaction
        db_err!(tx.commit())?;

        Ok(())
    }

    /// Load both config and state for a box.
    #[allow(dead_code)] // API symmetry - currently unused but part of designed API
    pub fn load(&self, box_id: &str) -> BoxliteResult<Option<(BoxConfig, BoxState)>> {
        let config = self.load_config(box_id)?;
        let state = self.load_state(box_id)?;

        match (config, state) {
            (Some(c), Some(s)) => Ok(Some((c, s))),
            _ => Ok(None),
        }
    }

    /// Load both config and state for a box by exact name.
    pub(crate) fn load_by_name(&self, name: &str) -> BoxliteResult<Option<(BoxConfig, BoxState)>> {
        Self::load_pair_by_name(&self.db.conn(), name)
    }

    /// Lookup a box by exact ID, exact name, or unique ID prefix.
    ///
    /// Uses indexed queries under a single database connection lock.
    pub fn lookup(&self, id_or_name: &str) -> BoxliteResult<Option<(BoxConfig, BoxState)>> {
        let conn = self.db.conn();

        if let Some(pair) = Self::load_pair_by_id(&conn, id_or_name)? {
            return Ok(Some(pair));
        }

        if let Some(pair) = Self::load_pair_by_name(&conn, id_or_name)? {
            return Ok(Some(pair));
        }

        let ids = Self::find_ids_by_prefix(&conn, id_or_name)?;
        match ids.len() {
            0 => Ok(None),
            1 => Self::load_pair_by_id(&conn, &ids[0]),
            _ => Err(Self::ambiguous_prefix_error(id_or_name, &ids)),
        }
    }

    /// Lookup a box ID by exact ID, exact name, or unique ID prefix without deserializing JSON.
    pub fn lookup_id(&self, id_or_name: &str) -> BoxliteResult<Option<BoxID>> {
        let conn = self.db.conn();

        if let Some(id) = Self::find_id_by_exact_id(&conn, id_or_name)? {
            return Ok(Some(Self::parse_box_id(&id)?));
        }

        if let Some(id) = Self::find_id_by_name(&conn, id_or_name)? {
            return Ok(Some(Self::parse_box_id(&id)?));
        }

        let ids = Self::find_ids_by_prefix(&conn, id_or_name)?;
        match ids.len() {
            0 => Ok(None),
            1 => Ok(Some(Self::parse_box_id(&ids[0])?)),
            _ => Err(Self::ambiguous_prefix_error(id_or_name, &ids)),
        }
    }

    /// Check whether a box with both config and state rows exists by exact ID.
    pub fn exists(&self, box_id: &str) -> BoxliteResult<bool> {
        let conn = self.db.conn();
        let found: Option<i64> = db_err!(
            conn.query_row(SQL_EXISTS_BY_ID, params![box_id], |row| row.get(0))
                .optional()
        )?;
        Ok(found.is_some())
    }

    fn ambiguous_prefix_error(prefix: &str, ids: &[String]) -> BoxliteError {
        BoxliteError::InvalidArgument(format!("multiple boxes match prefix '{prefix}': {ids:?}"))
    }

    fn deserialize_box_pair(
        config_json: &str,
        state_json: &str,
    ) -> BoxliteResult<(BoxConfig, BoxState)> {
        let config: BoxConfig = serde_json::from_str(config_json)
            .map_err(|e| BoxliteError::Database(format!("Failed to deserialize config: {}", e)))?;
        let state: BoxState = serde_json::from_str(state_json)
            .map_err(|e| BoxliteError::Database(format!("Failed to deserialize state: {}", e)))?;
        Ok((config, state))
    }

    fn parse_box_id(id: &str) -> BoxliteResult<BoxID> {
        BoxID::parse(id)
            .ok_or_else(|| BoxliteError::Database(format!("Invalid box ID in database: {id}")))
    }

    fn load_pair_by_id(
        conn: &Connection,
        box_id: &str,
    ) -> BoxliteResult<Option<(BoxConfig, BoxState)>> {
        let row: Option<(String, String)> = db_err!(
            conn.query_row(SQL_LOAD_PAIR_BY_ID, params![box_id], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .optional()
        )?;

        row.map(|(config_json, state_json)| Self::deserialize_box_pair(&config_json, &state_json))
            .transpose()
    }

    fn load_pair_by_name(
        conn: &Connection,
        name: &str,
    ) -> BoxliteResult<Option<(BoxConfig, BoxState)>> {
        let row: Option<(String, String)> = db_err!(
            conn.query_row(SQL_LOAD_PAIR_BY_NAME, params![name], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .optional()
        )?;

        row.map(|(config_json, state_json)| Self::deserialize_box_pair(&config_json, &state_json))
            .transpose()
    }

    fn find_id_by_exact_id(conn: &Connection, box_id: &str) -> BoxliteResult<Option<String>> {
        db_err!(
            conn.query_row(SQL_FIND_ID_BY_EXACT_ID, params![box_id], |row| row.get(0))
                .optional()
        )
    }

    fn find_id_by_name(conn: &Connection, name: &str) -> BoxliteResult<Option<String>> {
        db_err!(
            conn.query_row(SQL_FIND_ID_BY_NAME, params![name], |row| row.get(0))
                .optional()
        )
    }

    fn collect_ids(
        conn: &Connection,
        sql: &str,
        params: impl rusqlite::Params,
    ) -> BoxliteResult<Vec<String>> {
        let mut stmt = db_err!(conn.prepare(sql))?;
        let rows = db_err!(stmt.query_map(params, |row| row.get::<_, String>(0)))?;
        let mut ids = Vec::new();
        for row in rows {
            ids.push(db_err!(row)?);
        }
        Ok(ids)
    }

    fn find_ids_by_prefix(conn: &Connection, prefix: &str) -> BoxliteResult<Vec<String>> {
        if prefix.is_empty() {
            Self::collect_ids(conn, SQL_FIND_IDS_ALL, [])
        } else if let Some(upper) = prefix_upper_bound(prefix) {
            Self::collect_ids(conn, SQL_FIND_IDS_BY_PREFIX_BOUNDED, params![prefix, upper])
        } else {
            Self::collect_ids(conn, SQL_FIND_IDS_BY_PREFIX_UNBOUNDED, params![prefix])
        }
    }

    /// List every persisted box configuration without requiring a state row.
    pub fn list_configs(&self) -> BoxliteResult<Vec<BoxConfig>> {
        let conn = self.db.conn();
        let mut stmt = db_err!(conn.prepare("SELECT json FROM box_config"))?;
        let rows = db_err!(stmt.query_map([], |row| row.get::<_, String>(0)))?;
        let mut configs = Vec::new();
        for row in rows {
            let json = db_err!(row)?;
            let config = serde_json::from_str(&json).map_err(|error| {
                BoxliteError::Database(format!("Failed to deserialize config: {error}"))
            })?;
            configs.push(config);
        }
        Ok(configs)
    }

    /// List all boxes as (config, state) pairs.
    ///
    /// Returns boxes sorted by creation time (newest first).
    pub fn list_all(&self) -> BoxliteResult<Vec<(BoxConfig, BoxState)>> {
        let conn = self.db.conn();

        let mut stmt = db_err!(conn.prepare(
            r#"
            SELECT c.json as config_json, s.json as state_json
            FROM box_config c
            JOIN box_state s ON c.id = s.id
            ORDER BY c.created_at DESC, c.rowid DESC
            "#
        ))?;

        let rows = db_err!(stmt.query_map([], |row| {
            let config_json: String = row.get(0)?;
            let state_json: String = row.get(1)?;
            Ok((config_json, state_json))
        }))?;

        let mut result = Vec::new();
        for row in rows {
            let (config_json, state_json) = db_err!(row)?;
            let config: BoxConfig = serde_json::from_str(&config_json).map_err(|e| {
                BoxliteError::Database(format!("Failed to deserialize config: {}", e))
            })?;
            let state: BoxState = serde_json::from_str(&state_json).map_err(|e| {
                BoxliteError::Database(format!("Failed to deserialize state: {}", e))
            })?;
            result.push((config, state));
        }

        Ok(result)
    }

    /// List active boxes (Starting, Running, Detached).
    pub fn list_active(&self) -> BoxliteResult<Vec<(BoxConfig, BoxState)>> {
        let conn = self.db.conn();

        let mut stmt = db_err!(conn.prepare(
            r#"
            SELECT c.json as config_json, s.json as state_json
            FROM box_config c
            JOIN box_state s ON c.id = s.id
            WHERE s.status IN ('starting', 'running', 'detached')
            ORDER BY c.created_at DESC, c.rowid DESC
            "#
        ))?;

        let rows = db_err!(stmt.query_map([], |row| {
            let config_json: String = row.get(0)?;
            let state_json: String = row.get(1)?;
            Ok((config_json, state_json))
        }))?;

        let mut result = Vec::new();
        for row in rows {
            let (config_json, state_json) = db_err!(row)?;
            let config: BoxConfig = serde_json::from_str(&config_json).map_err(|e| {
                BoxliteError::Database(format!("Failed to deserialize config: {}", e))
            })?;
            let state: BoxState = serde_json::from_str(&state_json).map_err(|e| {
                BoxliteError::Database(format!("Failed to deserialize state: {}", e))
            })?;
            result.push((config, state));
        }

        Ok(result)
    }

    // ========================================================================
    // Reboot detection via alive table
    // ========================================================================

    /// Check if this is a fresh boot (alive record is stale or missing).
    ///
    /// Returns true if reboot detected (need to reset active boxes).
    pub fn check_and_update_boot(&self) -> BoxliteResult<bool> {
        let conn = self.db.conn();
        let current_boot_id = get_boot_id();

        // Check existing alive record
        let existing: Option<String> = db_err!(
            conn.query_row("SELECT boot_id FROM alive WHERE id = 1", [], |row| row
                .get(0))
                .optional()
        )?;

        let is_reboot = match existing {
            None => {
                // First run ever - not a reboot
                false
            }
            Some(stored_boot_id) => {
                // Reboot if boot ID changed
                stored_boot_id != current_boot_id
            }
        };

        // Update alive record
        let now = Utc::now().timestamp();
        db_err!(conn.execute(
            r#"
            INSERT INTO alive (id, boot_id, started_at) VALUES (1, ?1, ?2)
            ON CONFLICT(id) DO UPDATE SET boot_id = ?1, started_at = ?2
            "#,
            params![current_boot_id, now],
        ))?;

        Ok(is_reboot)
    }

    /// Reset all active boxes to stopped state after reboot.
    ///
    /// Called after reboot detection. VM rootfs is preserved, so boxes
    /// become Stopped (not Crashed) and can be restarted.
    pub fn reset_active_boxes_after_reboot(&self) -> BoxliteResult<Vec<BoxID>> {
        let active = self.list_active()?;
        let mut reset_ids = Vec::new();

        for (config, mut state) in active {
            state.reset_for_reboot();
            self.update_state(config.id.as_str(), &state)?;
            reset_ids.push(config.id);
        }

        Ok(reset_ids)
    }
}

fn prefix_upper_bound(prefix: &str) -> Option<String> {
    let trimmed = prefix.trim_end_matches('\u{10FFFF}');
    let mut chars = trimmed.chars();
    let last = chars.next_back()?;
    let next = if last == '\u{D7FF}' {
        '\u{E000}'
    } else {
        char::from_u32(last as u32 + 1).expect("non-max Unicode scalar has a valid successor")
    };
    let mut upper = String::with_capacity(trimmed.len() + 4);
    upper.push_str(chars.as_str());
    upper.push(next);
    Some(upper)
}
/// Get system boot ID (unique per boot).
///
/// On macOS: Uses kern.bootsessionuuid
/// On Linux: Uses /proc/sys/kernel/random/boot_id
fn get_boot_id() -> String {
    #[cfg(target_os = "macos")]
    {
        use std::process::Command;
        Command::new("sysctl")
            .args(["-n", "kern.bootsessionuuid"])
            .output()
            .ok()
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string())
    }

    #[cfg(target_os = "linux")]
    {
        std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|_| uuid::Uuid::new_v4().to_string())
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        uuid::Uuid::new_v4().to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::litebox::config::ContainerRuntimeConfig;
    use crate::runtime::id::BoxID;
    use crate::runtime::types::{BoxStatus, ContainerID};
    use crate::vmm::VmmKind;
    use std::path::PathBuf;
    use tempfile::tempdir;

    #[cfg(feature = "runner-internal")]
    #[test]
    fn migration_inspects_committed_directory_changes_after_reopen() {
        use crate::runtime::options::VolumeSpec;

        for (read_only, sub_path) in [(false, None), (true, None), (false, Some("reports"))] {
            let (store, dir) = create_test_db();
            let mut config = create_test_config(TEST_ID_1);
            let root = dir.path().to_str().unwrap();
            config.options.volumes = vec![VolumeSpec::bind_mount(root, "/removed")];
            store.save(&config, &BoxState::new()).unwrap();
            store
                .update_mounts(TEST_ID_1, |mounts| {
                    mounts.forget("/removed");
                    mounts.declare(crate::MountOptions {
                        source: root.into(),
                        target: "/added".into(),
                        read_only,
                        managed_volume: None,
                        sub_path: sub_path.map(str::to_owned),
                    });
                    Ok(())
                })
                .unwrap();

            let reopened = BoxStore::new(Database::open(&dir.path().join("test.db")).unwrap());
            let mut options = config.options;
            reopened
                .mounts(TEST_ID_1)
                .unwrap()
                .apply_to_migration(&mut options)
                .unwrap();
            let expected = if read_only || sub_path.is_some() {
                VolumeSpec::cloud_bind_mount(
                    root,
                    "/added",
                    sub_path.unwrap_or_default(),
                    read_only,
                )
            } else {
                VolumeSpec::bind_mount(root, "/added")
            };
            assert!(
                options.mounts.is_empty(),
                "unexpected typed mounts: {:?}",
                options.mounts
            );
            assert_eq!(
                serde_json::to_value(options.volumes).unwrap(),
                serde_json::json!([expected])
            );
        }
    }

    #[test]
    fn managed_bridge_pending_pin_survives_stale_lifecycle_write_and_reopen() {
        use crate::net::gvproxy::managed::{ManagedProxyIdentity, ManagedRecoveryGateId, ProxyUdp};
        let (store, dir) = create_test_db();
        let stale = BoxState::new();
        store.save(&create_test_config(TEST_ID_1), &stale).unwrap();
        let op = proxy::Operation {
            organization: "org".into(),
            runner: "runner".into(),
            gate: ManagedRecoveryGateId {
                epoch: "boot".into(),
                generation: "start".into(),
            },
            attempt: "bind".into(),
            udp: Some(ProxyUdp::Blocked),
            binding: Some(ManagedProxyIdentity {
                epoch: "boot".into(),
                registration_id: "a".into(),
            }),
        };
        let pin = store
            .begin_proxy(
                TEST_ID_1,
                None,
                op.clone(),
                Some("start".into()),
                Default::default(),
            )
            .unwrap();
        store.update_state(TEST_ID_1, &stale).unwrap();
        let other = BoxStore::new(Database::open(&dir.path().join("test.db")).unwrap());
        assert_eq!(other.proxy_pin(TEST_ID_1).unwrap().as_ref(), Some(&pin));
        assert!(
            other
                .save_policy(TEST_ID_1, &Default::default(), None)
                .is_err()
        );
        assert!(
            other
                .begin_proxy(TEST_ID_1, None, op, None, Default::default())
                .is_err()
        );
        assert_eq!(other.proxy_pin(TEST_ID_1).unwrap().as_ref(), Some(&pin));

        // The failed template child must be gone before a cold retry can own this pin.
        let mut pending = pin.clone();
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        store
            .record_proxy_child(TEST_ID_1, &mut pending, pid)
            .unwrap();
        let mut stale = pin;
        let live = std::process::id();
        assert!(
            other
                .record_proxy_child(TEST_ID_1, &mut stale, live)
                .is_err()
        );
        store
            .record_proxy_child(TEST_ID_1, &mut pending, live)
            .expect("cold fallback");
        assert!(
            store
                .record_proxy_child(TEST_ID_1, &mut pending, pid)
                .is_err()
        );
        assert!(matches!(other.proxy_pin(TEST_ID_1).unwrap(),
            Some(proxy::Pin::Preparing {child: Some(record), ..}) if record.pid == live));
    }

    #[test]
    fn stale_lifecycle_writer_preserves_directory_mounts() {
        let (store, dir) = create_test_db();
        store
            .save(&create_test_config(TEST_ID_1), &BoxState::new())
            .unwrap();
        let path = dir.path().join("test.db");
        let mut stale = store.load_state(TEST_ID_1).unwrap().unwrap();
        let other = BoxStore::new(Database::open(&path).unwrap());
        // Two clients, two targets, one row: each write lands.
        for (client, target) in [(&store, "/work"), (&other, "/second")] {
            client
                .update_mounts(TEST_ID_1, |mounts| {
                    mounts.declare(crate::MountOptions {
                        source: "/srv/data".into(),
                        target: target.into(),
                        read_only: true,
                        managed_volume: None,
                        sub_path: None,
                    });
                    Ok(())
                })
                .unwrap();
        }

        // The handle stops the box with the state it read before both writes.
        stale.status = BoxStatus::Stopped;
        store.update_state(TEST_ID_1, &stale).unwrap();
        let mounts = BoxStore::new(Database::open(&path).unwrap())
            .mounts(TEST_ID_1)
            .unwrap();
        let declared: Vec<_> = mounts
            .visible()
            .into_iter()
            .map(|mount| (mount.target.to_string_lossy().into_owned(), mount.read_only))
            .collect();
        assert_eq!(
            declared,
            [("/second".to_owned(), true), ("/work".to_owned(), true)]
        );
        assert_eq!(mounts.state.status, BoxStatus::Stopped);
    }

    #[test]
    fn creation_binds_merge_with_committed_changes_across_reopen() {
        use crate::runtime::options::{MountSpec, VolumeSpec};

        for typed in [false, true] {
            let (store, dir) = create_test_db();
            let path = dir.path().join("test.db");
            let mut config = create_test_config(TEST_ID_1);
            let file = dir.path().join("a-file");
            std::fs::write(&file, b"static").unwrap();
            if typed {
                let mut mount = MountSpec::bind_mount(dir.path().to_str().unwrap(), "//work/./");
                mount.read_only = true;
                let mut volume = MountSpec::volume_mount("volume-id", "/managed");
                volume.sub_path = Some("team/backend".to_string());
                config.options.mounts = vec![
                    mount,
                    MountSpec::bind_mount(file.to_str().unwrap(), "/file"),
                    volume,
                ];
            } else {
                let mut volume = VolumeSpec::bind_mount(dir.path().to_str().unwrap(), "//work/./");
                volume.read_only = true;
                config.options.volumes = vec![
                    volume,
                    VolumeSpec::bind_mount(file.to_str().unwrap(), "/file"),
                    VolumeSpec::managed_volume("volume-id", "/managed"),
                ];
            }
            store.save(&config, &BoxState::new()).unwrap();

            // A row without the mounts field reads as its creation options.
            let reopened = BoxStore::new(Database::open(&path).unwrap());
            let mounts = reopened.mounts(TEST_ID_1).unwrap();
            let managed = mounts.lookup("/managed").unwrap();
            assert_eq!(managed.managed_volume.as_deref(), Some("volume-id"));
            assert_eq!(managed.sub_path.as_deref(), typed.then_some("team/backend"));
            let mut visible = mounts.visible();
            assert_eq!(visible.remove(0), managed);
            assert_eq!(
                visible,
                vec![crate::MountInfo {
                    source: dir.path().into(),
                    target: "/work".into(),
                    read_only: true,
                    managed_volume: None,
                    sub_path: None,
                    state: crate::MountState::Configured,
                }]
            );
            assert!(mounts.occupied("/file"));
            reopened
                .update_mounts(TEST_ID_1, |mounts| {
                    mounts.forget("/work");
                    mounts.declare(crate::MountOptions {
                        source: "/srv/data".into(),
                        target: "/late".into(),
                        read_only: false,
                        managed_volume: None,
                        sub_path: None,
                    });
                    mounts.declare(crate::MountOptions {
                        source: PathBuf::new(),
                        target: "/new-volume".into(),
                        read_only: false,
                        managed_volume: Some("new-volume-id".into()),
                        sub_path: None,
                    });
                    Ok(())
                })
                .unwrap();

            let reopened = BoxStore::new(Database::open(&path).unwrap());
            let mounts = reopened.mounts(TEST_ID_1).unwrap();
            let mut options = reopened.load_config(TEST_ID_1).unwrap().unwrap().options;
            mounts.apply_to_boot(&mut options).unwrap();
            let targets: Vec<_> = options
                .volumes
                .iter()
                .map(|volume| volume.guest_path.as_str())
                .chain(options.mounts.iter().map(|mount| mount.target.as_str()))
                .collect();
            assert_eq!(targets, ["/file", "/managed", "/late", "/new-volume"]);

            let volume = if typed {
                options.mounts.last().unwrap().source.as_deref()
            } else {
                options.volumes.last().unwrap().managed_volume.as_deref()
            };
            assert_eq!(volume, Some("new-volume-id"));
            assert!(!mounts.occupied("/work") && mounts.is_added("/late"));

            // A file bind whose file is gone reads as a directory, so the box
            // can be made bootable again by removing it.
            std::fs::remove_file(&file).unwrap();
            assert!(
                reopened
                    .mounts(TEST_ID_1)
                    .unwrap()
                    .lookup("/file")
                    .is_some()
            );
            // A removed file bind stays removed: its target is free again
            // when the file comes back.
            reopened
                .update_mounts(TEST_ID_1, |mounts| {
                    mounts.forget("/file");
                    Ok(())
                })
                .unwrap();
            std::fs::write(&file, b"static").unwrap();
            let mounts = reopened.mounts(TEST_ID_1).unwrap();
            assert!(!mounts.occupied("/file") && mounts.lookup("/file").is_none());
            reopened
                .db
                .conn()
                .execute("DELETE FROM box_state WHERE id = ?1", [TEST_ID_1])
                .unwrap();
            assert!(
                reopened
                    .declares_volume(TEST_ID_1, &config.options, "volume-id")
                    .unwrap()
            );
            assert!(
                !reopened
                    .declares_volume(TEST_ID_1, &config.options, "free")
                    .unwrap()
            );
        }
    }

    fn create_test_db() -> (BoxStore, tempfile::TempDir) {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test.db");
        let db = Database::open(&db_path).unwrap();
        (BoxStore::new(db), dir)
    }

    fn create_test_config(id: &str) -> BoxConfig {
        use crate::runtime::options::{BoxOptions, RootfsSpec};
        let now = Utc::now();
        BoxConfig {
            id: BoxID::parse(id).unwrap(),
            name: None,
            created_at: now,
            container: ContainerRuntimeConfig {
                id: ContainerID::new(),
            },
            options: BoxOptions {
                rootfs: RootfsSpec::Image("test:latest".to_string()),
                cpus: Some(2.0),
                memory_mib: Some(512),
                ..Default::default()
            },
            engine_kind: VmmKind::Libkrun,
            box_home: PathBuf::from("/tmp/boxes/test"),
        }
    }

    // Test IDs (26-char ULID format, accepted by BoxID::parse)
    const TEST_ID_1: &str = "01HJK4TNRPQSXYZ8WM6NCVT9R1";
    const TEST_ID_2: &str = "01HJK4TNRPQSXYZ8WM6NCVT9R2";
    const TEST_ID_3: &str = "01HJK4TNRPQSXYZ8WM6NCVT9R3";

    #[test]
    fn runtime_overrides_survive_stale_lifecycle_writes_and_reopen() {
        use crate::runtime::options::{NetworkMode, OutboundNetworkConfig};
        let (store, dir) = create_test_db();
        let config = create_test_config(TEST_ID_1);
        let mut stale = BoxState::new();
        store.save(&config, &stale).unwrap();
        let policy = OutboundNetworkConfig {
            deny_net: None,
            mode: NetworkMode::Enabled,
            allow_net: vec!["example.com".into()],
        };
        store.save_policy(TEST_ID_1, &policy, None).unwrap();
        store
            .db
            .conn()
            .execute(
                "UPDATE box_state SET json = json_set(json, '$.disk_size_gb', 20) WHERE id = ?1",
                [TEST_ID_1],
            )
            .unwrap();
        stale.status = BoxStatus::Stopped;
        store.update_state(TEST_ID_1, &stale).unwrap();
        let reopened = BoxStore::new(Database::open(&dir.path().join("test.db")).unwrap());
        let (config, state) = reopened.load(TEST_ID_1).unwrap().unwrap();
        assert_eq!(state.status, BoxStatus::Stopped);
        assert_eq!(state.outbound_policy, Some(policy));
        let saved_target: Option<i64> = reopened
            .db
            .conn()
            .query_row(
                "SELECT json_extract(json, '$.disk_size_gb') FROM box_state WHERE id = ?1",
                [TEST_ID_1],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(saved_target, Some(20));
        let info = crate::BoxInfo::new(&config, &state);
        assert_eq!(info.network.unwrap().outbound.allow_net, ["example.com"]);
        assert!(
            matches!(config.options.network, crate::NetworkSpec::Enabled { allow_net } if allow_net.is_empty())
        );
    }

    #[test]
    fn legacy_status_rows_load_after_migrating_from_v10() {
        let (store, dir) = create_test_db();
        let db_path = dir.path().join("test.db");
        let config = create_test_config(TEST_ID_1);
        store.save(&config, &BoxState::new()).unwrap();
        drop(store);

        // Rewind to schema v10 with a state row an older build left behind.
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            let mut json = serde_json::to_value(BoxState::new()).unwrap();
            json["status"] = "starting".into();
            conn.execute(
                "UPDATE box_state SET status = 'starting', json = ?1 WHERE id = ?2",
                params![json.to_string(), TEST_ID_1],
            )
            .unwrap();
            conn.execute("UPDATE schema_version SET version = 10 WHERE id = 1", [])
                .unwrap();
        }

        let reopened = BoxStore::new(Database::open(&db_path).unwrap());
        let (_, state) = reopened.load(TEST_ID_1).unwrap().unwrap();
        assert_eq!(state.status, BoxStatus::Configured);
        assert_eq!(reopened.list_all().unwrap().len(), 1);
    }

    #[test]
    fn restore_key_must_not_be_empty() {
        let (store, _dir) = create_test_db();
        let config = create_test_config(TEST_ID_1);
        let result = store.save_with_origin(
            &config,
            &BoxState::new(),
            Some(super::BoxOrigin::Restore("")),
        );
        assert!(!store.matches_restore(&config.id, "").unwrap());
        assert!(matches!(result, Err(BoxliteError::InvalidArgument(_))));
        assert!(store.load_config(TEST_ID_1).unwrap().is_none());
    }

    #[test]
    fn restore_key_commits_with_native_state() {
        let (store, _dir) = create_test_db();
        let config = create_test_config(TEST_ID_1);
        let state = BoxState::new();
        let origin = Some(super::BoxOrigin::Restore("target/1/op"));
        store
            .db
            .conn()
            .execute_batch(
                "CREATE TEMP TRIGGER interrupt BEFORE INSERT ON box_state
             BEGIN SELECT RAISE(ABORT, 'interrupted'); END;",
            )
            .unwrap();
        assert!(store.save_with_origin(&config, &state, origin).is_err());
        assert!(store.load_config(TEST_ID_1).unwrap().is_none());
        assert!(!store.matches_restore(&config.id, "target/1/op").unwrap());
        store
            .db
            .conn()
            .execute_batch("DROP TRIGGER interrupt")
            .unwrap();
        store.save_with_origin(&config, &state, origin).unwrap();
        assert!(store.matches_restore(&config.id, "target/1/op").unwrap());
        assert!(!store.matches_restore(&config.id, "other/1/op").unwrap());
        assert!(!store.matches_restore(&config.id, "target/2/op").unwrap());
    }

    #[test]
    fn test_save_and_load_config() {
        let (store, _dir) = create_test_db();
        let config = create_test_config(TEST_ID_1);
        let state = BoxState::new();

        store.save(&config, &state).unwrap();

        let loaded = store.load_config(config.id.as_str()).unwrap();
        assert!(loaded.is_some());
        assert_eq!(loaded.unwrap().id, config.id);
    }

    #[test]
    fn test_legacy_config_rows_with_persisted_socket_paths_load() {
        // Rows written before the BoxSockets redesign persisted `transport`
        // and `ready_socket_path`. They must still deserialize (unknown
        // fields ignored) and the DERIVED socket paths must win over the
        // stale stored strings.
        let config = create_test_config(TEST_ID_1);
        let mut row = serde_json::to_value(&config).unwrap();
        row["transport"] =
            serde_json::json!({"Unix": {"socket_path": "/very/long/stale/path/box.sock"}});
        row["ready_socket_path"] = serde_json::json!("/very/long/stale/path/ready.sock");

        let loaded: BoxConfig = serde_json::from_value(row).unwrap();
        assert_eq!(loaded.id, config.id);
        // Paths derive from identity, never from the stored strings.
        assert_eq!(loaded.sockets().box_sock(), config.sockets().box_sock());
        assert!(
            !loaded
                .sockets()
                .box_sock()
                .to_string_lossy()
                .contains("stale"),
            "derived path must ignore the persisted legacy value"
        );
    }

    #[test]
    fn test_save_and_load_state() {
        let (store, _dir) = create_test_db();
        let config = create_test_config(TEST_ID_1);
        let state = BoxState::new();

        store.save(&config, &state).unwrap();

        let loaded = store.load_state(config.id.as_str()).unwrap();
        assert!(loaded.is_some());
        assert_eq!(loaded.unwrap().status, BoxStatus::Configured);
    }

    #[test]
    fn test_update_state() {
        let (store, _dir) = create_test_db();
        let config = create_test_config(TEST_ID_1);
        let state = BoxState::new();

        store.save(&config, &state).unwrap();

        // Update to running with PID
        let mut new_state = state.clone();
        new_state.set_status(BoxStatus::Running);
        new_state.set_pid(Some(12345));
        store.update_state(config.id.as_str(), &new_state).unwrap();

        let loaded = store.load_state(config.id.as_str()).unwrap().unwrap();
        assert_eq!(loaded.status, BoxStatus::Running);
        assert_eq!(loaded.pid, Some(12345));
    }

    #[test]
    fn test_delete() {
        let (store, _dir) = create_test_db();
        let config = create_test_config(TEST_ID_1);
        let state = BoxState::new();

        store.save(&config, &state).unwrap();
        assert!(store.load(config.id.as_str()).unwrap().is_some());

        store.delete(config.id.as_str()).unwrap();
        assert!(store.load(config.id.as_str()).unwrap().is_none());
    }

    #[test]
    fn test_list_all() {
        let (store, _dir) = create_test_db();

        // Create multiple boxes
        let ids = [TEST_ID_1, TEST_ID_2, TEST_ID_3];
        for id in ids {
            let config = create_test_config(id);
            let state = BoxState::new();
            store.save(&config, &state).unwrap();
        }

        let all = store.list_all().unwrap();
        assert_eq!(all.len(), 3);
        // `create_test_config` stamps `Utc::now()` and the column is
        // whole-second, so all three tie — the documented newest-first order
        // has to survive that, not fall back to insertion order.
        let listed: Vec<&str> = all.iter().map(|(c, _)| c.id.as_str()).collect();
        assert_eq!(listed, [TEST_ID_3, TEST_ID_2, TEST_ID_1]);
    }

    #[test]
    fn test_list_active() {
        let (store, _dir) = create_test_db();

        // Create running box
        let config1 = create_test_config(TEST_ID_1);
        let mut state1 = BoxState::new();
        state1.set_status(BoxStatus::Running);
        store.save(&config1, &state1).unwrap();

        // Create stopped box
        let config2 = create_test_config(TEST_ID_2);
        let mut state2 = BoxState::new();
        state2.set_status(BoxStatus::Stopped);
        store.save(&config2, &state2).unwrap();

        let active = store.list_active().unwrap();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].0.id.as_str(), TEST_ID_1);
    }

    #[test]
    fn test_reboot_detection() {
        let (store, _dir) = create_test_db();

        // First call - not a reboot
        let is_reboot = store.check_and_update_boot().unwrap();
        assert!(!is_reboot);

        // Second call with same boot_id - still not a reboot
        let is_reboot = store.check_and_update_boot().unwrap();
        assert!(!is_reboot);
    }

    #[test]
    fn test_reset_active_boxes_after_reboot() {
        let (store, _dir) = create_test_db();

        // Create running box
        let config = create_test_config(TEST_ID_1);
        let mut state = BoxState::new();
        state.set_status(BoxStatus::Running);
        state.set_pid(Some(12345));
        store.save(&config, &state).unwrap();

        // Reset active boxes after reboot
        let reset_ids = store.reset_active_boxes_after_reboot().unwrap();
        assert_eq!(reset_ids.len(), 1);
        assert_eq!(reset_ids[0].as_str(), TEST_ID_1);

        // Verify state changed to Stopped (not Crashed - rootfs preserved)
        let loaded = store.load_state(config.id.as_str()).unwrap().unwrap();
        assert_eq!(loaded.status, BoxStatus::Stopped);
        assert_eq!(loaded.pid, None);
    }

    #[test]
    fn test_prefix_upper_bound() {
        assert_eq!(prefix_upper_bound(""), None);
        assert_eq!(prefix_upper_bound("abc"), Some("abd".to_string()));
        assert_eq!(prefix_upper_bound("01HJK"), Some("01HJL".to_string()));
        assert_eq!(
            prefix_upper_bound("a\u{D7FF}"),
            Some("a\u{E000}".to_string())
        );
        assert_eq!(prefix_upper_bound("a\u{10FFFF}"), Some("b".to_string()));
        assert_eq!(
            prefix_upper_bound("a\u{10FFFF}\u{10FFFF}"),
            Some("b".to_string())
        );
        assert_eq!(prefix_upper_bound("\u{10FFFF}"), None);
        assert_eq!(prefix_upper_bound("\u{10FFFF}\u{10FFFF}"), None);
    }

    #[test]
    fn test_load_pair_by_name() {
        let (store, _dir) = create_test_db();

        let mut named = create_test_config(TEST_ID_1);
        named.name = Some("My-Box".to_string());
        store.save(&named, &BoxState::new()).unwrap();

        let unnamed = create_test_config(TEST_ID_2);
        store.save(&unnamed, &BoxState::new()).unwrap();

        {
            let conn = store.db.conn();
            // Hit
            let (cfg, state) = BoxStore::load_pair_by_name(&conn, "My-Box")
                .unwrap()
                .unwrap();
            assert_eq!(cfg.id.as_str(), TEST_ID_1);
            assert_eq!(state.status, BoxStatus::Configured);

            // Miss & case-sensitive
            assert!(
                BoxStore::load_pair_by_name(&conn, "my-box")
                    .unwrap()
                    .is_none()
            );
            assert!(
                BoxStore::load_pair_by_name(&conn, "missing")
                    .unwrap()
                    .is_none()
            );

            // Empty name miss (unnamed NULL row must not match "")
            assert!(BoxStore::load_pair_by_name(&conn, "").unwrap().is_none());
        }

        // Empty name hit
        let mut empty_named = create_test_config(TEST_ID_3);
        empty_named.name = Some(String::new());
        store.save(&empty_named, &BoxState::new()).unwrap();
        {
            let conn = store.db.conn();
            let (cfg, _) = BoxStore::load_pair_by_name(&conn, "").unwrap().unwrap();
            assert_eq!(cfg.id.as_str(), TEST_ID_3);
        }

        // Orphan box_config row without box_state must not be returned
        store
            .db
            .conn()
            .execute("DELETE FROM box_state WHERE id = ?1", [TEST_ID_1])
            .unwrap();
        assert!(
            BoxStore::load_pair_by_name(&store.db.conn(), "My-Box")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn test_load_by_name() {
        let (store, _dir) = create_test_db();

        let mut named = create_test_config(TEST_ID_1);
        named.name = Some("My-Box".to_string());
        store.save(&named, &BoxState::new()).unwrap();

        let (cfg, state) = store.load_by_name("My-Box").unwrap().unwrap();
        assert_eq!(cfg.id.as_str(), TEST_ID_1);
        assert_eq!(state.status, BoxStatus::Configured);

        assert!(store.load_by_name("my-box").unwrap().is_none());
        assert!(store.load_by_name("missing").unwrap().is_none());
        assert!(store.load_by_name(TEST_ID_1).unwrap().is_none());
        assert!(store.load_by_name("01HJK").unwrap().is_none());

        store
            .db
            .conn()
            .execute("DELETE FROM box_state WHERE id = ?1", [TEST_ID_1])
            .unwrap();
        assert!(store.load_by_name("My-Box").unwrap().is_none());
    }

    #[test]
    fn test_lookup_lookup_id_and_exists() {
        let (store, _dir) = create_test_db();
        const OTHER_PREFIX_ID: &str = "02HJK4TNRPQSXYZ8WM6NCVT9R4";
        let shared_created_at = Utc::now();

        let mut box1 = create_test_config(TEST_ID_1);
        box1.name = Some("alpha".to_string());
        box1.created_at = shared_created_at;
        store.save(&box1, &BoxState::new()).unwrap();

        // Box 2 has name equal to TEST_ID_1 to verify exact ID > exact name precedence,
        // and shares created_at with box1 to verify deterministic rowid DESC tie-breaking.
        let mut box2 = create_test_config(TEST_ID_2);
        box2.name = Some(TEST_ID_1.to_string());
        box2.created_at = shared_created_at;
        store.save(&box2, &BoxState::new()).unwrap();

        // Box 3 has name equal to "01HJK" (a prefix of box1/box2) to verify exact name > ID prefix.
        let mut box3 = create_test_config(OTHER_PREFIX_ID);
        box3.name = Some("01HJK".to_string());
        store.save(&box3, &BoxState::new()).unwrap();

        // Exact ID takes precedence over exact name
        assert_eq!(
            store.lookup(TEST_ID_1).unwrap().unwrap().0.id.as_str(),
            TEST_ID_1
        );
        assert_eq!(
            store.lookup_id(TEST_ID_1).unwrap().unwrap().as_str(),
            TEST_ID_1
        );

        // Exact name takes precedence over ID prefix
        assert_eq!(
            store.lookup("01HJK").unwrap().unwrap().0.id.as_str(),
            OTHER_PREFIX_ID
        );
        assert_eq!(
            store.lookup_id("01HJK").unwrap().unwrap().as_str(),
            OTHER_PREFIX_ID
        );

        // Unique ID prefix
        assert_eq!(
            store.lookup("02HJK").unwrap().unwrap().0.id.as_str(),
            OTHER_PREFIX_ID
        );
        assert_eq!(
            store.lookup_id("02HJK").unwrap().unwrap().as_str(),
            OTHER_PREFIX_ID
        );

        // Ambiguous ID prefix: exact error string with created_at DESC, rowid DESC order
        let expected_err = format!(
            "multiple boxes match prefix '01HJK4TNRPQSXYZ8WM6NCVT9R': {:?}",
            [TEST_ID_2, TEST_ID_1]
        );
        let err = store.lookup("01HJK4TNRPQSXYZ8WM6NCVT9R").unwrap_err();
        assert!(
            matches!(err, BoxliteError::InvalidArgument(ref msg) if msg == &expected_err),
            "expected InvalidArgument({expected_err:?}), got {err:?}"
        );
        let err_id = store.lookup_id("01HJK4TNRPQSXYZ8WM6NCVT9R").unwrap_err();
        assert!(
            matches!(err_id, BoxliteError::InvalidArgument(ref msg) if msg == &expected_err),
            "expected InvalidArgument({expected_err:?}) in lookup_id, got {err_id:?}"
        );

        // Special characters and Unicode prefixes (including all-U+10FFFF unbounded branch)
        // must not act as wildcards.
        for pattern in [
            "*",
            "?",
            "[",
            "%",
            "_",
            "01%",
            "01*",
            "日本語",
            "\u{10FFFF}",
            "\u{10FFFF}\u{10FFFF}",
        ] {
            assert!(
                store.lookup(pattern).unwrap().is_none(),
                "pattern {pattern:?} should not match"
            );
            assert!(
                store.lookup_id(pattern).unwrap().is_none(),
                "pattern {pattern:?} should not match in lookup_id"
            );
        }

        // Orphan box_config row without box_state is ignored by lookup, lookup_id, and exists
        assert!(store.exists(OTHER_PREFIX_ID).unwrap());
        assert!(!store.exists("09MISSING00000000000000000").unwrap());
        store
            .db
            .conn()
            .execute("DELETE FROM box_state WHERE id = ?1", [OTHER_PREFIX_ID])
            .unwrap();
        assert!(!store.exists(OTHER_PREFIX_ID).unwrap());
        assert!(store.lookup(OTHER_PREFIX_ID).unwrap().is_none());
        assert!(store.lookup_id(OTHER_PREFIX_ID).unwrap().is_none());
        assert!(store.lookup("02HJK").unwrap().is_none());
        assert!(store.lookup_id("02HJK").unwrap().is_none());
    }

    #[test]
    fn test_lookup_empty_prefix() {
        let (store, _dir) = create_test_db();
        let shared_created_at = Utc::now();

        // Empty DB
        assert!(store.lookup("").unwrap().is_none());
        assert!(store.lookup_id("").unwrap().is_none());

        // Single box matches empty prefix
        let mut box1 = create_test_config(TEST_ID_1);
        box1.created_at = shared_created_at;
        store.save(&box1, &BoxState::new()).unwrap();
        assert_eq!(store.lookup("").unwrap().unwrap().0.id.as_str(), TEST_ID_1);
        assert_eq!(store.lookup_id("").unwrap().unwrap().as_str(), TEST_ID_1);

        // Multiple boxes: empty prefix is ambiguous and ordered newest-first (created_at DESC, rowid DESC)
        let mut box2 = create_test_config(TEST_ID_2);
        box2.created_at = shared_created_at;
        store.save(&box2, &BoxState::new()).unwrap();
        let expected_err = format!(
            "multiple boxes match prefix '': {:?}",
            [TEST_ID_2, TEST_ID_1]
        );
        let err = store.lookup("").unwrap_err();
        assert!(
            matches!(err, BoxliteError::InvalidArgument(ref msg) if msg == &expected_err),
            "expected InvalidArgument({expected_err:?}), got {err:?}"
        );
        let err_id = store.lookup_id("").unwrap_err();
        assert!(
            matches!(err_id, BoxliteError::InvalidArgument(ref msg) if msg == &expected_err),
            "expected InvalidArgument({expected_err:?}) in lookup_id, got {err_id:?}"
        );

        // Exact name "" takes precedence over empty ID prefix
        let mut empty_named = create_test_config(TEST_ID_3);
        empty_named.name = Some(String::new());
        store.save(&empty_named, &BoxState::new()).unwrap();
        assert_eq!(store.lookup("").unwrap().unwrap().0.id.as_str(), TEST_ID_3);
        assert_eq!(store.lookup_id("").unwrap().unwrap().as_str(), TEST_ID_3);
    }

    fn explain_query_plan(
        conn: &Connection,
        sql: &str,
        params: &[&dyn rusqlite::ToSql],
    ) -> Vec<String> {
        let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        stmt.query_map(params, |row| row.get::<_, String>(3))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    }

    fn assert_indexed_plan(label: &str, plan: &[String]) {
        eprintln!("EXPLAIN QUERY PLAN [{label}]: {plan:?}");
        assert!(!plan.is_empty(), "{label}: expected non-empty query plan");
        assert!(
            plan.iter()
                .any(|line| line.contains("SEARCH") && line.contains("USING")),
            "{label}: expected indexed SEARCH ... USING, got {plan:?}"
        );
        assert!(
            plan.iter().all(|line| !line.contains("SCAN")),
            "{label}: unexpected table SCAN in query plan: {plan:?}"
        );
    }

    fn assert_all_production_lookup_plans_indexed(
        conn: &Connection,
        env_label: &str,
        id: &str,
        name: &str,
        prefix: &str,
    ) {
        let upper = prefix_upper_bound(prefix).unwrap();
        let cases: Vec<(&str, &str, Vec<&dyn rusqlite::ToSql>)> = vec![
            ("load_pair_by_id", SQL_LOAD_PAIR_BY_ID, vec![&id]),
            ("load_pair_by_name", SQL_LOAD_PAIR_BY_NAME, vec![&name]),
            ("find_id_by_exact_id", SQL_FIND_ID_BY_EXACT_ID, vec![&id]),
            ("find_id_by_name", SQL_FIND_ID_BY_NAME, vec![&name]),
            (
                "find_ids_by_prefix_bounded",
                SQL_FIND_IDS_BY_PREFIX_BOUNDED,
                vec![&prefix, &upper],
            ),
            (
                "find_ids_by_prefix_unbounded",
                SQL_FIND_IDS_BY_PREFIX_UNBOUNDED,
                vec![&"\u{10FFFF}"],
            ),
            ("exists_by_id", SQL_EXISTS_BY_ID, vec![&id]),
        ];

        for (query_name, sql, bind) in cases {
            let plan = explain_query_plan(conn, sql, &bind);
            assert_indexed_plan(&format!("{env_label} {query_name}"), &plan);
        }
    }

    #[test]
    fn test_explain_query_plan_fresh_and_v2_migrated_db() {
        // 1. Fresh v11 database
        let (fresh_store, _fresh_dir) = create_test_db();
        let mut cfg = create_test_config(TEST_ID_1);
        cfg.name = Some("fresh-box".to_string());
        fresh_store.save(&cfg, &BoxState::new()).unwrap();

        assert_all_production_lookup_plans_indexed(
            &fresh_store.db.conn(),
            "fresh-v11",
            TEST_ID_1,
            "fresh-box",
            "01HJK",
        );

        // 2. Legacy v2 table structure + name-column backfill auto-migrated to v11 via Database::open.
        // Place the DB under <tempdir>/db/v2.db so Database::open's parent().parent() home_dir
        // resolves inside the tempdir rather than escaping into $TMPDIR during v6->v7 migration.
        let v2_dir = tempdir().unwrap();
        let v2_db_dir = v2_dir.path().join("db");
        std::fs::create_dir_all(&v2_db_dir).unwrap();
        let v2_path = v2_db_dir.join("v2.db");
        let mut legacy_cfg = create_test_config(TEST_ID_2);
        legacy_cfg.name = Some("legacy-box".to_string());
        let legacy_cfg_json = serde_json::to_string(&legacy_cfg).unwrap();
        let legacy_state = BoxState::new();
        let legacy_state_json = serde_json::to_string(&legacy_state).unwrap();

        {
            let conn = Connection::open(&v2_path).unwrap();
            conn.execute_batch(super::super::schema::SCHEMA_VERSION_TABLE)
                .unwrap();
            conn.execute_batch(
                r#"
                CREATE TABLE box_config (
                    id TEXT PRIMARY KEY NOT NULL,
                    created_at INTEGER NOT NULL,
                    json TEXT NOT NULL
                );
                CREATE INDEX idx_box_config_created_at ON box_config(created_at);
                "#,
            )
            .unwrap();
            conn.execute_batch(super::super::schema::BOX_STATE_TABLE)
                .unwrap();
            conn.execute_batch(super::super::schema::ALIVE_TABLE)
                .unwrap();
            conn.execute(
                "INSERT INTO schema_version (id, version, updated_at) VALUES (1, 2, ?1)",
                params![Utc::now().to_rfc3339()],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO box_config (id, created_at, json) VALUES (?1, ?2, ?3)",
                params![
                    TEST_ID_2,
                    legacy_cfg.created_at.timestamp(),
                    legacy_cfg_json
                ],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO box_state (id, status, pid, json) VALUES (?1, ?2, ?3, ?4)",
                params![
                    TEST_ID_2,
                    legacy_state.status.as_str(),
                    legacy_state.pid,
                    legacy_state_json
                ],
            )
            .unwrap();
        }

        let migrated_store = BoxStore::new(Database::open(&v2_path).unwrap());
        {
            let conn = migrated_store.db.conn();
            let version: i32 = conn
                .query_row(
                    "SELECT version FROM schema_version WHERE id = 1",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(version, super::super::schema::SCHEMA_VERSION);
        }

        let (loaded, _) = migrated_store
            .lookup("legacy-box")
            .unwrap()
            .expect("migrated v2 box should be found by name");
        assert_eq!(loaded.id.as_str(), TEST_ID_2);
        assert_eq!(
            migrated_store
                .lookup_id("legacy-box")
                .unwrap()
                .unwrap()
                .as_str(),
            TEST_ID_2
        );

        assert_all_production_lookup_plans_indexed(
            &migrated_store.db.conn(),
            "v2->v11",
            TEST_ID_2,
            "legacy-box",
            "01HJK",
        );
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[test]
    fn memory_resize_round_trips_preserves_across_state_updates_and_rejects_missing_or_corrupt() {
        let (store, _dir) = create_test_db();
        let config = create_test_config(TEST_ID_1);
        let mut state = BoxState::new();
        store.save(&config, &state).unwrap();

        assert!(store.memory_resize(TEST_ID_1).unwrap().is_none());

        let resize_state = crate::litebox::state::MemoryResizeState {
            shim: crate::util::PidRecord {
                pid: 4242,
                start_time: Some(99),
            },
            baseline_bytes: 500 << 20,
            completed_mib: 768,
            pending_mib: Some(1024),
        };
        let assert_matches = |loaded: crate::litebox::state::MemoryResizeState| {
            assert_eq!(loaded.shim, resize_state.shim);
            assert_eq!(loaded.baseline_bytes, resize_state.baseline_bytes);
            assert_eq!(loaded.completed_mib, resize_state.completed_mib);
            assert_eq!(loaded.pending_mib, resize_state.pending_mib);
        };
        store.update_memory_resize(TEST_ID_1, resize_state).unwrap();
        assert_matches(store.memory_resize(TEST_ID_1).unwrap().unwrap());

        state.set_status(BoxStatus::Running);
        store.update_state(TEST_ID_1, &state).unwrap();
        assert_matches(store.memory_resize(TEST_ID_1).unwrap().unwrap());

        assert!(matches!(
            store.update_memory_resize("missing-box", resize_state),
            Err(BoxliteError::NotFound(_))
        ));

        store
            .db
            .conn()
            .execute(
                "UPDATE box_state SET json = json_set(json, '$.memory_resize', json('{\"bad\":1}')) WHERE id = ?1",
                [TEST_ID_1],
            )
            .unwrap();
        assert!(matches!(
            store.memory_resize(TEST_ID_1),
            Err(BoxliteError::Database(_))
        ));
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[test]
    fn memory_resize_startup_uses_separate_connection_while_shared_conn_is_held() {
        let (store, _dir) = create_test_db();
        let config = create_test_config(TEST_ID_1);
        let state = BoxState::new();
        store.save(&config, &state).unwrap();

        let resize_state = crate::litebox::state::MemoryResizeState {
            shim: crate::util::PidRecord {
                pid: 5151,
                start_time: Some(77),
            },
            baseline_bytes: 500 << 20,
            completed_mib: 1024,
            pending_mib: None,
        };

        // Hold the shared in-process connection mutex (simulating a concurrent list_info()).
        let _held = store.db.conn();

        // Online resize paths still fail fast when the shared connection is busy.
        assert!(matches!(
            store.memory_resize(TEST_ID_1),
            Err(BoxliteError::Database(ref msg)) if msg.contains("busy")
        ));
        assert!(matches!(
            store.update_memory_resize(TEST_ID_1, resize_state),
            Err(BoxliteError::Database(ref msg)) if msg.contains("busy")
        ));

        // Startup paths bypass the shared mutex via a separate connection and succeed.
        assert!(
            store
                .memory_resize_for_startup(TEST_ID_1)
                .unwrap()
                .is_none()
        );
        store
            .update_memory_resize_for_startup(TEST_ID_1, resize_state)
            .unwrap();
        let loaded = store.memory_resize_for_startup(TEST_ID_1).unwrap().unwrap();
        assert_eq!(loaded.shim, resize_state.shim);
        assert_eq!(loaded.baseline_bytes, resize_state.baseline_bytes);
        assert_eq!(loaded.completed_mib, resize_state.completed_mib);
        assert_eq!(loaded.pending_mib, resize_state.pending_mib);

        assert!(matches!(
            store.update_memory_resize_for_startup("missing-box", resize_state),
            Err(BoxliteError::NotFound(_))
        ));
    }

    #[test]
    fn test_consume_memory_restore_latch_and_pragma_restore() {
        let (store, _dir) = create_test_db();
        let sync_mode = || -> i64 {
            store
                .db
                .conn()
                .query_row("PRAGMA synchronous;", [], |row| row.get(0))
                .unwrap()
        };

        // Missing box returns NotFound and restores synchronous=NORMAL (1).
        assert!(matches!(
            store.consume_memory_restore("missing", 42),
            Err(BoxliteError::NotFound(_))
        ));
        assert_eq!(sync_mode(), 1);

        // First consume succeeds and keeps Configured status unchanged.
        let config = create_test_config(TEST_ID_1);
        let mut state = BoxState::new();
        state.status = BoxStatus::Configured;
        state.pending_memory_restore = true;
        state.started_at = Some(chrono::Utc::now());
        store.save(&config, &state).unwrap();

        let consumed = store
            .consume_memory_restore(config.id.as_str(), 777)
            .unwrap();
        assert_eq!(sync_mode(), 1);
        assert_eq!(consumed.status, BoxStatus::Configured);
        assert!(!consumed.pending_memory_restore);
        assert_eq!(consumed.pid, Some(777));
        assert_eq!(consumed.started_at, None);
        assert_eq!(consumed.rootfs_initialized, Some(true));

        let persisted = store.load_state(config.id.as_str()).unwrap().unwrap();
        assert_eq!(persisted.status, BoxStatus::Configured);
        assert!(!persisted.pending_memory_restore);
        assert_eq!(persisted.pid, Some(777));
        assert_eq!(persisted.started_at, None);
        assert_eq!(persisted.rootfs_initialized, Some(true));

        // Second consume is rejected.
        let err = store
            .consume_memory_restore(config.id.as_str(), 888)
            .unwrap_err();
        assert!(matches!(err, BoxliteError::InvalidState(_)), "{err:?}");
        assert!(err.to_string().contains("memory restore already consumed"));
        assert_eq!(sync_mode(), 1);

        // Non-pending box is rejected.
        let config2 = create_test_config(TEST_ID_2);
        let state2 = BoxState::new();
        store.save(&config2, &state2).unwrap();
        let err = store
            .consume_memory_restore(config2.id.as_str(), 999)
            .unwrap_err();
        assert!(matches!(err, BoxliteError::InvalidState(_)), "{err:?}");
        assert_eq!(sync_mode(), 1);

        // Active status or pre-existing PID is rejected even if pending is true.
        for (status, pid) in [
            (BoxStatus::Running, None),
            (BoxStatus::Paused, None),
            (BoxStatus::Configured, Some(123)),
            (BoxStatus::Failed, Some(456)),
        ] {
            let mut bad = BoxState::new();
            bad.status = status;
            bad.pending_memory_restore = true;
            bad.pid = pid;
            store.update_state(config2.id.as_str(), &bad).unwrap();
            let err = store
                .consume_memory_restore(config2.id.as_str(), 1000)
                .unwrap_err();
            assert!(
                matches!(err, BoxliteError::InvalidState(_)),
                "status={status:?} pid={pid:?} err={err:?}"
            );
            assert_eq!(sync_mode(), 1);
        }

        // Failed + pending=true + pid=None is allowed and keeps Failed status.
        let mut retry = BoxState::new();
        retry.status = BoxStatus::Failed;
        retry.pending_memory_restore = true;
        store.update_state(config2.id.as_str(), &retry).unwrap();
        let retried = store
            .consume_memory_restore(config2.id.as_str(), 1001)
            .unwrap();
        assert_eq!(retried.status, BoxStatus::Failed);
        assert!(!retried.pending_memory_restore);
        assert_eq!(retried.pid, Some(1001));
        assert_eq!(retried.rootfs_initialized, Some(true));
        assert_eq!(sync_mode(), 1);
    }

    #[test]
    fn test_mark_rootfs_initialized_preserves_concurrent_lifecycle_columns() {
        let (store, _dir) = create_test_db();
        let config = create_test_config(TEST_ID_1);
        let mut state = BoxState::new();
        assert_eq!(state.rootfs_initialized, Some(false));
        assert_eq!(state.resolved_image, None);
        store.save(&config, &state).unwrap();

        // Missing box returns NotFound.
        assert!(matches!(
            store.mark_rootfs_initialized("missing", None),
            Err(BoxliteError::NotFound(_))
        ));

        // Simulate CleanupGuard concurrently writing Failed + pid=None + error_reason.
        state.mark_failed("concurrent init failure");
        state.set_pid(None);
        store.update_state(config.id.as_str(), &state).unwrap();

        let img = crate::images::ResolvedImage {
            manifest_digest:
                "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                    .to_string(),
            total_layer_size: 4096,
        };
        store
            .mark_rootfs_initialized(config.id.as_str(), Some(&img))
            .unwrap();

        let loaded = store.load_state(config.id.as_str()).unwrap().unwrap();
        assert_eq!(loaded.status, BoxStatus::Failed);
        assert_eq!(loaded.pid, None);
        assert_eq!(
            loaded.error_reason.as_deref(),
            Some("concurrent init failure")
        );
        assert_eq!(loaded.rootfs_initialized, Some(true));
        assert_eq!(loaded.resolved_image, Some(img.clone()));

        // Calling with None preserves existing resolved_image and lifecycle columns.
        store
            .mark_rootfs_initialized(config.id.as_str(), None)
            .unwrap();
        let loaded_again = store.load_state(config.id.as_str()).unwrap().unwrap();
        assert_eq!(loaded_again.status, BoxStatus::Failed);
        assert_eq!(loaded_again.pid, None);
        assert_eq!(loaded_again.rootfs_initialized, Some(true));
        assert_eq!(loaded_again.resolved_image, Some(img));

        // Verify SQLite status/pid columns directly remained untouched.
        let (col_status, col_pid): (String, Option<u32>) = store
            .db
            .conn()
            .query_row(
                "SELECT status, pid FROM box_state WHERE id = ?1",
                params![config.id.as_str()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(col_status, BoxStatus::Failed.as_str());
        assert_eq!(col_pid, None);

        // Also ensure a non-null pid column is not cleared.
        let config2 = create_test_config(TEST_ID_2);
        let mut running = BoxState::new();
        running.set_status(BoxStatus::Running);
        running.set_pid(Some(4242));
        store.save(&config2, &running).unwrap();
        store
            .mark_rootfs_initialized(config2.id.as_str(), None)
            .unwrap();
        let (col_status2, col_pid2): (String, Option<u32>) = store
            .db
            .conn()
            .query_row(
                "SELECT status, pid FROM box_state WHERE id = ?1",
                params![config2.id.as_str()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(col_status2, BoxStatus::Running.as_str());
        assert_eq!(col_pid2, Some(4242));
    }
}
