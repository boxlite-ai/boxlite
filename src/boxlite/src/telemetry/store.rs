//! Local-only storage. The runtime home lock gives each outbox one owner.
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, mpsc};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use uuid::Uuid;

use super::queue::{Backoff, Changes, Queue};
use crate::BoxID;

const DATABASE: &str = "telemetry.sqlite3";

// Box IDs belong only to this local index. Neither the in-memory event channel
// nor the persisted outbox contains an original resource identifier.
#[derive(Default)]
pub(super) struct References {
    ids: HashMap<String, Uuid>,
    changed: HashSet<String>,
}

impl References {
    pub fn get(&mut self, id: &BoxID) -> Uuid {
        *self.ids.entry(id.to_string()).or_insert_with(|| {
            self.changed.insert(id.to_string());
            Uuid::new_v4()
        })
    }

    pub fn remove(&mut self, id: &BoxID) -> Option<Uuid> {
        let previous = self.ids.remove(id.as_str())?;
        self.changed.insert(id.to_string());
        Some(previous)
    }

    fn changes(&mut self) -> Vec<(String, Option<Uuid>)> {
        self.changed
            .drain()
            .map(|id| {
                let value = self.ids.get(&id).copied();
                (id, value)
            })
            .collect()
    }
}

#[derive(Default)]
pub(super) struct Stored {
    pub installation: Option<Uuid>,
    pub refs: References,
    pub queue: Queue,
}

pub(super) fn load(home: &Path) -> anyhow::Result<Stored> {
    let path = home.join(DATABASE);
    if !path.try_exists()? {
        return Ok(Stored::default());
    }
    // A process can hit its deadline during a write. Let SQLite recover the
    // journal before reading the installation and its retry deadline.
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    db.busy_timeout(Duration::ZERO)?;
    let mut stored = Stored::default();
    if let Some((id, until_ms, failures)) = db
        .query_row(
            "SELECT installation, until_ms, failures FROM settings WHERE id = 1",
            [],
            |row| Ok((row.get::<_, String>(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?
    {
        stored.installation = Some(Uuid::parse_str(&id)?);
        stored.queue.backoff = Backoff { until_ms, failures };
    }
    let mut refs = db.prepare("SELECT box_id, ref FROM box_refs")?;
    let mut rows = refs.query([])?;
    while let Some(row) = rows.next()? {
        stored
            .refs
            .ids
            .insert(row.get(0)?, Uuid::parse_str(row.get_ref(1)?.as_str()?)?);
    }
    let mut events = db.prepare("SELECT entry FROM outbox ORDER BY rowid")?;
    let mut rows = events.query([])?;
    while let Some(row) = rows.next()? {
        stored
            .queue
            .ready
            .push_back(serde_json::from_str(row.get_ref(0)?.as_str()?)?);
    }
    Ok(stored)
}

fn open(path: &Path) -> rusqlite::Result<Connection> {
    let db = Connection::open(path)?;
    db.busy_timeout(Duration::ZERO)?;
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS settings (
             id INTEGER PRIMARY KEY, installation TEXT NOT NULL,
             until_ms INTEGER NOT NULL DEFAULT 0, failures INTEGER NOT NULL DEFAULT 0);
         CREATE TABLE IF NOT EXISTS box_refs (box_id TEXT PRIMARY KEY, ref TEXT NOT NULL);
         CREATE TABLE IF NOT EXISTS outbox (id TEXT PRIMARY KEY, entry TEXT NOT NULL);",
    )?;
    Ok(db)
}

fn commit(
    db: &mut Connection,
    batches: Vec<Changes>,
    refs: &Mutex<References>,
) -> anyhow::Result<()> {
    // Release the index lock before any SQL. Box operations use the same lock.
    let references = refs.lock().changes();
    let tx = db.transaction()?;
    for (id, value) in references {
        if let Some(value) = value {
            tx.execute(
                "INSERT OR REPLACE INTO box_refs VALUES (?1, ?2)",
                params![id, value.to_string()],
            )?;
        } else {
            tx.execute("DELETE FROM box_refs WHERE box_id = ?1", [id])?;
        }
    }
    for batch in batches {
        if let Some(item) = batch.insert.first() {
            tx.execute(
                "INSERT OR IGNORE INTO settings (id, installation) VALUES (1, ?1)",
                [item.context.installation_id.to_string()],
            )?;
        }
        for entry in batch.insert {
            tx.prepare_cached("INSERT INTO outbox VALUES (?1, ?2)")?
                .execute(params![
                    entry.id().to_string(),
                    serde_json::to_string(&entry)?
                ])?;
        }
        // Updating attempts must never recreate an entry whose insert failed.
        for entry in batch.update {
            tx.prepare_cached("UPDATE outbox SET entry = ?2 WHERE id = ?1")?
                .execute(params![
                    entry.id().to_string(),
                    serde_json::to_string(&entry)?
                ])?;
        }
        for id in batch.delete {
            tx.prepare_cached("DELETE FROM outbox WHERE id = ?1")?
                .execute([id.to_string()])?;
        }
        if let Some(pause) = batch.backoff {
            tx.execute(
                "UPDATE settings SET until_ms = ?1, failures = ?2 WHERE id = 1",
                params![pause.until_ms, pause.failures],
            )?;
        }
    }
    tx.commit()?;
    Ok(())
}

// FIFO ordering also covers an HTTP response arriving before the INSERT commits.
pub(super) fn write_loop(
    home: PathBuf,
    input: mpsc::Receiver<Changes>,
    refs: Arc<Mutex<References>>,
    deadline: Arc<OnceLock<Instant>>,
) {
    let mut connection = None;
    while let Ok(first) = input.recv() {
        if deadline.get().is_some_and(|end| Instant::now() >= *end) {
            break;
        }
        let mut batches = vec![first];
        batches.extend(input.try_iter().take(super::CHANNEL_SIZE));
        if connection.is_none() {
            connection = open(&home.join(DATABASE)).ok();
        }
        if !connection
            .as_mut()
            .is_some_and(|db| commit(db, batches, &refs).is_ok())
        {
            tracing::debug!("Telemetry write failed");
        }
    }
}
