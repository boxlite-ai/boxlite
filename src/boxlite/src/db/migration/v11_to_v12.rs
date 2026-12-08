use std::path::Path;

use boxlite_shared::errors::{BoxliteError, BoxliteResult};
use rusqlite::Connection;

use super::{Migration, db_err};
use crate::db::schema;

pub(super) struct ColdMembers;

impl Migration for ColdMembers {
    fn source_version(&self) -> i32 {
        11
    }
    fn target_version(&self) -> i32 {
        12
    }
    fn description(&self) -> &str {
        "Record protected generations for cold cache members"
    }
    fn run(&self, conn: &Connection, _home: Option<&Path>) -> BoxliteResult<()> {
        db_err!(conn.execute_batch(schema::IMMUTABLE_COLD_MEMBERS))
    }
}
