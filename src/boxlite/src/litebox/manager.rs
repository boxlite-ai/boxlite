//! Box state backend.
//!
//! Pure database access layer for box persistence.
//! No in-memory cache - queries go directly to database.

use std::sync::Arc;

use boxlite_shared::errors::{BoxliteError, BoxliteResult};

use crate::db::BoxStore;
use crate::litebox::config::BoxConfig;
use crate::runtime::id::BoxID;
use crate::runtime::types::BoxState;

/// State backend for box persistence.
///
/// Pure database access layer for box state.
/// All queries go directly to database - no in-memory cache.
#[derive(Clone)]
pub struct BoxManager {
    store: Arc<BoxStore>,
}

impl std::fmt::Debug for BoxManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BoxManager").finish()
    }
}

impl BoxManager {
    /// Create a new manager with the given store.
    pub fn new(store: BoxStore) -> Self {
        Self {
            store: Arc::new(store),
        }
    }

    pub(crate) fn store(&self) -> &BoxStore {
        &self.store
    }

    /// Get a reference to the underlying database.
    #[allow(dead_code)] // Used by snapshots (temporarily disabled)
    pub(crate) fn db(&self) -> crate::db::Database {
        self.store.db()
    }

    // ========================================================================
    // State Interface
    // ========================================================================

    /// Add a new box to the database.
    pub fn add_box(&self, config: &BoxConfig, state: &BoxState) -> BoxliteResult<()> {
        self.add_box_with_origin(config, state, None)
    }

    pub(crate) fn add_box_with_origin(
        &self,
        config: &BoxConfig,
        state: &BoxState,
        origin: Option<crate::db::BoxOrigin<'_>>,
    ) -> BoxliteResult<()> {
        // Check name uniqueness if name is set
        if let Some(name) = &config.name
            && self.box_by_name(name)?.is_some()
        {
            return Err(BoxliteError::InvalidState(format!(
                "box with name '{}' already exists",
                name
            )));
        }

        // Check ID uniqueness
        if self.has_box(&config.id)? {
            return Err(BoxliteError::InvalidState(format!(
                "box {} already exists",
                config.id
            )));
        }

        if origin.is_some() {
            self.store.save_with_origin(config, state, origin)?;
        } else {
            self.store.save(config, state)?;
        }

        tracing::debug!(
            box_id = %config.id,
            name = ?config.name,
            status = ?state.status,
            "Added box to state"
        );

        Ok(())
    }

    /// Remove a box from the database.
    pub fn remove_box(&self, id: &BoxID) -> BoxliteResult<()> {
        // Check if box exists
        if !self.has_box(id)? {
            return Err(BoxliteError::NotFound(format!("box {}", id)));
        }

        self.store.delete(id.as_str())?;

        tracing::debug!(box_id = %id, "Removed box from state");

        Ok(())
    }

    /// Get a box by exact ID.
    pub fn box_by_id(&self, id: &BoxID) -> BoxliteResult<Option<(BoxConfig, BoxState)>> {
        self.store.load(id.as_str())
    }

    /// Only an exact name can reserve a name or identify a box for reuse.
    pub(crate) fn box_by_name(&self, name: &str) -> BoxliteResult<Option<(BoxConfig, BoxState)>> {
        self.store.load_by_name(name)
    }

    /// Look up a box by exact ID, then exact name, then unambiguous ID prefix.
    pub fn lookup_box(&self, id_or_name: &str) -> BoxliteResult<Option<(BoxConfig, BoxState)>> {
        self.store.lookup(id_or_name)
    }

    /// Lookup a box ID by ID prefix or name.
    pub fn lookup_box_id(&self, id_or_name: &str) -> BoxliteResult<Option<BoxID>> {
        self.store.lookup_id(id_or_name)
    }

    /// Check if a box exists by exact ID.
    pub fn has_box(&self, id: &BoxID) -> BoxliteResult<bool> {
        self.store.exists(id.as_str())
    }

    /// Get all boxes.
    pub fn all_boxes(&self, _load_state: bool) -> BoxliteResult<Vec<(BoxConfig, BoxState)>> {
        self.store.list_all()
    }

    /// Get every persisted configuration, including records with no state row.
    pub fn all_box_configs(&self) -> BoxliteResult<Vec<BoxConfig>> {
        self.store.list_configs()
    }

    /// Save box state to the database.
    ///
    /// Reads state from the provided BoxState and persists to DB.
    pub fn save_box(&self, id: &BoxID, state: &BoxState) -> BoxliteResult<()> {
        self.store.update_state(id.as_str(), state)?;

        tracing::trace!(
            box_id = %id,
            status = ?state.status,
            "Saved box state to database"
        );

        Ok(())
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub(crate) fn memory_resize(
        &self,
        id: &BoxID,
    ) -> BoxliteResult<Option<super::state::MemoryResizeState>> {
        self.store.memory_resize(id.as_str())
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub(crate) fn memory_resize_for_startup(
        &self,
        id: &BoxID,
    ) -> BoxliteResult<Option<super::state::MemoryResizeState>> {
        self.store.memory_resize_for_startup(id.as_str())
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub(crate) fn save_cpu_resize(
        &self,
        id: &BoxID,
        pid: u32,
        allocation: crate::runtime::cpu_count::CpuCount,
    ) -> BoxliteResult<()> {
        self.store.update_cpu_resize(id.as_str(), pid, allocation)
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub(crate) fn save_cpu_resize_offline(
        &self,
        id: &BoxID,
        allocation: crate::runtime::cpu_count::CpuCount,
    ) -> BoxliteResult<()> {
        self.store
            .update_cpu_resize_offline(id.as_str(), allocation)
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub(crate) fn save_memory_resize_offline(
        &self,
        id: &BoxID,
        memory_mib: u32,
    ) -> BoxliteResult<()> {
        self.store
            .update_memory_resize_offline(id.as_str(), memory_mib)
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub(crate) fn save_memory_resize(
        &self,
        id: &BoxID,
        state: super::state::MemoryResizeState,
    ) -> BoxliteResult<()> {
        self.store.update_memory_resize(id.as_str(), state)
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub(crate) fn save_memory_resize_for_startup(
        &self,
        id: &BoxID,
        state: super::state::MemoryResizeState,
    ) -> BoxliteResult<()> {
        self.store
            .update_memory_resize_for_startup(id.as_str(), state)
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub fn save_disk_size(&self, id: &BoxID, disk_size_gb: u64) -> BoxliteResult<()> {
        self.store.update_disk_size(id.as_str(), disk_size_gb)
    }

    #[cfg(test)]
    pub fn save_outbound(
        &self,
        id: &BoxID,
        policy: &crate::runtime::options::OutboundNetworkConfig,
    ) -> BoxliteResult<()> {
        self.store
            .save_policy(id.as_str(), policy, None)
            .map_err(|error| error.error())
    }

    /// Load box state from the database.
    ///
    /// Returns the latest state from DB.
    pub fn update_box(&self, id: &BoxID) -> BoxliteResult<BoxState> {
        self.store
            .load_state(id.as_str())?
            .ok_or_else(|| BoxliteError::NotFound(id.to_string()))
    }

    /// Atomically consume a pending memory checkpoint restore latch and bind
    /// it to `shim_pid`.
    pub fn consume_memory_restore(&self, id: &BoxID, shim_pid: u32) -> BoxliteResult<BoxState> {
        self.store.consume_memory_restore(id.as_str(), shim_pid)
    }

    /// Mark a box's container rootfs disk as initialized without modifying
    /// lifecycle columns (`status`, `pid`).
    pub fn mark_rootfs_initialized(
        &self,
        id: &BoxID,
        resolved_image: Option<&crate::images::ResolvedImage>,
    ) -> BoxliteResult<()> {
        self.store
            .mark_rootfs_initialized(id.as_str(), resolved_image)
    }

    /// Atomically persist or clear the active container ID override without
    /// modifying lifecycle columns (`status`, `pid`).
    pub fn set_container_id(
        &self,
        id: &BoxID,
        container_id: Option<&crate::runtime::types::ContainerID>,
    ) -> BoxliteResult<()> {
        self.store.set_container_id(id.as_str(), container_id)
    }

    /// Atomically fence an app-snapshot restore launch with `status = Paused`,
    /// `pid`, `container_id`, `rootfs_initialized = true`, and `resolved_image`
    /// (when present) before launching the detached restore shim.
    pub fn record_app_restore_launch(
        &self,
        id: &BoxID,
        pid: u32,
        container_id: &crate::runtime::types::ContainerID,
        resolved_image: Option<&crate::images::ResolvedImage>,
    ) -> BoxliteResult<()> {
        self.store
            .record_app_restore_launch(id.as_str(), pid, container_id, resolved_image)
    }

    /// Atomically release a confirmed-stopped app-snapshot restore fence
    /// (`status = Failed`, `pid = None`) while keeping `container_id`,
    /// `rootfs_initialized`, and `resolved_image` intact.
    pub fn clear_app_restore_fence(&self, id: &BoxID) -> BoxliteResult<()> {
        self.store.clear_app_restore_fence(id.as_str())
    }

    /// Normalize legacy rows carrying `$.pending_app_restore` in
    /// `box_state.json`.
    pub fn normalize_legacy_pending_app_restore(&self) -> BoxliteResult<()> {
        self.store.normalize_legacy_pending_app_restore()
    }

    // ========================================================================
    // Recovery helpers
    // ========================================================================

    /// Check and handle system reboot.
    ///
    /// Returns true if a reboot was detected.
    pub fn check_and_handle_reboot(&self) -> BoxliteResult<bool> {
        let is_reboot = self.store.check_and_update_boot()?;

        if is_reboot {
            tracing::info!("Detected system reboot, resetting active boxes to stopped");
            let reset_ids = self.store.reset_active_boxes_after_reboot()?;
            for id in &reset_ids {
                tracing::info!(box_id = %id, "Reset box to stopped after reboot");
            }
        }

        Ok(is_reboot)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Database;
    use crate::litebox::config::ContainerRuntimeConfig;
    use crate::runtime::id::BoxID;
    use crate::runtime::types::{BoxStatus, ContainerID};
    use crate::vmm::VmmKind;
    use chrono::Utc;
    use std::path::PathBuf;
    use tempfile::tempdir;

    fn create_test_store() -> BoxStore {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test.db");
        let db = Database::open(&db_path).unwrap();
        BoxStore::new(db)
    }

    fn create_test_config(id: &str) -> BoxConfig {
        use crate::runtime::options::{BoxOptions, RootfsSpec};
        BoxConfig {
            id: BoxID::parse(id).unwrap(),
            name: None,
            created_at: Utc::now(),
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
            box_home: PathBuf::from("/tmp/box"),
        }
    }

    fn create_test_state(status: BoxStatus) -> BoxState {
        let mut state = BoxState::new();
        state.set_status(status);
        state
    }

    const TEST_ID_1: &str = "01HJK4TNRPQSXYZ8WM6NCVT9R1";
    const TEST_ID_2: &str = "01HJK4TNRPQSXYZ8WM6NCVT9R2";
    const TEST_ID_3: &str = "01HJK4TNRPQSXYZ8WM6NCVT9R3";

    #[test]
    fn test_add_box_and_box_by_id() {
        let store = create_test_store();
        let manager = BoxManager::new(store);
        let config = create_test_config(TEST_ID_1);
        let state = BoxState::new();

        manager.add_box(&config, &state).unwrap();

        let (retrieved_config, retrieved_state) = manager.box_by_id(&config.id).unwrap().unwrap();
        assert_eq!(retrieved_config.id, config.id);
        assert_eq!(retrieved_state.status, BoxStatus::Configured);
    }

    #[test]
    fn test_add_box_duplicate_id_fails() {
        let store = create_test_store();
        let manager = BoxManager::new(store);
        let config = create_test_config(TEST_ID_1);
        let state = BoxState::new();

        manager.add_box(&config, &state).unwrap();
        let result = manager.add_box(&config, &state);

        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("already exists"));
    }

    #[test]
    fn test_add_box_duplicate_name_fails() {
        let store = create_test_store();
        let manager = BoxManager::new(store);

        let mut config1 = create_test_config(TEST_ID_1);
        config1.name = Some("my-box".to_string());
        let state1 = BoxState::new();

        let mut config2 = create_test_config(TEST_ID_2);
        config2.name = Some("my-box".to_string());
        let state2 = BoxState::new();

        manager.add_box(&config1, &state1).unwrap();
        let result = manager.add_box(&config2, &state2);

        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("already exists"));
    }

    #[test]
    fn add_box_allows_name_matching_id_prefix() {
        let manager = BoxManager::new(create_test_store());
        let original = create_test_config("c4abcdefghij");
        let state = BoxState::new();
        manager.add_box(&original, &state).unwrap();
        assert_eq!(manager.lookup_box("c4").unwrap().unwrap().0.id, original.id);
        assert_eq!(manager.lookup_box_id("c4").unwrap().unwrap(), original.id);

        let mut named = create_test_config("xy1234567890");
        named.name = Some("c4".into());
        manager.add_box(&named, &state).unwrap();
        assert_eq!(manager.lookup_box_id("c4").unwrap().unwrap(), named.id);
        assert_eq!(manager.lookup_box_id("c4a").unwrap().unwrap(), original.id);

        let mut duplicate = create_test_config("zz1234567890");
        duplicate.name = named.name;
        assert!(matches!(
            manager.add_box(&duplicate, &state),
            Err(BoxliteError::InvalidState(message)) if message == "box with name 'c4' already exists"
        ));
    }

    #[test]
    fn test_has_box() {
        let store = create_test_store();
        let manager = BoxManager::new(store);
        let config = create_test_config(TEST_ID_1);
        let state = BoxState::new();

        assert!(!manager.has_box(&config.id).unwrap());
        manager.add_box(&config, &state).unwrap();
        assert!(manager.has_box(&config.id).unwrap());
    }

    #[test]
    fn test_lookup_box_by_name() {
        let store = create_test_store();
        let manager = BoxManager::new(store);

        let mut config = create_test_config(TEST_ID_1);
        config.name = Some("my-box".to_string());
        let state = BoxState::new();

        manager.add_box(&config, &state).unwrap();

        let result = manager.lookup_box("my-box").unwrap();
        assert!(result.is_some());
        assert_eq!(result.unwrap().0.id.as_str(), TEST_ID_1);
    }

    #[test]
    fn test_lookup_box_by_id_prefix() {
        let store = create_test_store();
        let manager = BoxManager::new(store);
        let config = create_test_config(TEST_ID_1);
        let state = BoxState::new();

        manager.add_box(&config, &state).unwrap();

        // Use first 12 chars as prefix
        let result = manager.lookup_box(&TEST_ID_1[..12]).unwrap();
        assert!(result.is_some());
        assert_eq!(result.unwrap().0.id.as_str(), TEST_ID_1);
    }

    #[test]
    fn test_lookup_box_ambiguous_prefix() {
        let store = create_test_store();
        let manager = BoxManager::new(store);

        // Use IDs with same prefix
        manager
            .add_box(&create_test_config(TEST_ID_1), &BoxState::new())
            .unwrap();
        manager
            .add_box(&create_test_config(TEST_ID_2), &BoxState::new())
            .unwrap();

        // Common prefix for TEST_ID_1 and TEST_ID_2
        let result = manager.lookup_box("01HJK4TNRPQSXYZ8WM6NCVT9R");
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("multiple boxes match")
        );
    }

    #[test]
    fn test_all_boxes() {
        let store = create_test_store();
        let manager = BoxManager::new(store);

        manager
            .add_box(
                &create_test_config(TEST_ID_1),
                &create_test_state(BoxStatus::Running),
            )
            .unwrap();
        manager
            .add_box(
                &create_test_config(TEST_ID_2),
                &create_test_state(BoxStatus::Stopped),
            )
            .unwrap();
        manager
            .add_box(
                &create_test_config(TEST_ID_3),
                &create_test_state(BoxStatus::Running),
            )
            .unwrap();

        let boxes = manager.all_boxes(true).unwrap();
        assert_eq!(boxes.len(), 3);
    }

    #[test]
    fn test_remove_box() {
        let store = create_test_store();
        let manager = BoxManager::new(store);
        let config = create_test_config(TEST_ID_1);
        let state = BoxState::new();

        manager.add_box(&config, &state).unwrap();
        manager.remove_box(&config.id).unwrap();

        assert!(manager.box_by_id(&config.id).unwrap().is_none());
    }

    #[test]
    fn test_save_and_update_box() {
        let store = create_test_store();
        let manager = BoxManager::new(store);
        let config = create_test_config(TEST_ID_1);
        let state = BoxState::new();

        manager.add_box(&config, &state).unwrap();

        // Save new state
        let mut new_state = BoxState::new();
        new_state.set_status(BoxStatus::Running);
        new_state.set_pid(Some(12345));
        manager.save_box(&config.id, &new_state).unwrap();

        // Update (load from DB)
        let loaded_state = manager.update_box(&config.id).unwrap();
        assert_eq!(loaded_state.status, BoxStatus::Running);
        assert_eq!(loaded_state.pid, Some(12345));
    }

    #[test]
    fn test_lookup_and_add_do_not_scan_unrelated_rows() {
        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("test.db")).unwrap();
        let manager = BoxManager::new(BoxStore::new(db));

        const UNRELATED_ID: &str = "01HJK4TNRPQSXYZ8WM6NCVT9R1";
        const TARGET_ID: &str = "02HJK4TNRPQSXYZ8WM6NCVT9R2";
        const FRESH_ID: &str = "03HJK4TNRPQSXYZ8WM6NCVT9R3";
        const DUP_ID: &str = "04HJK4TNRPQSXYZ8WM6NCVT9R4";
        const CASE_DIFF_ID: &str = "05HJK4TNRPQSXYZ8WM6NCVT9R5";

        let mut unrelated = create_test_config(UNRELATED_ID);
        unrelated.name = Some("unrelated".to_string());
        manager.add_box(&unrelated, &BoxState::new()).unwrap();

        let mut target = create_test_config(TARGET_ID);
        target.name = Some("target".to_string());
        manager.add_box(&target, &BoxState::new()).unwrap();

        // Corrupt the unrelated row's JSON; any full-table scan will fail to deserialize it.
        manager
            .db()
            .conn()
            .execute(
                "UPDATE box_config SET json = 'not-valid-json' WHERE id = ?1",
                [UNRELATED_ID],
            )
            .unwrap();

        let found_by_name = manager.box_by_name("target").unwrap().unwrap();
        assert_eq!(found_by_name.0.id.as_str(), TARGET_ID);
        assert!(manager.box_by_name("missing").unwrap().is_none());
        assert!(manager.box_by_name(TARGET_ID).unwrap().is_none());
        assert!(manager.box_by_name("02HJK").unwrap().is_none());

        let found = manager.lookup_box("target").unwrap().unwrap();
        assert_eq!(found.0.id.as_str(), TARGET_ID);

        assert!(manager.lookup_box("missing").unwrap().is_none());

        let found_id = manager.lookup_box_id("target").unwrap().unwrap();
        assert_eq!(found_id.as_str(), TARGET_ID);

        let found_prefix = manager.lookup_box("02HJK").unwrap().unwrap();
        assert_eq!(found_prefix.0.id.as_str(), TARGET_ID);

        let mut fresh = create_test_config(FRESH_ID);
        fresh.name = Some("fresh".to_string());
        manager.add_box(&fresh, &BoxState::new()).unwrap();

        let mut duplicate = create_test_config(DUP_ID);
        duplicate.name = Some("target".to_string());
        let dup_err = manager.add_box(&duplicate, &BoxState::new()).unwrap_err();
        assert!(
            matches!(dup_err, BoxliteError::InvalidState(_)),
            "expected InvalidState for duplicate name, got {dup_err:?}"
        );

        let mut case_diff = create_test_config(CASE_DIFF_ID);
        case_diff.name = Some("Target".to_string());
        manager.add_box(&case_diff, &BoxState::new()).unwrap();

        // Accessing the corrupted row itself still fails when loading JSON, while
        // ID-only and existence checks bypass JSON deserialization.
        let corrupt_by_name_err = manager.box_by_name("unrelated").unwrap_err();
        assert!(
            matches!(corrupt_by_name_err, BoxliteError::Database(_)),
            "expected Database error for corrupted row JSON in box_by_name, got {corrupt_by_name_err:?}"
        );
        let corrupt_err = manager.lookup_box("unrelated").unwrap_err();
        assert!(
            matches!(corrupt_err, BoxliteError::Database(_)),
            "expected Database error for corrupted row JSON, got {corrupt_err:?}"
        );
        let unrelated_id = BoxID::parse(UNRELATED_ID).unwrap();
        assert_eq!(
            manager.lookup_box_id("unrelated").unwrap().as_ref(),
            Some(&unrelated_id)
        );
        assert!(manager.has_box(&unrelated_id).unwrap());
    }

    #[test]
    fn test_bulk_named_box_creation_and_lookup_scalability() {
        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("test.db")).unwrap();
        let manager = BoxManager::new(BoxStore::new(db));

        let count = 1000usize;
        let mut expected_ids = Vec::with_capacity(count);
        let state = BoxState::new();

        let start = std::time::Instant::now();
        for i in 0..count {
            let name = format!("bench-box-{i:04}");
            // Simulate create_inner's pre-check followed by add_box_impl.
            assert!(manager.box_by_name(&name).unwrap().is_none());

            let id = BoxID::parse(&format!("01HJK4TNRPQSXYZ8WM6NCV{i:04}")).unwrap();
            let mut config = create_test_config(id.as_str());
            config.name = Some(name);
            manager.add_box(&config, &state).unwrap();
            expected_ids.push(id);
        }
        let elapsed = start.elapsed();
        eprintln!(
            "bulk {count} named boxes lookup+add elapsed: {}ms",
            elapsed.as_millis()
        );

        assert_eq!(
            manager.lookup_box("bench-box-0000").unwrap().unwrap().0.id,
            expected_ids[0]
        );
        assert_eq!(
            manager.lookup_box("bench-box-0500").unwrap().unwrap().0.id,
            expected_ids[500]
        );
        assert_eq!(
            manager.lookup_box("bench-box-0999").unwrap().unwrap().0.id,
            expected_ids[999]
        );
        assert!(manager.lookup_box("bench-box-missing").unwrap().is_none());
    }
}
