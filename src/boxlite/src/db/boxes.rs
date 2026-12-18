//! Box storage operations using JSON blob pattern.
//!
//! Follows Podman's design:
//! - BoxConfig: Immutable configuration (stored once at creation)
//! - BoxState: Mutable state (updated during lifecycle)
//!
//! Each table has queryable columns for filtering + JSON blob for full struct.

pub(crate) mod mounts;

use chrono::Utc;
use rusqlite::{Connection, ErrorCode, OpenFlags, OptionalExtension, params};
#[cfg(any(test, feature = "test-support"))]
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;
use tokio::time::{Instant, sleep_until};

use crate::BaseDiskID;
use crate::litebox::box_impl::outbound::{MAX_OUTBOUND_RECORDS, OutboundControl};
use crate::litebox::config::BoxConfig;
use crate::litebox::protected_boot::{ProtectedBootReceipt, ProtectedBootState};
use crate::runtime::id::BoxID;
use crate::runtime::types::BoxState;
use boxlite_shared::errors::{BoxliteError, BoxliteResult};

use super::{Database, db_err};

const OUTBOUND_WRITE_BUDGET: Duration = Duration::from_millis(100);
const OUTBOUND_WRITE_BACKOFF: Duration = Duration::from_millis(5);

/// The policy and its owner must come from the same SQLite row version.
#[derive(serde::Deserialize)]
pub(crate) struct StoredOutbound {
    #[serde(flatten)]
    pub(crate) state: BoxState,
    #[serde(rename = "outbound_control", default)]
    pub(crate) control: Option<OutboundControl>,
    #[serde(default)]
    pub(crate) protected_boot: Option<ProtectedBootState>,
}

/// Box storage wrapping Database.
///
/// Manages BoxConfig (immutable) and BoxState (mutable) tables.
/// Uses JSON blob pattern for flexibility with queryable columns for performance.
#[derive(Clone)]
pub struct BoxStore {
    db: Database,
    #[cfg(any(test, feature = "test-support"))]
    config_reads: Arc<AtomicUsize>,
    #[cfg(any(test, feature = "test-support"))]
    state_reads: Arc<AtomicUsize>,
}

impl BoxStore {
    /// Create a new BoxStore from a Database.
    pub fn new(db: Database) -> Self {
        Self {
            db,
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

    pub(crate) fn protected_retirements(
        &self,
        selector: &str,
        runner_box_name: Option<&str>,
        exact_native_id: bool,
    ) -> BoxliteResult<Vec<ProtectedBootReceipt>> {
        let conn = self.db.conn();
        let mut query = db_err!(conn.prepare(
            "SELECT receipts FROM protected_boot_retirement
             WHERE box_id = ?1 OR (NOT ?3 AND (box_name = ?1 OR box_name = ?2))",
        ))?;
        let rows = db_err!(
            query.query_map(params![selector, runner_box_name, exact_native_id], |row| {
                row.get::<_, String>(0)
            })
        )?;
        let mut receipts = Vec::new();
        for row in rows {
            receipts.extend(decode_protected_retirements(&db_err!(row)?)?);
        }
        Ok(receipts)
    }

    pub(crate) fn delete_protected(
        &self,
        box_id: &str,
        boot: &ProtectedBootState,
        runner_box_name: Option<&str>,
    ) -> BoxliteResult<()> {
        let receipts = serde_json::to_string(&boot.retired).map_err(|_| {
            BoxliteError::Database("Cannot encode retired protected attempts".into())
        })?;
        let mut conn = self.db.conn();
        let tx = db_err!(conn.transaction())?;
        db_err!(tx.execute(
            "INSERT INTO protected_boot_retirement (box_id, box_name, receipts)
             SELECT id, COALESCE(?3, name), ?2 FROM box_config WHERE id = ?1
             ON CONFLICT(box_id) DO UPDATE SET box_name = excluded.box_name, receipts = excluded.receipts",
            params![box_id, receipts, runner_box_name],
        ))?;
        if db_err!(tx.execute("DELETE FROM box_config WHERE id = ?1", params![box_id]))? != 1 {
            return Err(BoxliteError::NotFound(box_id.into()));
        }
        db_err!(tx.commit())
    }

    // ========================================================================
    // BoxState operations (mutable)
    // ========================================================================

    /// Load box state by ID.
    pub fn load_state(&self, box_id: &str) -> BoxliteResult<Option<BoxState>> {
        #[cfg(any(test, feature = "test-support"))]
        self.state_reads.fetch_add(1, Ordering::Relaxed);
        let conn = self.db.conn();

        let json: Option<String> = db_err!(
            conn.query_row(
                "SELECT json FROM box_state WHERE id = ?1",
                params![box_id],
                |row| row.get(0),
            )
            .optional()
        )?;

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
             json = json_set(?3, \
                 '$.outbound_policy', json_extract(json, '$.outbound_policy'), \
                 '$.outbound_control', json_extract(json, '$.outbound_control'), \
                 '$.protected_boot', json_extract(json, '$.protected_boot'), \
                 '$.disk_size_gb', json_extract(json, '$.disk_size_gb'), \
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

    /// Policy updates must survive lifecycle writes from older handles.
    pub fn update_outbound(
        &self,
        box_id: &str,
        policy: &crate::runtime::options::OutboundNetworkConfig,
    ) -> BoxliteResult<()> {
        let body = serde_json::to_string(policy)
            .map_err(|error| BoxliteError::Database(error.to_string()))?;
        let conn = db_err!(self.outbound_writer())?;
        let changed = db_err!(conn.execute(
            "UPDATE box_state SET json = json_set(json, '$.outbound_policy', json(?1)) WHERE id = ?2",
            params![body, box_id],
        ))?;
        if changed == 0 {
            return Err(BoxliteError::NotFound(box_id.into()));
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

    pub(crate) fn outbound_control(&self, box_id: &str) -> BoxliteResult<Option<OutboundControl>> {
        let body: Option<String> =
            db_err!(self.db.conn().query_row(
            "SELECT json_extract(json, '$.outbound_control') FROM box_state WHERE id = ?1",
            params![box_id], |row| row.get(0),
        ).optional())?
            .ok_or_else(|| BoxliteError::NotFound(box_id.into()))?;
        body.map(|body| {
            let control: OutboundControl = serde_json::from_str(&body).map_err(|e| {
                BoxliteError::Database(format!("invalid outbound control for {box_id}: {e}"))
            })?;
            validate_outbound_control(box_id, control)
        })
        .transpose()
    }

    /// Read policy, lifecycle identity and control metadata from one row version.
    pub(crate) fn outbound_state(&self, box_id: &str) -> BoxliteResult<StoredOutbound> {
        let conn = db_err!(
            self.db
                .open_separate(OpenFlags::SQLITE_OPEN_READ_ONLY, Duration::from_millis(100))
        )?;
        let body: String = db_err!(
            conn.query_row(
                "SELECT json FROM box_state WHERE id = ?1",
                params![box_id],
                |row| row.get(0),
            )
            .optional()
        )?
        .ok_or_else(|| BoxliteError::NotFound(box_id.into()))?;
        let mut stored: StoredOutbound = serde_json::from_str(&body).map_err(|e| {
            BoxliteError::Database(format!("invalid outbound state for {box_id}: {e}"))
        })?;
        stored.control = stored
            .control
            .map(|value| validate_outbound_control(box_id, value))
            .transpose()?;
        Ok(stored)
    }

    pub(crate) async fn save_outbound_control(
        &self,
        box_id: &str,
        control: Option<&OutboundControl>,
        policy: Option<&crate::runtime::options::OutboundNetworkConfig>,
    ) -> BoxliteResult<()> {
        let control =
            serde_json::to_string(&control).map_err(|e| BoxliteError::Database(e.to_string()))?;
        let policy = policy
            .map(serde_json::to_string)
            .transpose()
            .map_err(|e| BoxliteError::Database(e.to_string()))?;
        let deadline = Instant::now() + OUTBOUND_WRITE_BUDGET;
        let changed = loop {
            let result = self.outbound_writer().and_then(|conn| {
                conn.execute(
                    "UPDATE box_state SET json = json_set(\
                     CASE WHEN ?1 IS NULL THEN json ELSE json_set(json, '$.outbound_policy', json(?1)) END, \
                     '$.outbound_control', json(?2)) WHERE id = ?3",
                    params![policy, control, box_id],
                )
            });
            match result {
                Ok(changed) => break changed,
                Err(error) => {
                    if error.sqlite_error_code() == Some(ErrorCode::DatabaseBusy) {
                        sleep_until((Instant::now() + OUTBOUND_WRITE_BACKOFF).min(deadline)).await;
                        if Instant::now() < deadline {
                            continue;
                        }
                    }
                    return Err(BoxliteError::Database(error.to_string()));
                }
            }
        };
        if changed == 0 {
            return Err(BoxliteError::NotFound(box_id.into()));
        }
        Ok(())
    }

    fn outbound_writer(&self) -> rusqlite::Result<Connection> {
        // Keep the SQLite statement within Box admission without waiting for a
        // competing writer on the caller's executor thread.
        let conn = self
            .db
            .open_separate(OpenFlags::SQLITE_OPEN_READ_WRITE, Duration::ZERO)?;
        conn.execute_batch("PRAGMA synchronous=NORMAL; PRAGMA foreign_keys=ON;")?;
        Ok(conn)
    }

    pub(crate) fn protected_boot(&self, box_id: &str) -> BoxliteResult<Option<ProtectedBootState>> {
        let body: Option<String> =
            db_err!(self.db.conn().query_row(
            "SELECT json_extract(json, '$.protected_boot') FROM box_state WHERE id = ?1",
            params![box_id], |row| row.get(0),
        ).optional())?
            .ok_or_else(|| BoxliteError::NotFound(box_id.into()))?;
        body.map(|body| {
            serde_json::from_str(&body)
                .map_err(|_| BoxliteError::Database("Invalid protected bootstrap state".into()))
        })
        .transpose()
    }

    pub(crate) fn save_protected_boot(
        &self,
        box_id: &str,
        boot: &ProtectedBootState,
    ) -> BoxliteResult<()> {
        if boot.outbound.committed.is_some() {
            return self.save_protected_outbound(box_id, boot, None);
        }
        let record = serde_json::to_string(boot).map_err(|_| {
            BoxliteError::Database("Failed to encode protected bootstrap state".into())
        })?;
        let changed = db_err!(self.db.conn().execute(
            "UPDATE box_state SET json = json_set(json, '$.protected_boot', json(?1), \
             '$.outbound_policy', json('{\"mode\":\"disabled\"}')) WHERE id = ?2",
            params![record, box_id],
        ))?;
        if changed == 0 {
            return Err(BoxliteError::NotFound(box_id.into()));
        }
        Ok(())
    }

    pub(crate) fn save_protected_outbound(
        &self,
        box_id: &str,
        boot: &ProtectedBootState,
        snapshot: Option<&crate::net::OutboundSnapshot>,
    ) -> BoxliteResult<()> {
        let record = serde_json::to_string(boot).map_err(|_| {
            BoxliteError::Database("Failed to encode protected outbound state".into())
        })?;
        let policy = snapshot
            .map(|snapshot| serde_json::to_string(&snapshot.policy))
            .transpose()
            .map_err(|_| {
                BoxliteError::Database("Failed to encode protected outbound policy".into())
            })?;
        let control = snapshot
            .map(|snapshot| {
                serde_json::to_string(&OutboundControl::settled(snapshot.revision.clone()))
            })
            .transpose()
            .map_err(|_| {
                BoxliteError::Database("Failed to encode protected outbound revision".into())
            })?;
        let changed = db_err!(self.db.conn().execute(
            "UPDATE box_state SET json = json_set(
                CASE WHEN ?1 IS NULL THEN json ELSE json_set(
                    json, '$.outbound_policy', json(?1), '$.outbound_control', json(?2)
                ) END, '$.protected_boot', json(?3)
             ) WHERE id = ?4",
            params![policy, control, record, box_id],
        ))?;
        if changed == 0 {
            return Err(BoxliteError::NotFound(box_id.into()));
        }
        Ok(())
    }

    /// Save both config and initial state atomically.
    ///
    /// Uses a transaction to ensure both inserts succeed or neither does.
    /// Follows Podman pattern of explicit transactions for multi-statement operations.
    pub fn save(&self, config: &BoxConfig, state: &BoxState) -> BoxliteResult<()> {
        self.save_impl(config, state, None)
    }

    pub(crate) fn save_clone(
        &self,
        config: &BoxConfig,
        state: &BoxState,
        base_disk_id: &BaseDiskID,
    ) -> BoxliteResult<()> {
        self.save_impl(config, state, Some(base_disk_id))
    }

    fn save_impl(
        &self,
        config: &BoxConfig,
        state: &BoxState,
        base_disk_id: Option<&BaseDiskID>,
    ) -> BoxliteResult<()> {
        let mut conn = self.db.conn();
        let tx = db_err!(conn.transaction())?;

        // Serialize config
        let config_json = serde_json::to_string(config)
            .map_err(|e| BoxliteError::Database(format!("Failed to serialize config: {}", e)))?;

        // Serialize state
        let state_json = serde_json::to_string(state)
            .map_err(|e| BoxliteError::Database(format!("Failed to serialize state: {}", e)))?;
        let retired = load_protected_retirements(&tx, config.id.as_str())?;
        let protection = if retired.is_empty() {
            None
        } else {
            Some(
                serde_json::to_string(&ProtectedBootState {
                    retired,
                    ..Default::default()
                })
                .map_err(|_| {
                    BoxliteError::Database("Cannot restore retired protected attempts".into())
                })?,
            )
        };

        // Insert config (name has UNIQUE constraint, will fail on duplicate)
        db_err!(tx.execute(
            "INSERT INTO box_config (id, name, created_at, json) VALUES (?1, ?2, ?3, ?4)",
            params![
                config.id,
                config.name.as_deref(),
                config.created_at.timestamp(),
                config_json
            ],
        ))?;

        // Insert state
        db_err!(tx.execute(
            "INSERT INTO box_state (id, status, pid, json) VALUES
             (?1, ?2, ?3, CASE WHEN ?5 IS NULL THEN ?4 ELSE json_set(?4, '$.protected_boot', json(?5)) END)",
            params![config.id, state.status.as_str(), state.pid, state_json, protection],
        ))?;

        // A clone and its backing-disk dependency become visible together.
        if let Some(base_disk_id) = base_disk_id {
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

    pub(crate) fn lookup_exact_id(&self, selector: &str) -> BoxliteResult<Option<BoxID>> {
        let stored: Option<String> = db_err!(self.db.conn().query_row(
            "SELECT id FROM box_config WHERE id = ?1 OR name = ?1 ORDER BY (id = ?1) DESC LIMIT 1",
            params![selector],
            |row| row.get(0),
        ).optional())?;
        stored
            .map(|id| {
                BoxID::parse(&id)
                    .ok_or_else(|| BoxliteError::Database("Invalid persisted Box ID".into()))
            })
            .transpose()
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

fn load_protected_retirements(
    conn: &rusqlite::Connection,
    box_id: &str,
) -> BoxliteResult<Vec<ProtectedBootReceipt>> {
    let saved: Option<String> = db_err!(
        conn.query_row(
            "SELECT receipts FROM protected_boot_retirement WHERE box_id = ?1",
            params![box_id],
            |row| row.get(0),
        )
        .optional()
    )?;
    saved
        .as_deref()
        .map(decode_protected_retirements)
        .transpose()
        .map(Option::unwrap_or_default)
}

fn decode_protected_retirements(receipts: &str) -> BoxliteResult<Vec<ProtectedBootReceipt>> {
    serde_json::from_str(receipts)
        .map_err(|_| BoxliteError::Database("Cannot read retired protected attempts".into()))
}

fn validate_outbound_control(
    box_id: &str,
    control: OutboundControl,
) -> BoxliteResult<OutboundControl> {
    if control.attempts().count() > MAX_OUTBOUND_RECORDS
        || (control.pending.is_none() && !control.earlier.is_empty())
        || control.attempts().filter(|attempt| attempt.fence).count() > 1
    {
        return Err(BoxliteError::Database(format!(
            "invalid outbound control history for {box_id}"
        )));
    }
    let mut revisions = std::collections::HashSet::new();
    for pending in control.attempts() {
        if !revisions.insert(pending.candidate.revision.as_str()) {
            return Err(BoxliteError::Database(format!(
                "duplicate outbound candidate revision for {box_id}"
            )));
        }
        crate::net::OutboundReplacement::new(pending.expected.clone(), pending.candidate.clone())
            .map_err(|e| {
            BoxliteError::Database(format!(
                "invalid pending outbound control for {box_id}: {e}"
            ))
        })?;
    }
    Ok(control)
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
            mode: NetworkMode::Enabled,
            allow_net: vec!["example.com".into()],
        };
        store.update_outbound(TEST_ID_1, &policy).unwrap();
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
}
