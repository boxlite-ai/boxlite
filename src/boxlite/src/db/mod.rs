//! Database layer for boxlite.
//!
//! Provides SQLite-based persistence using Podman-style pattern:
//! - BoxConfig: Immutable configuration (stored once at creation)
//! - BoxState: Mutable state (updated during lifecycle)
//!
//! Uses JSON blob pattern for flexibility with queryable columns for performance.

pub(crate) mod base_disk;
mod boxes;
mod images;
pub(crate) mod migration;
mod schema;
pub(crate) mod snapshot;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use parking_lot::{Mutex, MutexGuard};
use rusqlite::{Connection, OpenFlags, OptionalExtension};

use boxlite_shared::errors::{BoxliteError, BoxliteResult};

pub(crate) use base_disk::BaseDiskStore;
pub use boxes::BoxStore;
pub(crate) use boxes::StoredOutbound;
pub(crate) use boxes::mounts::Mounts;
pub use images::{CachedImage, ImageIndexStore};
pub(crate) use snapshot::SnapshotStore;

/// Helper macro to convert rusqlite errors to BoxliteError.
macro_rules! db_err {
    ($result:expr) => {
        $result.map_err(|e| BoxliteError::Database(e.to_string()))
    };
}

pub(crate) use db_err;

/// SQLite database handle.
///
/// Thread-safe via `parking_lot::Mutex`. Domain-specific stores
/// wrap this to provide their APIs (e.g., `BoxMetadataStore`).
#[derive(Clone)]
pub struct Database {
    conn: Arc<Mutex<Connection>>,
    path: Arc<PathBuf>,
}

impl Database {
    /// Open or create the database.
    ///
    /// `db_path` is the path to the SQLite file. The `home_dir` (e.g., `~/.boxlite`)
    /// is derived from the DB path for migrations that need filesystem access.
    pub fn open(db_path: &Path) -> BoxliteResult<Self> {
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent)?;
        }

        let conn = db_err!(Connection::open(db_path))?;

        // SQLite configuration (matches Podman patterns)
        // - WAL mode: Better concurrent read performance
        // - NORMAL sync: Avoids syncing the WAL on every commit
        // - Foreign keys: Referential integrity
        // - Busy timeout: 100s to handle long operations (Podman uses 100s)
        db_err!(conn.execute_batch(
            "
            PRAGMA journal_mode=WAL;
            PRAGMA synchronous=NORMAL;
            PRAGMA foreign_keys=ON;
            PRAGMA busy_timeout=100000;
            "
        ))?;

        Self::init_schema(&conn, db_path)?;
        db_err!(conn.execute_batch(schema::PROTECTED_BOOT_RETIREMENT_TABLE))?;

        let path = conn
            .path()
            .filter(|path| !path.is_empty())
            .map_or_else(|| db_path.to_path_buf(), PathBuf::from);
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            path: Arc::new(path),
        })
    }

    /// Acquire the database connection.
    pub(crate) fn conn(&self) -> MutexGuard<'_, Connection> {
        self.conn.lock()
    }

    pub(crate) fn open_separate(
        &self,
        flags: OpenFlags,
        busy_timeout: Duration,
    ) -> rusqlite::Result<Connection> {
        let conn = Connection::open_with_flags(self.path.as_path(), flags)?;
        conn.busy_timeout(busy_timeout)?;
        Ok(conn)
    }

    /// Initialize database schema.
    ///
    /// Order of operations:
    /// 1. Create schema_version table (safe, no dependencies)
    /// 2. Check current version
    /// 3. New DB: apply full schema
    ///    Existing DB with older version: run migrations automatically
    ///    Existing DB with newer version: error (need newer boxlite)
    ///    Existing DB with same version: nothing to do
    fn init_schema(conn: &Connection, db_path: &Path) -> BoxliteResult<()> {
        // Step 1: Create schema_version table first (always safe)
        db_err!(conn.execute_batch(schema::SCHEMA_VERSION_TABLE))?;

        // Step 2: Check current version
        let current_version: Option<i32> = db_err!(
            conn.query_row(
                "SELECT version FROM schema_version WHERE id = 1",
                [],
                |row| row.get(0),
            )
            .optional()
        )?;

        match current_version {
            None => {
                // New database - apply full latest schema
                Self::apply_full_schema(conn)?;
            }
            Some(v) if v == schema::SCHEMA_VERSION => {
                // Already at current version - nothing to do
            }
            Some(v) if v > schema::SCHEMA_VERSION => {
                // Database is newer than this process - user needs to upgrade boxlite
                return Err(BoxliteError::Database(format!(
                    "Schema version mismatch: database has v{}, process expects v{}. \
                     Upgrade boxlite to a newer version.",
                    v,
                    schema::SCHEMA_VERSION
                )));
            }
            Some(v) => {
                // Older database - run migrations automatically
                tracing::info!(
                    "Database schema v{} is older than expected v{}, running migrations",
                    v,
                    schema::SCHEMA_VERSION
                );
                // Derive home_dir from db_path: ~/.boxlite/db/boxlite.db → ~/.boxlite/
                let home_dir = db_path.parent().and_then(|db_dir| db_dir.parent());
                migration::run_migrations(conn, v, home_dir)?;
            }
        }

        Ok(())
    }

    /// Apply the versioned schema for a new database.
    fn apply_full_schema(conn: &Connection) -> BoxliteResult<()> {
        for sql in schema::core_schemas() {
            db_err!(conn.execute_batch(sql))?;
        }

        let now = Utc::now().to_rfc3339();
        db_err!(conn.execute(
            "INSERT INTO schema_version (id, version, updated_at) VALUES (1, ?1, ?2)",
            rusqlite::params![schema::SCHEMA_VERSION, now],
        ))?;

        tracing::info!(
            "Initialized database schema version {}",
            schema::SCHEMA_VERSION
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn test_db_open() {
        let temp_dir = TempDir::new().unwrap();
        let db_path = temp_dir.path().join("test.db");
        let db = Database::open(&db_path).unwrap();
        let conn = db.conn();
        let journal_mode: String = conn
            .pragma_query_value(None, "journal_mode", |row| row.get(0))
            .unwrap();
        let synchronous: i32 = conn
            .pragma_query_value(None, "synchronous", |row| row.get(0))
            .unwrap();

        assert_eq!(journal_mode, "wal");
        assert_eq!(synchronous, 1);
    }

    #[test]
    fn test_open_v10_initializes_retirement_table_without_upgrading_schema() {
        let temp_dir = TempDir::new().unwrap();
        let db_path = temp_dir.path().join("test.db");
        {
            let conn = Connection::open(&db_path).unwrap();
            for sql in schema::core_schemas() {
                conn.execute_batch(sql).unwrap();
            }
            assert!(
                !conn
                    .table_exists(None, "protected_boot_retirement")
                    .unwrap()
            );
            conn.execute(
                "INSERT INTO schema_version (id, version, updated_at) VALUES (1, 10, ?1)",
                [Utc::now().to_rfc3339()],
            )
            .unwrap();
        }

        for _ in 0..2 {
            let db = Database::open(&db_path).unwrap();
            let conn = db.conn();
            let version: i32 = conn
                .query_row(
                    "SELECT version FROM schema_version WHERE id = 1",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(
                version, 10,
                "a prior Runner must still be able to open the database"
            );

            conn.prepare("SELECT receipts FROM protected_boot_retirement WHERE box_id = ?1")
                .unwrap();
            conn.prepare(
                "SELECT receipts FROM protected_boot_retirement
                 INDEXED BY protected_boot_retirement_name_idx WHERE box_name = ?1",
            )
            .unwrap();
        }
    }

    #[test]
    fn test_db_open_creates_all_tables() {
        let temp_dir = TempDir::new().unwrap();
        let db_path = temp_dir.path().join("test.db");
        let db = Database::open(&db_path).unwrap();

        let conn = db.conn();

        // Verify all tables exist
        let tables: Vec<String> = {
            let mut stmt = conn
                .prepare("SELECT name FROM sqlite_master WHERE type='table' ORDER BY name")
                .unwrap();
            stmt.query_map([], |row| row.get(0))
                .unwrap()
                .map(|r| r.unwrap())
                .collect()
        };

        assert!(tables.contains(&"schema_version".to_string()));
        assert!(tables.contains(&"box_config".to_string()));
        assert!(tables.contains(&"box_state".to_string()));
        assert!(tables.contains(&"alive".to_string()));
        assert!(tables.contains(&"image_index".to_string()));
        assert!(tables.contains(&"base_disk".to_string()));
        assert!(tables.contains(&"base_disk_ref".to_string()));
        assert!(tables.contains(&"snapshot".to_string()));
    }

    #[test]
    fn test_db_migration_v4_to_v7() {
        let temp_dir = TempDir::new().unwrap();
        let db_path = temp_dir.path().join("test.db");

        // Simulate a v4 database (without snapshots or box_snapshot table)
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(schema::SCHEMA_VERSION_TABLE).unwrap();
            conn.execute_batch(schema::BOX_CONFIG_TABLE).unwrap();
            conn.execute_batch(schema::BOX_STATE_TABLE).unwrap();
            conn.execute_batch(schema::ALIVE_TABLE).unwrap();
            conn.execute_batch(schema::IMAGE_INDEX_TABLE).unwrap();

            let now = Utc::now().to_rfc3339();
            conn.execute(
                "INSERT INTO schema_version (id, version, updated_at) VALUES (1, 4, ?1)",
                rusqlite::params![now],
            )
            .unwrap();
        }

        // Open with current code - should auto-migrate to v7
        let db = Database::open(&db_path).unwrap();
        let conn = db.conn();

        // Verify migration succeeded
        let version: i32 = conn
            .query_row(
                "SELECT version FROM schema_version WHERE id = 1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(version, schema::SCHEMA_VERSION);

        // Verify v7 tables exist
        for table in ["base_disk", "base_disk_ref", "snapshot"] {
            let exists: bool = conn
                .query_row(
                    "SELECT COUNT(*) > 0 FROM sqlite_master WHERE type='table' AND name=?1",
                    rusqlite::params![table],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(exists, "{table} table should exist after migration");
        }

        // box_snapshot should be dropped by v6→v7 migration
        let old_exists: bool = conn
            .query_row(
                "SELECT COUNT(*) > 0 FROM sqlite_master WHERE type='table' AND name='box_snapshot'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            !old_exists,
            "box_snapshot table should be dropped after v6→v7 migration"
        );
    }

    #[test]
    fn test_db_migration_v5_to_v7() {
        let temp_dir = TempDir::new().unwrap();
        let db_path = temp_dir.path().join("test.db");

        // Simulate a v5 database (with old snapshots table)
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(schema::SCHEMA_VERSION_TABLE).unwrap();
            conn.execute_batch(schema::BOX_CONFIG_TABLE).unwrap();
            conn.execute_batch(schema::BOX_STATE_TABLE).unwrap();
            conn.execute_batch(schema::ALIVE_TABLE).unwrap();
            conn.execute_batch(schema::IMAGE_INDEX_TABLE).unwrap();
            conn.execute_batch(
                r#"
                CREATE TABLE IF NOT EXISTS snapshots (
                    id TEXT PRIMARY KEY NOT NULL,
                    box_id TEXT NOT NULL,
                    name TEXT NOT NULL,
                    description TEXT NOT NULL DEFAULT '',
                    created_at TEXT NOT NULL,
                    FOREIGN KEY (box_id) REFERENCES box_config(id) ON DELETE CASCADE
                );
                "#,
            )
            .unwrap();

            let now = Utc::now().to_rfc3339();
            conn.execute(
                "INSERT INTO schema_version (id, version, updated_at) VALUES (1, 5, ?1)",
                rusqlite::params![now],
            )
            .unwrap();
        }

        // Open with current code - should auto-migrate to v7
        let db = Database::open(&db_path).unwrap();
        let conn = db.conn();

        let version: i32 = conn
            .query_row(
                "SELECT version FROM schema_version WHERE id = 1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(version, schema::SCHEMA_VERSION);

        // v7 tables should exist
        for table in ["base_disk", "base_disk_ref", "snapshot"] {
            let exists: bool = conn
                .query_row(
                    "SELECT COUNT(*) > 0 FROM sqlite_master WHERE type='table' AND name=?1",
                    rusqlite::params![table],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(exists, "{table} table should exist after migration");
        }
    }

    #[test]
    fn test_db_rejects_newer_version() {
        let temp_dir = TempDir::new().unwrap();
        let db_path = temp_dir.path().join("test.db");

        // Create a database with a version higher than current
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(schema::SCHEMA_VERSION_TABLE).unwrap();
            let now = Utc::now().to_rfc3339();
            conn.execute(
                "INSERT INTO schema_version (id, version, updated_at) VALUES (1, 999, ?1)",
                rusqlite::params![now],
            )
            .unwrap();
        }

        // Should fail with version mismatch
        let result = Database::open(&db_path);
        assert!(result.is_err());
        match result {
            Err(e) => {
                let err = e.to_string();
                assert!(err.contains("Schema version mismatch"));
                assert!(err.contains("Upgrade boxlite"));
            }
            Ok(_) => panic!("expected error"),
        }
    }
}
