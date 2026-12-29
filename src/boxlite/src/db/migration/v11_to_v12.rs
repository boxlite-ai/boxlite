//! Migration v11 → v12: persist QCOW2 backing dependencies.

use std::path::Path;

use rusqlite::Connection;

use boxlite_shared::errors::{BoxliteError, BoxliteResult};

use super::{Migration, db_err};

pub(crate) struct AddBackingDependencies;

impl Migration for AddBackingDependencies {
    fn source_version(&self) -> i32 {
        11
    }

    fn target_version(&self) -> i32 {
        12
    }

    fn description(&self) -> &str {
        "Add the persistent QCOW2 backing dependency index"
    }

    fn run(&self, conn: &Connection, _home_dir: Option<&Path>) -> BoxliteResult<()> {
        db_err!(conn.execute_batch(crate::db::schema::BACKING_DEPENDENCY_TABLE))?;
        db_err!(conn.execute(
            "UPDATE backing_dependency_state SET initialized = 0 WHERE id = 1",
            [],
        ))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migration_leaves_dependency_index_uninitialized_for_legacy_backfill() {
        let conn = Connection::open_in_memory().unwrap();
        AddBackingDependencies.run(&conn, None).unwrap();

        let initialized: bool = conn
            .query_row(
                "SELECT initialized FROM backing_dependency_state WHERE id = 1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(!initialized);
    }
}
