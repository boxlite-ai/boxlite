//! Fixed-key load on a dedicated loopback Envoy forwarding endpoint.
#[path = "support/load.rs"]
mod load;
use cp_contracts::{
    redis::{Fields, HashRecord, Key},
    runner::RunnerLedger,
    samples::{self, State},
    scheduling::ResourceReservation,
};
use cp_valkey::{Config, Effect, Error, Valkey};
use futures::future::{join_all, try_join_all};
use load::{Check, Schedule};
use redis::{Value, cmd, from_redis_value};
use serde_json::json;
use std::{env, process::ExitCode, sync::Arc, time::Duration};
use uuid::Uuid;

const POOLS: usize = 10;
const HOSTS: usize = 67;
const ENDPOINT: &str = "redis://127.0.0.1:6379";

const CLAIM: &str = concat!(
    include_str!("../../api/src/backend/core.lua"),
    r#"
for _,k in ipairs(KEYS) do if redis.call('EXISTS',k) ~= 0 then return 0 end end
for j,k in ipairs(KEYS) do
    redis.call('HSET',k,'_probe',ARGV[1])
    redis.call('EXPIRE',k,600)
    if j<=3 then write(k,cjson.decode(ARGV[j+1])) end
end
redis.call('HSET',KEYS[3],'_count','0','_sum','0')
return 1
"#
);

const CLEAN: &str = r#"
for _,k in ipairs(KEYS) do
    if redis.call('TYPE',k).ok=='hash' and redis.call('HGET',k,'_probe')==ARGV[1] then
        redis.call('DEL',k)
    end
end
for _,k in ipairs(KEYS) do if redis.call('EXISTS',k)~=0 then return 0 end end
return 1
"#;

// Real reservation checks and writes. This benchmark recycles one hold per
// host by compensating inside the same script, without exercising Runner RPC.
const RESERVE: &str = concat!(
    include_str!("../../api/src/backend/core.lua"),
    "\nlocal function reserve()\n",
    include_str!("../../api/src/backend/host.lua"),
    r#"
end
for _,k in ipairs(KEYS) do
    if redis.call('HGET',k,'_probe')~=ARGV[5] then return -1 end
end
if reserve()~='ok' then return -2 end
local l,h=KEYS[3],KEYS[4]
if redis.call('HGET',h,'state')~='held' then return -3 end
for _,d in ipairs(dims) do
    local n=uint(redis.call('HGET',h,'req_'..d))
    local estimate=uint(redis.call('HGET',h,'startup_estimate_'..d))
    if redis.call('HINCRBY',l,'held_'..d,-n)~=0 then return -4 end
    if redis.call('HINCRBY',l,'held_estimate_'..d,-estimate)~=0 then return -5 end
end
redis.call('HDEL',h,'state')
redis.call('HINCRBY',l,'revision',1)
redis.call('HINCRBY',l,'_count',1)
redis.call('HINCRBY',l,'_sum',ARGV[6])
return 1
"#
);

struct Host {
    id: String,
    keys: [String; 4],
    fields: [String; 3],
    template: String,
    baseline: RunnerLedger,
}

impl Host {
    fn new(owner: &str) -> Check<Self> {
        let id = Uuid::new_v4().to_string();
        let prefix = format!("load-{owner}");
        let keys = [
            Key::Registration(&id).name(&prefix)?,
            Key::Snapshot(&id).name(&prefix)?,
            Key::Ledger(&id).name(&prefix)?,
            Key::Hold(&id, "scratch", 1).name(&prefix)?,
        ];
        let (mut i, mut s, mut l) = samples::host(1000, State::Ready);
        i.runner_id = id.clone();
        s.runner_id = id.clone();
        l.runner_id = id.clone();
        let fields = [
            json!(i.fields()?).to_string(),
            json!(s.fields()?).to_string(),
            json!(l.fields()?).to_string(),
        ];
        let h = ResourceReservation {
            org_id: owner.into(),
            operation_id: "@N@".into(),
            box_id: "@N@".into(),
            hold_id: "@N@".into(),
            attempt_no: 1,
            region_id: i.region_id,
            runner_id: id.clone(),
            host_epoch: 1,
            ledger_epoch: 1,
            stream_epoch: 1,
            policy_version: 1,
            accepted_seq: None,
            requested: samples::unit(),
            startup_estimate: samples::unit(),
            state: "held".into(),
        };
        Ok(Self {
            id,
            keys,
            fields,
            template: json!(h.fields()?).to_string(),
            baseline: l,
        })
    }
    fn names(&self) -> [&str; 4] {
        self.keys.each_ref().map(String::as_str)
    }
    async fn seed(&self, pool: &Valkey, owner: &str) -> bool {
        let [a, b, c] = self.fields.each_ref().map(String::as_str);
        matches!(
            pool.eval(CLAIM, &self.names(), &[owner, a, b, c]).await,
            Ok(Value::Int(1))
        )
    }
    async fn clean(&self, pool: &Valkey, owner: &str) -> bool {
        for _ in 0..2 {
            if matches!(
                pool.eval(CLEAN, &self.names(), &[owner]).await,
                Ok(Value::Int(1))
            ) {
                return true;
            }
        }
        false
    }
    async fn verify(
        &self,
        pool: &Valkey,
        owner: &str,
        lua: bool,
        expected: (u64, u64),
    ) -> Check<(u64, bool)> {
        let [_, _, ledger, hold] = self.names();
        let replies = pool
            .pipeline(
                vec![
                    cmd("HGETALL").arg(ledger).clone(),
                    cmd("HEXISTS").arg(hold).arg("state").clone(),
                ],
                Effect::Read,
            )
            .await
            .map_err(|_| "readback")?;
        let [row, state] = replies.as_slice() else {
            return Err("readback size");
        };
        let fields: Fields = from_redis_value(row).map_err(|_| "ledger shape")?;
        let read = |key: &str| {
            fields
                .get(key)
                .and_then(|n| n.parse::<u64>().ok())
                .ok_or("counter missing")
        };
        let observed = (read("_count")?, read("_sum")?);
        let mut baseline = self.baseline.clone();
        if lua {
            baseline.revision += 2 * expected.0;
        }
        let matched = observed == expected
            && fields.get("_probe").is_some_and(|s| s == owner)
            && RunnerLedger::read(&fields)? == baseline
            && *state == Value::Int(0);
        Ok((observed.0, matched))
    }
}

struct Lane {
    pool: Valkey,
    owner: String,
    hosts: Arc<Vec<Host>>,
    lua: bool,
}

impl Lane {
    async fn request(&self, index: u64) -> Check {
        let host = &self.hosts[index as usize % HOSTS];
        let keys = host.names();
        if self.lua {
            let encoded = host.template.replace("@N@", &format!("{index:012}"));
            let seq = (index + 1).to_string();
            let result = self
                .pool
                .eval(
                    RESERVE,
                    &keys,
                    &[&encoded, "1", "1000", r#"["isolation"]"#, &self.owner, &seq],
                )
                .await
                .map_err(classify)?;
            return if result == Value::Int(1) {
                Ok(())
            } else {
                Err("reservation_rejected")
            };
        }
        let [reg, snap, ledger, _] = keys;
        let replies = self
            .pool
            .pipeline(
                vec![
                    cmd("HGET").arg(reg).arg("runner_id").clone(),
                    cmd("HGET").arg(snap).arg("snapshot_seq").clone(),
                    cmd("HGET").arg(ledger).arg("policy_version").clone(),
                    cmd("HINCRBY").arg(ledger).arg("_count").arg(1).clone(),
                    cmd("HINCRBY")
                        .arg(ledger)
                        .arg("_sum")
                        .arg(index + 1)
                        .clone(),
                ],
                Effect::Write,
            )
            .await
            .map_err(classify)?;
        match replies.as_slice() {
            [id, seq, policy, Value::Int(n), Value::Int(sum)]
                if from_redis_value::<String>(id).is_ok_and(|s| s == host.id)
                    && from_redis_value::<u64>(seq).ok() == Some(1)
                    && from_redis_value::<u64>(policy).ok() == Some(1)
                    && *n > 0
                    && *sum > 0 =>
            {
                Ok(())
            }
            _ => Err("pipeline_partial_or_invalid"),
        }
    }
}

fn classify(err: Error) -> &'static str {
    match err {
        Error::Busy => "pool_busy",
        Error::UnknownWrite(_) => "unknown_write",
        Error::Closed => "pool_closed",
        _ => "other_pool_error",
    }
}

async fn run() -> Check<serde_json::Value> {
    if env::var("CP_VALKEY_URL").as_deref() != Ok(ENDPOINT) {
        return Err("expected dedicated loopback Envoy endpoint");
    }
    let mode = match env::var("CACHE_MODE") {
        Ok(mode) => mode,
        Err(env::VarError::NotPresent) => "lua".into(),
        _ => return Err("invalid CACHE_MODE"),
    };
    let lua = match mode.as_str() {
        "lua" => true,
        "pipeline" => false,
        _ => return Err("expected CACHE_MODE=lua or pipeline"),
    };
    let schedule = Schedule::from_env("CACHE_SECONDS")?;
    let owner = Uuid::new_v4().to_string();
    let hosts = Arc::new(
        (0..HOSTS)
            .map(|_| Host::new(&owner))
            .collect::<Check<Vec<_>>>()?,
    );
    let config = Config {
        connections: 4,
        pipelines_per_connection: 32,
        acquire_timeout: Duration::from_secs(1),
        connect_timeout: Duration::from_secs(10),
        response_timeout: Duration::from_secs(10),
        ..Default::default()
    };
    let pools = try_join_all((0..POOLS).map(|_| Valkey::connect(ENDPOINT, &config)))
        .await
        .map_err(|_| "connect pools")?;
    let lanes = pools
        .into_iter()
        .map(|pool| {
            Arc::new(Lane {
                pool,
                owner: owner.clone(),
                hosts: hosts.clone(),
                lua,
            })
        })
        .collect::<Vec<_>>();
    let claimed = join_all(
        hosts
            .iter()
            .enumerate()
            .map(|(i, h)| h.seed(&lanes[i % POOLS].pool, &owner)),
    )
    .await;
    let mut report = if claimed.iter().all(|&ok| ok) {
        let mut expected = [(0u64, 0u64); HOSTS];
        let mut data = load::drive(
            schedule,
            |index| {
                let lane = lanes[index as usize % POOLS].clone();
                async move { lane.request(index).await }
            },
            |index| {
                let (count, sum) = &mut expected[index as usize % HOSTS];
                *count += 1;
                *sum += index + 1;
            },
        )
        .await;
        let reads = join_all(
            hosts
                .iter()
                .enumerate()
                .map(|(i, h)| h.verify(&lanes[i % POOLS].pool, &owner, lua, expected[i])),
        )
        .await;
        let mut observed = 0;
        let mut mismatched = 0;
        let mut unavailable = 0;
        for read in reads {
            match read {
                Ok((n, matched)) => {
                    observed += n;
                    mismatched += usize::from(!matched);
                }
                Err(_) => unavailable += 1,
            }
        }
        data["mode"] = json!(mode);
        data["pools"] = json!(POOLS);
        data["connections_per_pool"] = json!(config.connections);
        data["pipeline_permits_per_connection"] = json!(config.pipelines_per_connection);
        data["hosts"] = json!(HOSTS);
        data["keys"] = json!(HOSTS * 4);
        data["readback_count"] = json!(observed);
        data["mismatched_hosts"] = json!(mismatched);
        data["unreadable_hosts"] = json!(unavailable);
        data["counts_match"] =
            json!(data["success_total"] == observed && mismatched == 0 && unavailable == 0);
        data
    } else {
        json!({"failed_stage":"unable to claim temporary keys"})
    };

    let cleaned = join_all(
        hosts
            .iter()
            .enumerate()
            .map(|(i, h)| h.clean(&lanes[i % POOLS].pool, &owner)),
    )
    .await;
    let closed = join_all(lanes.iter().map(|lane| lane.pool.close())).await;
    let clean = cleaned.into_iter().all(|ok| ok);
    let closed = closed.into_iter().all(|status| status.is_ok());
    report["temporary_keys_removed"] = json!(clean);
    report["pools_closed"] = json!(closed);
    report["cleanup_confirmed"] = json!(clean && closed);
    Ok(report)
}

#[tokio::main]
async fn main() -> ExitCode {
    load::finish(run().await)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cp_contracts::redis::slot;

    #[test]
    fn scratch_keys_have_an_isolated_prefix_and_one_host_slot() {
        let owner = Uuid::new_v4().to_string();
        let first = Host::new(&owner).unwrap();
        let second = Host::new(&owner).unwrap();
        for key in first.names() {
            assert!(key.starts_with(&format!("bl:v1:load-{owner}:")));
            assert_eq!(slot(key), slot(&first.keys[0]));
            assert!(!second.names().contains(&key));
        }
    }
}
