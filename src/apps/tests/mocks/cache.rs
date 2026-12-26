//! Write a single mock pod's synthetic demand and actual heartbeat snapshots.
//! Only the deployment publisher owns the real ultra region directory.
use super::{Result, ensure, fleet::Host};
use cp_contracts::{
    config::PoolConfig,
    redis::{HashRecord, Key},
    samples,
};
use cp_valkey::{Effect, Valkey};
use redis::{Cmd, cmd};
use std::env;
use uuid::Uuid;

// Registration, snapshot and ledger share a slot. A new writer cannot
// overwrite an existing host even if the directory was empty on startup.
const PUBLISH: &str = r#"
if ARGV[1] == 'new' then
    for _, key in ipairs(KEYS) do
        if redis.call('EXISTS', key) ~= 0 then return 0 end
    end
elseif redis.call('HGET', KEYS[1], 'runner_process_id') ~= ARGV[1] then
    return 0
end
local pos = 2
for _, key in ipairs(KEYS) do
    local last = pos + tonumber(ARGV[pos])
    redis.call('HSET', key, unpack(ARGV, pos + 1, last))
    pos = last + 1
end
return 1
"#;

// Scope replacement to this API process. A foreign entry blocks the
// operation without removing any queue members.
const REPLACE_QUEUE: &str = r#"
if redis.call('ZCARD', KEYS[1]) > 256 then return 0 end
local old = redis.call('ZRANGE', KEYS[1], 0, -1)
for _, id in ipairs(old) do
    if string.sub(id, 1, #ARGV[1]) ~= ARGV[1] then return 0 end
end
if #old > 0 then redis.call('ZREM', KEYS[1], unpack(old)) end
for i = 3, #ARGV do redis.call('ZADD', KEYS[1], ARGV[2], ARGV[i]) end
redis.call('EXPIRE', KEYS[1], 120)
return 1
"#;

pub struct Cache {
    pub(super) conn: Valkey,
    pub(super) label: String,
    pod: String,
    pub(super) slice: String,
    org: String,
}
impl Cache {
    pub async fn connect(
        ultra: bool,
        pool: &PoolConfig,
        slice: String,
        recovering: bool,
    ) -> Result<Option<Self>> {
        let Some(url) = env::var_os("CP_VALKEY_URL") else {
            ensure(!ultra && !recovering)?;
            return Ok(None);
        };
        let raw = url.to_str().ok_or("invalid valkey url")?;
        let endpoint = url::Url::parse(raw)?;
        let label = if ultra {
            ensure(
                matches!(
                    endpoint.host_str(),
                    Some("envoy.ultra.internal" | "envoy.ultra.svc")
                ) && endpoint.port() == Some(6379)
                    && endpoint.scheme() == "redis",
            )?;
            "ultra".to_owned()
        } else {
            let ns = env::var("CP_MOCK_NAMESPACE")?;
            ensure(
                ns.starts_with("mock-")
                    && Uuid::parse_str(&ns[5..]).is_ok()
                    && matches!(endpoint.host_str(), Some("localhost" | "127.0.0.1"))
                    && endpoint.scheme() == "redis",
            )?;
            ns
        };
        let pod = env::var("POD_UID")?;
        ensure(!Uuid::parse_str(&pod)?.is_nil())?;
        let conn = Valkey::connect(raw, &Default::default()).await?;
        let mut keys = vec![Key::Queue(&slice, &pod)];
        if !recovering {
            keys.push(Key::Directory(&pool.regions[0].region_id));
        }
        if !ultra && !recovering {
            keys.push(Key::Regions);
        }
        for key in keys {
            let current = conn
                .pipeline(
                    vec![cmd("EXISTS").arg(key.name(&label)?).clone()],
                    Effect::Read,
                )
                .await?;
            ensure(redis::from_redis_value::<u64>(&current[0])? == 0)?;
        }
        let cache = Self {
            conn,
            label,
            pod,
            slice,
            org: Uuid::new_v4().to_string(),
        };
        if !ultra && !recovering {
            cache
                .send(vec![
                    cmd("HSET")
                        .arg(Key::Regions.name(&cache.label)?)
                        .arg(pool.fields()?)
                        .clone(),
                ])
                .await?;
        }
        Ok(Some(cache))
    }

    async fn send(&self, commands: Vec<Cmd>) -> Result<()> {
        for page in commands.chunks(128) {
            for result in self.conn.pipeline(page.to_vec(), Effect::Write).await? {
                result.extract_error()?;
            }
        }
        Ok(())
    }

    pub async fn snapshot(&self, h: &Host, prior: Option<&Host>) -> Result<()> {
        let id = &h.info.runner_id;
        let keys = [Key::Registration(id), Key::Snapshot(id), Key::Ledger(id)];
        let fields = [h.info.fields()?, h.snap.fields()?, h.ledger.fields()?];
        let names = keys
            .into_iter()
            .map(|k| k.name(&self.label))
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let mut args =
            vec![prior.map_or_else(|| "new".into(), |p| p.info.runner_process_id.clone())];
        for record in fields {
            args.push((record.len() * 2).to_string());
            for (k, v) in record {
                args.extend([k, v]);
            }
        }
        let keys = names.iter().map(String::as_str).collect::<Vec<_>>();
        let refs = args.iter().map(String::as_str).collect::<Vec<_>>();
        let reply = self.conn.eval(PUBLISH, &keys, &refs).await?;
        ensure(redis::from_redis_value::<u64>(&reply)? == 1)?;
        self.send(vec![
            cmd("SADD")
                .arg(Key::Directory(&h.info.region_id).name(&self.label)?)
                .arg(id)
                .clone(),
        ])
        .await
    }

    pub async fn demand(&self, region: &str, count: u32, now: u64) -> Result<()> {
        let key = |k: Key<'_>| k.name(&self.label);
        let queue = key(Key::Queue(&self.slice, &self.pod))?;
        let deadline = now + 120_000;
        let mut operations = Vec::new();
        let mut writes = vec![
            cmd("HSET")
                .arg(key(Key::Entitlements(&self.org))?)
                .arg("quota_version")
                .arg(1)
                .arg("org_limit")
                .arg(256)
                .arg("unlimited")
                .arg(0)
                .arg("expires_at_ms")
                .arg(deadline)
                .clone(),
            cmd("HSET")
                .arg(key(Key::Quota(&self.slice, &self.org))?)
                .arg("quota_version")
                .arg(1)
                .arg("granted")
                .arg(256)
                .arg("held")
                .arg(0)
                .arg("used")
                .arg(0)
                .clone(),
            cmd("HSET")
                .arg(key(Key::QueueLimit(&self.slice, &self.org))?)
                .arg("limit_version")
                .arg(1)
                .arg("queue_granted")
                .arg(256)
                .arg("queued_count")
                .arg(count)
                .clone(),
        ];
        for i in 0..count {
            let mut op = samples::queued(i, now);
            op.operation_id = format!("mock-{}-{i}", self.org);
            op.org_id = self.org.clone();
            op.slice_id = self.slice.clone();
            op.pod_uid = Some(self.pod.clone());
            op.allowed_regions = vec![region.into()];
            op.deadline_ms = Some(deadline);
            let target = key(Key::Operation(&self.slice, &op.operation_id))?;
            writes.push(cmd("HSET").arg(&target).arg(op.fields()?).clone());
            writes.push(cmd("PEXPIRE").arg(&target).arg(180_000).clone());
            operations.push(op.operation_id)
        }
        self.send(writes).await?;
        let mut args = vec![format!("mock-{}-", self.org), deadline.to_string()];
        args.extend(operations);
        let refs = args.iter().map(String::as_str).collect::<Vec<_>>();
        let reply = self.conn.eval(REPLACE_QUEUE, &[&queue], &refs).await?;
        ensure(redis::from_redis_value::<u64>(&reply)? == 1)
    }
}
