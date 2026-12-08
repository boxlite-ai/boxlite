use std::path::Path;

use boxlite_shared::errors::{BoxliteError, BoxliteResult};
use rusqlite::Connection;

use super::{Migration, db_err};
use crate::db::schema;

pub(super) struct ImmutableArtifacts;

impl Migration for ImmutableArtifacts {
    fn source_version(&self) -> i32 {
        10
    }
    fn target_version(&self) -> i32 {
        11
    }
    fn description(&self) -> &str {
        "Record immutable artifact manifests and Box parent dependencies"
    }
    fn run(&self, conn: &Connection, _home: Option<&Path>) -> BoxliteResult<()> {
        db_err!(conn.execute_batch(schema::IMMUTABLE_CACHE))
    }
}
