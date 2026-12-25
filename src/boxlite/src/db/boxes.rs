//! Box storage operations using JSON blob pattern.
//!
//! Follows Podman's design:
//! - BoxConfig: Immutable configuration (stored once at creation)
//! - BoxState: Mutable state (updated during lifecycle)
//!
//! Each table has queryable columns for filtering + JSON blob for full struct.

pub(crate) mod mounts;
pub(crate) mod outbound;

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

    /// Caller holds lifecycle admission and has refreshed the prior epoch.
    /// Change only the launch marker; the regular state write records its outcome.
    pub(crate) fn prewrite_spawn(&self, id: &str, epoch: u64) -> BoxliteResult<()> {
        let epoch = i64::try_from(epoch).map_err(|_| {
            BoxliteError::InvalidArgument("Runner epoch exceeds SQLite range".into())
        })?;
        let changed = db_err!(self.db.conn().execute(
            "UPDATE box_state SET json=json_set(json,'$.runner_launch',json_object('Spawning',?2))
             WHERE id=?1 AND pid IS NULL AND coalesce(
                json_extract(json,'$.runner_launch.Started'),
                json_extract(json,'$.runner_launch.NotSpawned'),
                json_extract(json,'$.runner_launch.Failed'),
                CASE WHEN json_type(json,'$.runner_launch') IS NULL AND ?2>1 THEN 0 END) < ?2",
            params![id, epoch],
        ))?;
        if changed != 1 {
            return Err(BoxliteError::InvalidState("unverified Runner epoch".into()));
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
                 '$.outbound_policy', json_extract(json, '$.outbound_policy'), \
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
            "INSERT INTO box_state (id, status, pid, json) VALUES (?1, ?2, ?3, ?4)",
            params![config.id, state.status.as_str(), state.pid, state_json],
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
    fn runner_launch_commits_before_spawn_and_survives_stop() {
        use crate::litebox::RunnerLaunch::*;
        let (store, dir) = create_test_db();
        let mut state = BoxState::new();
        state.runner_launch = Some(NotSpawned(0));
        store.save(&create_test_config(TEST_ID_1), &state).unwrap();
        let other = BoxStore::new(Database::open(&dir.path().join("test.db")).unwrap());
        let read = || other.load_state(TEST_ID_1).unwrap().unwrap();
        assert!(store.prewrite_spawn(TEST_ID_1, 0).is_err());
        assert!(store.prewrite_spawn(TEST_ID_1, u64::MAX).is_err());
        store.prewrite_spawn(TEST_ID_1, 1).unwrap();
        let mut state = read();
        assert_eq!(state.runner_launch, Some(Spawning(1)));
        assert_eq!(state.status, BoxStatus::Configured);
        assert!(store.prewrite_spawn(TEST_ID_1, 1).is_err());
        assert!(store.prewrite_spawn(TEST_ID_1, 2).is_err());
        state.set_pid(Some(123));
        state.set_status(BoxStatus::Running);
        state.mark_started();
        store.update_state(TEST_ID_1, &state).unwrap();
        assert_eq!(read().runner_launch, Some(Started(1)));
        assert!(store.prewrite_spawn(TEST_ID_1, 2).is_err());
        state.mark_stop();
        store.update_state(TEST_ID_1, &state).unwrap();
        assert_eq!(read().runner_launch, Some(Started(1)));
        assert!(store.prewrite_spawn(TEST_ID_1, 1).is_err());
        store.prewrite_spawn(TEST_ID_1, 2).unwrap();
        let second = read();
        assert_eq!(second.started_at, state.started_at);
        assert_eq!(second.runner_launch, Some(Spawning(2)));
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
