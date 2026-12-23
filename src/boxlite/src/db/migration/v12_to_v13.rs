//! Migration v12 → v13: add the pending/committed state and op_id to
//! `disk_backing`.
//!
//! Rows backfilled or written by v11 are treated as committed; new mutations
//! record pending intent rows before touching disk files.

use std::path::Path;

use rusqlite::Connection;

use boxlite_shared::errors::{BoxliteError, BoxliteResult};

use super::{Migration, db_err};

pub(crate) struct AddDiskBackingState;

impl Migration for AddDiskBackingState {
    fn source_version(&self) -> i32 {
        12
    }

    fn target_version(&self) -> i32 {
        13
    }

    fn description(&self) -> &str {
        "Add pending/committed state and op_id to disk_backing"
    }

    fn run(&self, conn: &Connection, _home_dir: Option<&Path>) -> BoxliteResult<()> {
        fn has_column(conn: &Connection, table: &str, column: &str) -> BoxliteResult<bool> {
            let mut stmt = db_err!(conn.prepare(&format!("PRAGMA table_info({table})")))?;
            let rows = db_err!(stmt.query_map([], |row| row.get::<_, String>(1)))?;
            for row in rows {
                if db_err!(row)? == column {
                    return Ok(true);
                }
            }
            Ok(false)
        }

        // A database upgraded from v10 through the current v11 step already
        // creates the latest table shape; only add missing columns on a v11 DB.
        if !has_column(conn, "disk_backing", "state")? {
            db_err!(conn.execute(
                "ALTER TABLE disk_backing ADD COLUMN state TEXT NOT NULL DEFAULT 'committed'",
                [],
            ))?;
        }
        if !has_column(conn, "disk_backing", "op_id")? {
            db_err!(conn.execute("ALTER TABLE disk_backing ADD COLUMN op_id TEXT", []))?;
        }
        db_err!(conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_disk_backing_state ON disk_backing(state)",
            [],
        ))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::schema;
    use tempfile::TempDir;

    #[test]
    fn migration_adds_state_columns_with_committed_default() {
        let home = TempDir::new().unwrap();
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(schema::SCHEMA_VERSION_TABLE).unwrap();
        conn.execute_batch(
            "CREATE TABLE disk_backing (
                backing_path TEXT NOT NULL,
                owner_kind TEXT NOT NULL,
                owner_id TEXT NOT NULL,
                owner_disk_path TEXT NOT NULL,
                PRIMARY KEY (backing_path, owner_disk_path)
            );
            INSERT INTO disk_backing VALUES ('/b', 'box', 'b1', '/disk');",
        )
        .unwrap();
        conn.execute_batch(
            "INSERT INTO schema_version (id, version, updated_at) VALUES (1, 12, '')",
        )
        .unwrap();

        AddDiskBackingState.run(&conn, Some(home.path())).unwrap();

        let (state, op_id): (String, Option<String>) = conn
            .query_row("SELECT state, op_id FROM disk_backing", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!(state, "committed");
        assert!(op_id.is_none());
    }
}
