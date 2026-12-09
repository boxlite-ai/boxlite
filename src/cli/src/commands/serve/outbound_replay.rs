//! Durable replay reservations for the public outbound PUT.
use boxlite::runtime::options::OutboundNetworkConfig;
use rusqlite::{Connection, OptionalExtension, params};
use std::{
    collections::HashSet,
    path::Path,
    sync::{Arc, Mutex},
};
use uuid::Uuid;

const RETENTION_SECONDS: i64 = 24 * 60 * 60;

pub(super) struct ReplayStore {
    connection: Mutex<Connection>,
    active: Mutex<HashSet<String>>,
}

pub(super) enum Claim {
    Reserved(Permit),
    Completed(OutboundNetworkConfig),
    Mismatch,
    InProgress,
    Unknown,
}

pub(super) struct Permit {
    store: Arc<ReplayStore>,
    key: String,
    owner: String,
}

impl ReplayStore {
    pub(super) fn open(path: &Path) -> anyhow::Result<Self> {
        let connection = Connection::open(path)?;
        connection.execute_batch(
            "CREATE TABLE IF NOT EXISTS outbound_replay (
                key TEXT PRIMARY KEY,
                fingerprint BLOB NOT NULL,
                owner TEXT NOT NULL,
                expires_at INTEGER NOT NULL,
                policy TEXT,
                retryable INTEGER NOT NULL DEFAULT 0
             );
             CREATE INDEX IF NOT EXISTS outbound_replay_expiry
             ON outbound_replay(expires_at);",
        )?;
        Ok(Self {
            connection: Mutex::new(connection),
            active: Mutex::new(HashSet::new()),
        })
    }

    pub(super) async fn claim(
        self: Arc<Self>,
        key: String,
        fingerprint: Vec<u8>,
    ) -> anyhow::Result<Claim> {
        tokio::task::spawn_blocking(move || {
            self.claim_at(key, &fingerprint, chrono::Utc::now().timestamp())
        })
        .await?
    }

    fn claim_at(
        self: &Arc<Self>,
        key: String,
        fingerprint: &[u8],
        now: i64,
    ) -> anyhow::Result<Claim> {
        let mut connection = self.connection.lock().unwrap_or_else(|e| e.into_inner());
        let transaction = connection.transaction()?;
        let mut active = self.active.lock().unwrap_or_else(|e| e.into_inner());
        let existing = transaction
            .query_row(
                "SELECT fingerprint, owner, expires_at, policy, retryable
                 FROM outbound_replay WHERE key = ?1",
                [&key],
                |row| {
                    Ok((
                        row.get::<_, Vec<u8>>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, bool>(4)?,
                    ))
                },
            )
            .optional()?;
        let mut expires_at = now + RETENTION_SECONDS;
        if let Some((saved, owner, expiry, policy, retryable)) = existing {
            let in_progress = active.contains(&owner);
            if in_progress || expiry > now {
                if saved != fingerprint {
                    return Ok(Claim::Mismatch);
                } else if let Some(policy) = policy {
                    return Ok(Claim::Completed(serde_json::from_str(&policy)?));
                } else if in_progress {
                    return Ok(Claim::InProgress);
                } else if !retryable {
                    return Ok(Claim::Unknown);
                }
                expires_at = expiry;
            }
        }

        // Ignore expired generations still executing. Pruning is bounded per write.
        let expired = {
            let mut query = transaction.prepare(
                "SELECT key, owner FROM outbound_replay WHERE expires_at <= ?1
                 ORDER BY expires_at LIMIT 128",
            )?;
            query
                .query_map([now], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        for (expired_key, owner) in expired {
            if !active.contains(&owner) {
                transaction.execute(
                    "DELETE FROM outbound_replay WHERE key = ?1 AND owner = ?2",
                    params![expired_key, owner],
                )?;
            }
        }
        let owner = Uuid::new_v4().to_string();
        transaction.execute(
            "INSERT OR REPLACE INTO outbound_replay (key, fingerprint, owner, expires_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![key, fingerprint, owner, expires_at],
        )?;
        transaction.commit()?;
        active.insert(owner.clone());
        Ok(Claim::Reserved(Permit {
            store: Arc::clone(self),
            key,
            owner,
        }))
    }
}

impl Permit {
    pub(super) async fn finish(self, policy: Option<OutboundNetworkConfig>) -> anyhow::Result<()> {
        tokio::task::spawn_blocking(move || {
            let retryable = policy.is_none();
            let policy = policy.as_ref().map(serde_json::to_string).transpose()?;
            self.store
                .connection
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .execute(
                    "UPDATE outbound_replay SET policy = ?1, retryable = ?2
                     WHERE key = ?3 AND owner = ?4",
                    params![policy, retryable, self.key, self.owner],
                )?;
            Ok(())
        })
        .await?
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        // A cancelled or ambiguous dispatch retains its SQLite reservation. A following
        // request sees Unknown unless the matching completion was persisted.
        self.store
            .active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.owner);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn outbound_replay_keeps_active_owner_at_expiry_and_fences_stale_completion() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("replay.db");
        let store = Arc::new(ReplayStore::open(&path).unwrap());
        let Claim::Reserved(first) = store.claim_at("key".into(), b"first", 0).unwrap() else {
            panic!("expected first reservation");
        };
        assert!(matches!(
            store
                .claim_at("key".into(), b"first", RETENTION_SECONDS)
                .unwrap(),
            Claim::InProgress
        ));
        // A separate process has no live owners from the former Serve instance.
        let restarted = Arc::new(ReplayStore::open(&path).unwrap());
        let Claim::Reserved(next) = restarted
            .claim_at("key".into(), b"next", RETENTION_SECONDS)
            .unwrap()
        else {
            panic!("expected new generation");
        };
        first
            .finish(Some(OutboundNetworkConfig::default()))
            .await
            .unwrap();
        assert!(matches!(
            restarted
                .claim_at("key".into(), b"next", RETENTION_SECONDS)
                .unwrap(),
            Claim::InProgress
        ));
        drop(next);
        assert!(matches!(
            restarted
                .claim_at("key".into(), b"next", RETENTION_SECONDS)
                .unwrap(),
            Claim::Unknown
        ));
    }
}
