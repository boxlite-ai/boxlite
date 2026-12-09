use super::{Migration, db_err};
use crate::db::schema;
use boxlite_shared::errors::{BoxliteError, BoxliteResult};
use rusqlite::Connection;
use std::path::Path;

pub(super) struct ObjectVersions;

impl Migration for ObjectVersions {
    fn source_version(&self) -> i32 {
        13
    }
    fn target_version(&self) -> i32 {
        14
    }
    fn description(&self) -> &str {
        "Store opaque immutable object versions"
    }

    fn run(&self, conn: &Connection, _home: Option<&Path>) -> BoxliteResult<()> {
        let txn = db_err!(conn.unchecked_transaction())?;
        let numeric: bool = db_err!(txn.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('immutable_cold_member') WHERE name='generation')",
            [], |row| row.get(0),
        ))?;
        if numeric {
            db_err!(txn.execute_batch(
                "ALTER TABLE immutable_cold_member RENAME TO cold_member_v13;
                 ALTER TABLE immutable_checkpoint_source RENAME TO checkpoint_source_v13;"
            ))?;
            db_err!(txn.execute_batch(schema::IMMUTABLE_COLD_MEMBERS))?;
            db_err!(txn.execute_batch(
                "INSERT INTO immutable_cold_member(scope,content,uri,object_version,archive_sha)
                 SELECT scope,content,uri,CAST(generation AS TEXT),archive_sha FROM cold_member_v13;
                 INSERT INTO immutable_checkpoint_source(scope,version,object_version,archive_sha)
                 SELECT scope,version,CAST(generation AS TEXT),archive_sha FROM checkpoint_source_v13;
                 DROP TABLE cold_member_v13;
                 DROP TABLE checkpoint_source_v13;"
            ))?;
        }
        db_err!(txn.commit())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn immutable_cache_migration_preserves_pinned_versions_and_opaque_ids() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE immutable_artifact(scope TEXT,version TEXT,PRIMARY KEY(scope,version));
            INSERT INTO immutable_artifact VALUES ('capture','v1');
            CREATE TABLE immutable_cold_member(scope,content,uri,generation INTEGER,archive_sha);
            INSERT INTO immutable_cold_member VALUES ('image','digest','gs://b/i',9007199254740993,NULL);
            CREATE TABLE immutable_checkpoint_source(scope,version,generation INTEGER,archive_sha);
            INSERT INTO immutable_checkpoint_source VALUES ('capture','v1',41,'sha');").unwrap();
        ObjectVersions.run(&db, None).unwrap();
        ObjectVersions.run(&db, None).unwrap();
        let id: String = db
            .query_row(
                "SELECT object_version FROM immutable_cold_member",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(id, "9007199254740993");
        let id: String = db
            .query_row(
                "SELECT object_version FROM immutable_checkpoint_source",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(id, "41");
        db.execute(
            "INSERT INTO immutable_cold_member VALUES ('s','c','s3://b/i','0001',NULL)",
            [],
        )
        .unwrap();
        let id: String = db
            .query_row(
                "SELECT object_version FROM immutable_cold_member WHERE scope='s'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(id, "0001");
    }
}
