use super::{Migration, db_err};
use boxlite_shared::errors::{BoxliteError, BoxliteResult};
use rusqlite::Connection;
use std::path::Path;

pub(super) struct RunnerAccessOrder;

impl Migration for RunnerAccessOrder {
    fn source_version(&self) -> i32 {
        12
    }
    fn target_version(&self) -> i32 {
        13
    }
    fn description(&self) -> &str {
        "Move immutable cache access tracking out of the runtime"
    }
    fn run(&self, conn: &Connection, _home: Option<&Path>) -> BoxliteResult<()> {
        let has_runtime_access_order: bool = db_err!(conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('immutable_artifact') WHERE name='last_used')",
            [],
            |row| row.get(0),
        ))?;
        if has_runtime_access_order {
            db_err!(conn.execute_batch(
                "DROP INDEX IF EXISTS idx_immutable_last_used;
                 ALTER TABLE immutable_artifact DROP COLUMN last_used;",
            ))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn immutable_cache_migration_preserves_versions_and_drops_access_order() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE immutable_artifact(version TEXT, last_used INTEGER);
            CREATE INDEX idx_immutable_last_used ON immutable_artifact(last_used);
            INSERT INTO immutable_artifact VALUES ('disk-v1', 7);",
        )
        .unwrap();
        for _ in 0..2 {
            RunnerAccessOrder.run(&db, None).unwrap();
        }
        assert_eq!(
            db.query_row("SELECT * FROM immutable_artifact", [], |row| {
                assert_eq!(row.as_ref().column_count(), 1);
                row.get::<_, String>(0)
            })
            .unwrap(),
            "disk-v1"
        );
    }
}
