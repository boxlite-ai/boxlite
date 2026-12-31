//! Single-writer API owns the indexes. A scan that races a change is not
//! evidence of an empty queue. Never SCAN a proxy or write acknowledgements.
use crate::{Result, Sample, Waiting};
use cp_contracts::{
    config::PoolConfig,
    redis::native::*,
    redis::{Fields, HashRecord, Key},
    scheduling::*,
};
use cp_valkey::{Effect, Valkey};
use redis::{Cmd, Value, cmd, from_redis_value};
use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    time::Duration,
};

const PAGE: usize = 256;
const LIMIT: usize = 1_000_000;
const ACCOUNT: &str = "/var/run/secrets/kubernetes.io/serviceaccount";

#[cfg_attr(test, derive(Default))]
pub struct Pods(reqwest::Client);
impl Pods {
    pub fn in_cluster() -> Result<Self> {
        let ca = reqwest::Certificate::from_pem(&std::fs::read(format!("{ACCOUNT}/ca.crt"))?)?;
        Ok(Self(
            reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .add_root_certificate(ca)
                .timeout(Duration::from_secs(3))
                .build()?,
        ))
    }

    pub async fn list(&self, env: &str) -> Result<Vec<String>> {
        Key::Regions.name(env)?;
        let token = tokio::fs::read_to_string(format!("{ACCOUNT}/token")).await?;
        let url = format!(
            "https://kubernetes.default.svc/api/v1/namespaces/{}/pods",
            crate::namespace(env)
        );
        let mut cursor = String::new();
        let mut pods = BTreeSet::new();
        for _ in 0..32 {
            let r: serde_json::Value = self
                .0
                .get(&url)
                .bearer_auth(token.trim())
                .query(&[
                    ("labelSelector", "app=api"),
                    ("limit", "256"),
                    ("continue", &cursor),
                ])
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            for pod in r["items"].as_array().ok_or("incomplete pod directory")? {
                let uid = pod["metadata"]["uid"].as_str().ok_or("missing pod UID")?;
                if uuid::Uuid::parse_str(uid)?.is_nil() || !pods.insert(uid.to_owned()) {
                    return Err("inconsistent pod list".into());
                }
            }
            cursor = r["metadata"]["continue"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            if cursor.is_empty() && !pods.is_empty() {
                return Ok(pods.into_iter().collect());
            }
            if cursor.is_empty() {
                break;
            }
        }
        Err("no complete API pod directory".into())
    }
}

pub struct Source<'a> {
    pub cache: &'a Valkey,
    pub env: &'a str,
    pub region: &'a str,
    pub project: &'a str,
}

pub struct Reading {
    pub config: PoolConfig,
    pub samples: Vec<Sample>,
    pub waiting: Vec<Waiting>,
    pub grants: Vec<OrganizationQuota>,
}

async fn read(cache: &Valkey, commands: Vec<Cmd>) -> Result<Vec<Value>> {
    let mut results = Vec::with_capacity(commands.len());
    for page in commands.chunks(PAGE) {
        let values = cache.pipeline(page.to_vec(), Effect::Read).await?;
        if values.len() != page.len() {
            return Err("incomplete Valkey page".into());
        }
        for v in values {
            results.push(v.extract_error()?)
        }
    }
    Ok(results)
}

type Queue = BTreeMap<(String, String), (String, u64)>;

impl Source<'_> {
    async fn hashes(&self, keys: &[Key<'_>]) -> Result<std::vec::IntoIter<Fields>> {
        let commands = keys
            .iter()
            .map(|k| Ok(cmd("HGETALL").arg(k.name(self.env)?).clone()))
            .collect::<Result<_>>()?;
        Ok(read(self.cache, commands)
            .await?
            .iter()
            .map(from_redis_value)
            .collect::<redis::RedisResult<Vec<_>>>()?
            .into_iter())
    }

    async fn directory(&self) -> Result<Vec<String>> {
        let key = Key::Directory(self.region).name(self.env)?;
        let values = read(self.cache, vec![cmd("SMEMBERS").arg(key).clone()]).await?;
        let mut ids: Vec<String> = from_redis_value(&values[0])?;
        ids.sort_unstable();
        if ids.windows(2).any(|w| w[0] == w[1]) {
            return Err("duplicate runner".into());
        }
        Ok(ids)
    }

    async fn queues(&self, pods: &[String], slices: &[String]) -> Result<Queue> {
        if pods.is_empty() || slices.is_empty() {
            return Err("incomplete queue coverage".into());
        }
        let mut indexes = vec![];
        for pod in pods {
            for slice in slices {
                indexes.push((pod, slice, Key::Queue(slice, pod).name(self.env)?));
            }
        }
        let lengths = read(
            self.cache,
            indexes
                .iter()
                .map(|(_, _, k)| cmd("ZCARD").arg(k).clone())
                .collect(),
        )
        .await?;
        let mut pages = vec![];
        let mut commands = vec![];
        let mut left = LIMIT;
        for ((pod, slice, key), length) in indexes.into_iter().zip(lengths) {
            let n: usize = from_redis_value(&length)?;
            left = left.checked_sub(n).ok_or("queue scan too large")?;
            for start in (0..n).step_by(PAGE) {
                let end = (start + PAGE).min(n);
                pages.push((pod, slice, end - start));
                commands.push(
                    cmd("ZRANGE")
                        .arg(&key)
                        .arg(start)
                        .arg(end - 1)
                        .arg("WITHSCORES")
                        .clone(),
                );
            }
        }
        let mut result = Queue::new();
        for ((pod, slice, n), page) in pages.into_iter().zip(read(self.cache, commands).await?) {
            let rows: Vec<(String, u64)> = from_redis_value(&page)?;
            if rows.len() != n {
                return Err("queue changed during pagination".into());
            }
            for (id, deadline) in rows {
                if result
                    .insert((slice.clone(), id), (pod.clone(), deadline))
                    .is_some()
                {
                    return Err("duplicate operation in queue".into());
                }
            }
        }
        Ok(result)
    }

    pub async fn sample(&self, pods: &[String], slices: &[String], now: u64) -> Result<Reading> {
        let (ids, index) = tokio::try_join!(self.directory(), self.queues(pods, slices))?;
        let mut keys = vec![Key::Regions];
        for id in &ids {
            keys.extend([Key::Registration(id), Key::Snapshot(id), Key::Ledger(id)])
        }
        for (slice, id) in index.keys() {
            keys.push(Key::Operation(slice, id))
        }
        let mut fields = self.hashes(&keys).await?;
        let mut next = || fields.next().ok_or("incomplete hash scan");
        let config = PoolConfig::read(&next()?)?;
        if config.regions[0].region_id != self.region {
            return Err("wrong regional directory".into());
        }
        let mut samples = Vec::with_capacity(ids.len());
        let mut instances = HashSet::new();
        for id in &ids {
            let info = RunnerInfo::read(&next()?)?;
            info.check_identity(self.project, self.region)?;
            let snap = RunnerSnapshot::read(&next()?)?;
            let ledger = RunnerLedger::read(&next()?)?;
            if &info.runner_id != id
                || !instances.insert(info.vm_instance_id.clone())
                || snap.runner_id != *id
                || ledger.runner_id != *id
                || snap.runner_process_id != info.runner_process_id
                || ledger.runner_process_id != info.runner_process_id
                || snap.stream_epoch == 0
                || snap.ledger_epoch == 0
                || snap.heartbeat_seq == 0
                || snap.snapshot_seq == 0
                || ledger.policy_version != config.regions[0].policy_version
            {
                return Err("conflicting identity, generation or policy".into());
            }
            samples.push((info, snap, ledger))
        }
        let mut waiting = Vec::with_capacity(index.len());
        let mut orgs = BTreeSet::new();
        for ((slice, id), (pod, deadline)) in &index {
            let op = CreateOperation::read(&next()?)?;
            if op.operation_id != *id || op.slice_id != *slice || op.op_rev == 0 {
                return Err("inconsistent operation".into());
            }
            if op.phase != "queued" {
                continue;
            }
            orgs.insert((op.org_id.clone(), slice.clone()));
            waiting.push(Waiting {
                operation: op,
                pod: pod.clone(),
                deadline_ms: *deadline,
            });
        }
        let mut checks = vec![Key::Regions];
        for (org, slice) in &orgs {
            checks.extend([
                Key::Entitlements(org),
                Key::Quota(slice, org),
                Key::QueueLimit(slice, org),
            ])
        }
        let (hosts, queue, mut grants_data) = tokio::try_join!(
            self.directory(),
            self.queues(pods, slices),
            self.hashes(&checks)
        )?;
        let mut row = || grants_data.next().ok_or("incomplete quota scan");
        if hosts != ids || queue != index || config != PoolConfig::read(&row()?)? {
            return Err("snapshot changed while reading".into());
        }
        let mut grants = vec![];
        for (org, slice) in &orgs {
            let quota = OrganizationQuota::from_hashes(
                org,
                slice,
                now,
                &row()?,
                &row()?,
                &row()?,
                LIMIT as u64,
            )?;
            if quota.queued_count > quota.queue_granted || quota.limit_version == 0 {
                return Err("inconsistent quota grant".into());
            }
            grants.push(quota)
        }
        Ok(Reading {
            config,
            samples,
            waiting,
            grants,
        })
    }
}
