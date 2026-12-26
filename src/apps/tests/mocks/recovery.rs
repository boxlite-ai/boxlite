//! Recreate-only mock API recovery. A missing or conflicting checkpoint is
//! never permission to take over an existing Runner or release a stop.
use super::{Api, Cache, Fleet, Result, ensure};
use cp_contracts::{config::PoolConfig, redis::Key};
use cp_valkey::Effect;
use redis::{cmd, from_redis_value};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::env;
use uuid::Uuid;

const SAVE: &str = r#"
local old = redis.call('GET', KEYS[1])
if (old or '') ~= ARGV[1] then return 0 end
redis.call('SET', KEYS[1], ARGV[2])
return 1
"#;

pub(super) struct Checkpoint {
    id: Uuid,
    previous: String,
}

#[derive(Serialize, Deserialize)]
struct State {
    generation: String,
    revision: String,
    pool: PoolConfig,
    project: String,
    region: String,
    fleet: Fleet,
    receipts: BTreeMap<String, (Value, Value)>,
    queued: u32,
    deadline: u64,
}

impl Checkpoint {
    pub fn configured() -> Result<Option<Self>> {
        let Some(raw) = env::var_os("CP_MOCK_RECOVERY_ID") else {
            return Ok(None);
        };
        let id = Uuid::parse_str(raw.to_str().ok_or("invalid recovery identifier")?)?;
        ensure(!id.is_nil())?;
        Ok(Some(Self {
            id,
            previous: String::new(),
        }))
    }

    fn key(&self, cache: &Cache) -> String {
        format!("bl:v1:{}:mock:recovery:{}", cache.label, self.id)
    }
}

impl Api {
    pub(super) async fn restore(&mut self) -> Result<()> {
        let Some(journal) = &mut self.checkpoint else {
            return Ok(());
        };
        let cache = self.cache.as_ref().ok_or("missing mock storage")?;
        let directory = Key::Directory(&self.region).name(&cache.label)?;
        let replies = cache
            .conn
            .pipeline(
                vec![
                    cmd("GET").arg(journal.key(cache)).clone(),
                    cmd("SMEMBERS").arg(directory).clone(),
                ],
                Effect::Read,
            )
            .await?;
        let ids: BTreeSet<String> = from_redis_value(&replies[1])?;
        if let Some(raw) = from_redis_value::<Option<String>>(&replies[0])? {
            let state: State = serde_json::from_str(&raw)?;
            ensure(
                state.generation == journal.id.to_string()
                    && !Uuid::parse_str(&state.revision)?.is_nil()
                    && state.project == self.project
                    && state.region == self.region
                    && state.fleet.len() <= 4
                    && ids.len() == state.fleet.len(),
            )?;
            self.pool.accept_after(&state.pool)?;
            for (id, h) in &state.fleet {
                let r = &h.info;
                r.check_identity(&self.project, &self.region)?;
                ensure(
                    ids.contains(&r.runner_id)
                        && r.runner_id == format!("mock-{id}")
                        && r.vm_instance_id == *id
                        && self.digests.contains(&r.binary_digest)
                        && r.draining == h.owner.is_some()
                        && h.owner.as_ref().is_none_or(|owner| {
                            ["release:", "drain:"].iter().any(|prefix| {
                                owner
                                    .strip_prefix(prefix)
                                    .is_some_and(|v| !v.trim().is_empty())
                            })
                        }),
                )?;
                let reg = Key::Registration(&r.runner_id).name(&cache.label)?;
                let values = cache
                    .conn
                    .pipeline(
                        vec![
                            cmd("HMGET")
                                .arg(reg)
                                .arg(&[
                                    "vm_instance_id",
                                    "runner_process_id",
                                    "boot_seq",
                                    "control_rev",
                                    "draining",
                                    "binary_digest",
                                    "data_disk_ref",
                                    "zone",
                                ])
                                .clone(),
                        ],
                        Effect::Read,
                    )
                    .await?;
                let (vm, process, boot, rev, stopped, digest, disk, zone): (
                    String,
                    String,
                    u64,
                    u64,
                    u8,
                    String,
                    String,
                    String,
                ) = from_redis_value(&values[0])?;
                // A control command can be committed one heartbeat ahead of
                // the published hash. A newer hash must never be rolled back.
                ensure(
                    vm == *id
                        && process == r.runner_process_id
                        && boot == r.boot_seq
                        && disk == r.data_disk_ref
                        && digest == r.binary_digest
                        && zone == r.zone
                        && (rev == r.control_rev && stopped == u8::from(r.draining)
                            || rev.checked_add(1) == Some(r.control_rev)
                                && stopped == u8::from(!r.draining)
                                && (r.draining || h.last_resume.is_some())),
                )?;
            }
            self.fleet = state.fleet;
            for host in self.fleet.values_mut() {
                // Old samples cannot satisfy a probe until the same process
                // (or a verified successor) reports again.
                host.snap.heartbeat_valid_until_ms = 0;
                host.snap.snapshot_valid_until_ms = 0;
            }
            self.receipts = state.receipts;
            self.queued = state.queued;
            self.deadline = state.deadline;
            journal.previous = raw;
        } else {
            ensure(ids.is_empty())?;
        }
        self.save().await
    }

    async fn save(&mut self) -> Result<()> {
        let Some(journal) = &mut self.checkpoint else {
            return Ok(());
        };
        let cache = self.cache.as_ref().ok_or("missing mock storage")?;
        let next = serde_json::to_string(&State {
            generation: journal.id.to_string(),
            revision: Uuid::new_v4().to_string(),
            pool: self.pool.clone(),
            project: self.project.clone(),
            region: self.region.clone(),
            fleet: self.fleet.clone(),
            receipts: self.receipts.clone(),
            queued: self.queued,
            deadline: self.deadline,
        })?;
        ensure(next.len() <= 1024 * 1024)?;
        let result = cache
            .conn
            .eval(SAVE, &[&journal.key(cache)], &[&journal.previous, &next])
            .await?;
        ensure(from_redis_value::<u64>(&result)? == 1)?;
        journal.previous = next;
        Ok(())
    }

    pub(super) async fn checked_post(&mut self, path: &str, value: Value) -> Result<Value> {
        let result = self.post(path, value).await?;
        if self.checkpoint.is_some() {
            // Cancellation or a lost acknowledgment leaves this writer fenced.
            self.blocked = true;
            self.save().await?;
            self.blocked = false;
        }
        Ok(result)
    }
}
