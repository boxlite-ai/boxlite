//! Persistence boundaries. Keys are built by the contracts crate, including
//! explicit hash tags for the host and operation scripts.
pub(crate) mod accounts;
pub(crate) mod capacity;
pub(crate) mod catalog;
mod create_batch;
mod flights;
mod inventory;
pub(crate) mod lifecycle;
pub(crate) mod operation;
pub(crate) mod quota;
pub(crate) mod replay;
pub(crate) mod runner;
pub(crate) mod usage;

use crate::{INVALID, ResultOf, UNAVAILABLE, UNKNOWN};

use cp_contracts::redis::Key;
use cp_valkey::{Effect, Valkey};
use redis::{Cmd, FromRedisValue};
use std::sync::Arc;

const CHECK_LEASE_MS: u64 = 1500;

fn projection(key: String, names: &[&str]) -> Cmd {
    redis::cmd("HMGET").arg(key).arg(names).clone()
}

fn fields(value: redis::Value, names: &[&str]) -> Option<cp_contracts::redis::Fields> {
    let values = Vec::<Option<String>>::from_owned_redis_value(value).ok()?;
    (names.len() == values.len()).then(|| {
        names
            .iter()
            .zip(values)
            .filter_map(|(name, v)| Some((name.to_string(), v?)))
            .collect()
    })
}

#[derive(Clone)]
pub(crate) struct Cache {
    db: Arc<Valkey>,
    batches: Arc<create_batch::Batches>,
    credentials: Arc<std::sync::Mutex<accounts::LocalCredentials>>,
    invalidations: tokio_util::task::TaskTracker,
    pub env: String,
    pub region: String,
    pub epoch: u64,
}

impl Cache {
    pub fn new(db: Arc<Valkey>, env: String, region: String, epoch: u64) -> ResultOf<Self> {
        Key::Directory(&region).name(&env).map_err(|_| INVALID)?;
        Ok(Self {
            db,
            batches: Default::default(),
            credentials: Default::default(),
            invalidations: tokio_util::task::TaskTracker::new(),
            env,
            region,
            epoch,
        })
    }

    fn key(&self, key: Key<'_>) -> ResultOf<String> {
        key.name(&self.env).map_err(|_| INVALID)
    }

    async fn read<T: FromRedisValue>(&self, cmd: &mut Cmd) -> ResultOf<T> {
        self.batch(vec![cmd.clone()])
            .await?
            .pop()
            .ok_or(UNAVAILABLE)
    }

    async fn batch<T: FromRedisValue>(&self, cmds: Vec<Cmd>) -> ResultOf<Vec<T>> {
        let values = self
            .db
            .pipeline(cmds, Effect::Read)
            .await
            .map_err(|_| UNAVAILABLE)?;
        values
            .into_iter()
            .map(|v| T::from_owned_redis_value(v).map_err(|_| UNAVAILABLE))
            .collect()
    }

    /// Share the same bounded rescheduling rule for operation and exit checks.
    /// Negative scores count active Creates. Only nonnegative scores are due.
    async fn due(&self, key: &str, limit: usize) -> ResultOf<Vec<String>> {
        let now = crate::now();
        self.eval(
            "local ids=redis.call('zrangebyscore',KEYS[1],0,ARGV[1],'LIMIT',0,ARGV[3])
             for _,id in ipairs(ids) do redis.call('zadd',KEYS[1],ARGV[2],id) end
             return ids",
            &[key.into()],
            &[
                &now.to_string(),
                &(now + CHECK_LEASE_MS).to_string(),
                &limit.min(32).to_string(),
            ],
        )
        .await
    }

    async fn eval<T: FromRedisValue>(
        &self,
        script: &str,
        keys: &[String],
        args: &[&str],
    ) -> ResultOf<T> {
        let keys: Vec<_> = keys.iter().map(String::as_str).collect();
        let value = self.db.eval(script, &keys, args).await.map_err(|e| {
            tracing::warn!(error = %e, "scheduler script outcome unknown");
            UNKNOWN
        })?;
        T::from_owned_redis_value(value).map_err(|_| UNKNOWN)
    }
}
