//! A running assignment is reusable only while its original allocation and
//! run are current. A generation change also fences unversioned observations.
use super::{LifecycleStore, Operation, access::Target};
use crate::{
    ResultOf, UNAVAILABLE, now,
    store::{Cache, fields, projection},
};
use cp_contracts::{
    dispatch::{ExecRequest, ExecutionResult},
    lifecycle::BoxRoute,
    redis::{HashRecord, Key},
};
use uuid::Uuid;

const COLUMNS: &[&str] = &[
    "generation",
    "org_id",
    "box_id",
    "region_id",
    "runner_id",
    "instance_id",
    "owner_version",
    "box_version",
    "run_epoch",
    "state",
    "usage_epoch",
    "expires_ms",
];

pub(super) struct Route {
    pub key: String,
    pub generation: String,
    pub target: Option<Target>,
}

impl Target {
    pub(super) fn cacheable(&self) -> bool {
        self.state == "STARTED"
            && self.admitted
            && !self.pending
            && !self.binding.instance_id.is_empty()
            && self.binding.run_epoch != 0
            && self.binding.owner_version != 0
            && self.binding.box_version != 0
    }
}

impl Route {
    pub async fn observe(cache: &Cache, org: &str, id: &str) -> Option<Self> {
        let key = cache.key(Key::Route(org, &cache.region, id)).ok()?;
        let generation = cache
            .read::<Option<String>>(redis::cmd("HGET").arg(&key).arg("generation"))
            .await
            .ok()?;
        Some(Self {
            key,
            generation: generation.unwrap_or_default(),
            target: None,
        })
    }

    pub fn warm(self, cache: &Cache, result: &ExecutionResult, started: u64) {
        let binding = ExecRequest {
            org_id: result.org_id.clone(),
            box_id: result.box_id.clone(),
            runner_id: result.runner_id.clone(),
            instance_id: result.instance_id.clone(),
            owner_version: 1,
            box_version: result.box_version,
            run_epoch: result.run_epoch,
            ..Default::default()
        };
        let writer = cache.clone();
        cache.invalidations.spawn(async move {
            if self.store(&writer, &binding, started).await.is_err() {
                tracing::warn!("could not warm Box route");
            }
        });
    }

    pub fn query(cache: &Cache, org: &str, id: &str) -> ResultOf<redis::Cmd> {
        Ok(projection(
            cache.key(Key::Route(org, &cache.region, id))?,
            COLUMNS,
        ))
    }

    pub fn read(cache: &Cache, org: &str, id: &str, reply: redis::Value) -> Option<Self> {
        let key = Key::Route(org, &cache.region, id);
        let values = fields(reply, COLUMNS)?;
        let generation = values.get("generation").cloned().unwrap_or_default();
        let now = now();
        let target = BoxRoute::read(&values)
            .ok()
            .filter(|r| {
                r.org_id == org
                    && r.box_id == id
                    && r.region_id == cache.region
                    && r.state == "STARTED"
                    && r.run_epoch != 0
                    && r.usage_epoch == r.run_epoch
                    && r.owner_version != 0
                    && r.box_version != 0
                    && r.instance_id.as_ref().is_some_and(|s| !s.is_empty())
                    && Uuid::parse_str(&r.runner_id).is_ok()
                    && Uuid::parse_str(&generation).is_ok()
                    && r.expires_ms > now
                    && r.expires_ms <= now + key.ttl_ms(false).unwrap_or_default()
            })
            .map(|r| Target {
                binding: ExecRequest {
                    org_id: r.org_id,
                    box_id: r.box_id,
                    runner_id: r.runner_id,
                    instance_id: r.instance_id.unwrap_or_default(),
                    owner_version: r.owner_version,
                    box_version: r.box_version,
                    run_epoch: r.run_epoch,
                    ..Default::default()
                },
                state: r.state,
                pending: false,
                admitted: true,
                resume: false,
                failure: None,
                body: None,
                lease: None,
            });
        Some(Self {
            key: cache.key(key).ok()?,
            generation,
            target,
        })
    }

    pub async fn fill(&self, cache: &Cache, target: &Target, started: u64) -> ResultOf<()> {
        if self.target.is_some() || !target.cacheable() {
            return Ok(());
        }
        self.store(cache, &target.binding, started).await
    }

    async fn store(&self, cache: &Cache, b: &ExecRequest, started: u64) -> ResultOf<()> {
        let key = Key::Route(&b.org_id, &cache.region, &b.box_id);
        if self.key != cache.key(key)? {
            return Ok(());
        }
        let expires_ms = started + key.ttl_ms(false).ok_or(UNAVAILABLE)?;
        let route = BoxRoute {
            org_id: b.org_id.clone(),
            box_id: b.box_id.clone(),
            region_id: cache.region.clone(),
            runner_id: b.runner_id.clone(),
            instance_id: Some(b.instance_id.clone()),
            owner_version: b.owner_version,
            box_version: b.box_version,
            run_epoch: b.run_epoch,
            state: "STARTED".into(),
            usage_epoch: b.run_epoch,
            expires_ms,
            generation: Uuid::new_v4().to_string(),
        };
        let data = route.fields().map_err(|_| UNAVAILABLE)?;
        let expires = expires_ms.to_string();
        let mut args = vec!["route", &self.generation, &expires];
        for (name, value) in &data {
            args.extend([name.as_str(), value.as_str()]);
        }
        cache
            .eval::<i64>(
                include_str!("../fill.lua"),
                std::slice::from_ref(&self.key),
                &args,
            )
            .await?;
        Ok(())
    }
}

impl Cache {
    pub(crate) fn invalidate_route(&self, org: &str, id: &str) {
        let route = Key::Route(org, &self.region, id);
        let Ok(key) = self.key(route) else { return };
        let ttl = route.ttl_ms(false).expect("route TTL");
        let db = self.db.clone();
        // Never hold up a committed lifecycle operation on a cache outage.
        self.invalidations.spawn(async move {
            let result = db
                .eval(
                    "redis.call('del',KEYS[1])
                 redis.call('hset',KEYS[1],'generation',ARGV[1])
                 return redis.call('pexpire',KEYS[1],ARGV[2])",
                    &[&key],
                    &[&Uuid::new_v4().to_string(), &ttl.to_string()],
                )
                .await;
            if result.is_err() {
                tracing::warn!("could not invalidate Box route");
            }
        });
    }
}

impl LifecycleStore {
    pub(super) fn invalidate(&self, op: &Operation) {
        if let Some(cache) = &self.cache {
            cache.invalidate_route(&op.org, &op.box_id);
        }
    }
}
