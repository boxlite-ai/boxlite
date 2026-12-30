use super::*;
use crate::store::operation::BUCKETS;
use cp_contracts::redis::Fields;
use cp_valkey::Effect;
use redis::{cmd, from_redis_value};
use std::collections::HashMap;
use tokio::sync::{Mutex, watch};

type Cell = Arc<Slot<Entitlement, GrantRead>>;

struct Entry<T, K> {
    value: Option<T>,
    loading: Option<(K, watch::Receiver<Option<Kind>>)>,
}

pub(super) struct Slot<T, K>(Mutex<Entry<T, K>>);

impl<T, K> Default for Slot<T, K> {
    fn default() -> Self {
        Self(Mutex::new(Entry {
            value: None,
            loading: None,
        }))
    }
}

impl<T: Clone, K: Eq> Slot<T, K> {
    // One publisher per slot. Different versions wait for it too, but must
    // check their own version and must not inherit a different read's error.
    pub async fn get_or_load(
        &self,
        key: K,
        cached: impl FnOnce(&mut Option<T>, bool) -> Result<Option<T>, Error>,
        load: impl AsyncFnOnce() -> Result<T, Error>,
    ) -> Result<T, Error> {
        let mut refreshed = false;
        let done = loop {
            let mut entry = self.0.lock().await;
            entry
                .loading
                .take_if(|(_, pending)| pending.has_changed().is_err());
            if let Some((active, pending)) = &entry.loading {
                let same = *active == key;
                let mut wait = pending.clone();
                drop(entry);
                // A cancelled loader drops the only sender without sending.
                // Waiters then compete to take over and recheck the cache.
                if wait.changed().await.is_ok() && same {
                    if let Some(kind) = *wait.borrow() {
                        return Err(Error::new(kind, "shared Commerce refresh"));
                    }
                    refreshed = true;
                }
                continue;
            }
            if let Some(hit) = cached(&mut entry.value, refreshed)? {
                return Ok(hit);
            }
            let (done, pending) = watch::channel(None);
            entry.loading = Some((key, pending));
            break done;
        };

        let result = load().await;
        {
            let mut entry = self.0.lock().await;
            if let Ok(value) = &result {
                entry.value = Some(value.clone());
            }
            entry.loading = None;
        }
        // Detach before waking callers so the next request can retry at once.
        let _ = done.send(result.as_ref().err().map(Error::kind));
        result
    }
}

#[tokio::test]
async fn cancelled_refresh_releases_the_slot_for_one_waiter() {
    let slot = Slot::<u64, u64>::default();
    let cached = |value: &mut Option<u64>, _| Ok(*value);
    let mut first = Box::pin(slot.get_or_load(1, cached, async || std::future::pending().await));
    assert!(futures::poll!(&mut first).is_pending());
    assert!(slot.0.try_lock().is_ok());
    let mut next = Box::pin(slot.get_or_load(1, cached, async || Ok(7)));
    let mut last = Box::pin(slot.get_or_load(1, cached, async || panic!("duplicate refresh")));
    assert!(futures::poll!(&mut next).is_pending());
    assert!(futures::poll!(&mut last).is_pending());
    drop(first);
    assert_eq!(next.await.unwrap(), 7);
    assert_eq!(last.await.unwrap(), 7);
    assert!(slot.0.try_lock().unwrap().loading.is_none());
}

#[tokio::test]
async fn matching_stale_reports_accept_a_shared_recheck_of_the_same_version() {
    let api = Commerce::new(
        "http://127.0.0.1/",
        "http://127.0.0.1/",
        Arc::new(|| panic!("unexpected HTTP request")),
        Default::default(),
    )
    .unwrap();
    let cell = api.local.organization("org").await.unwrap();
    let (send, recv) = tokio::sync::oneshot::channel();
    let mut first = Box::pin(cell.get_or_load(
        GrantRead::Current {
            stale_version: Some(7),
        },
        |_, _| Ok(None),
        async || Ok(recv.await.unwrap()),
    ));
    let current = |version| api.current("org", PerBoxLimits::default(), Some(version));
    let mut same = Box::pin(current(7));
    assert!(futures::poll!(&mut first).is_pending());
    assert!(futures::poll!(&mut same).is_pending());
    send.send(Entitlement {
        plan_id: "pro".into(),
        entitlements: Status::Active,
        org_limit: Some(3),
        per_box_limits: Default::default(),
        quota_version: 7,
        expires_at_ms: now() + TTL_MS,
    })
    .unwrap();
    let value = first.await.unwrap();
    assert_eq!(same.await.unwrap(), value);
    assert_eq!(current(6).await.unwrap(), value);
    // A later report must invalidate the matching entry again. This client
    // has no shared cache from which to obtain a fresh version.
    assert!(current(7).await.is_err());
}

#[tokio::test]
async fn failed_refresh_does_not_poison_another_version_or_a_later_request() {
    let slot = Slot::<u64, u64>::default();
    let miss = |_: &mut Option<u64>, _| Ok(None);
    let (send, recv) = tokio::sync::oneshot::channel();
    let mut first = Box::pin(slot.get_or_load(1, miss, async || {
        recv.await.unwrap();
        Err(stale())
    }));
    let mut same = Box::pin(slot.get_or_load(1, miss, async || panic!("unexpected retry")));
    let mut other = Box::pin(slot.get_or_load(2, miss, async || Ok(2)));
    assert!(futures::poll!(&mut first).is_pending());
    assert!(futures::poll!(&mut same).is_pending());
    assert!(futures::poll!(&mut other).is_pending());
    send.send(()).unwrap();
    assert_eq!(first.await.unwrap_err().kind(), Kind::Rejected);
    assert_eq!(slot.get_or_load(1, miss, async || Ok(1)).await.unwrap(), 1);
    assert_eq!(same.await.unwrap_err().kind(), Kind::Rejected);
    assert_eq!(other.await.unwrap(), 2);
}

#[derive(Default)]
pub(super) struct Cache {
    pub catalog: Slot<Arc<Catalog>, bool>,
    organizations: Mutex<HashMap<String, Cell>>,
}

impl Cache {
    pub async fn organization(&self, org: &str) -> Result<Cell, Error> {
        let mut cells = self.organizations.lock().await;
        if let Some(existing) = cells.get(org) {
            return Ok(existing.clone());
        }
        // A loader or waiter keeps its slot alive even while the mutex is free.
        if cells.len() >= 10_000 {
            let candidate = cells
                .iter()
                .find(|(_, cell)| Arc::strong_count(cell) == 1)
                .map(|(name, _)| name.clone())
                .ok_or_else(|| Error::new(Kind::Rejected, "Commerce cache busy"))?;
            cells.remove(&candidate);
        }
        let cell = Cell::default();
        cells.insert(org.to_owned(), cell.clone());
        Ok(cell)
    }
}

pub(super) struct Catalog {
    pub plans: Vec<Plan>,
    pub expires: u64,
}

#[derive(Clone)]
pub(super) struct Shared {
    pub cache: Arc<Valkey>,
    pub env: String,
}

impl Shared {
    async fn get(&self, key: Key<'_>) -> Result<Option<(Fields, u64)>, Error> {
        let name = key.name(&self.env).map_err(|_| invalid())?;
        let rows = self
            .cache
            .pipeline(vec![cmd("HGETALL").arg(name).clone()], Effect::Read)
            .await
            .map_err(|e| Error::new(Kind::RetryableRead, "read Commerce cache").with_source(e))?;
        let fields: Fields =
            from_redis_value(rows.first().ok_or_else(invalid)?).map_err(|_| invalid())?;
        if fields.is_empty() {
            return Ok(None);
        }
        let expires = number(&fields, "expires_at_ms")?;
        if expires <= now() {
            return Ok(None);
        }
        if expires > now() + TTL_MS {
            return Err(invalid());
        }
        Ok(Some((fields, expires)))
    }

    async fn put(
        &self,
        key: Key<'_>,
        fields: Fields,
        expires: u64,
        version: u64,
    ) -> Result<bool, Error> {
        // No cross-slot mutation. The entitlement hash expires independently
        // of the non-expiring slice counters. A late loader cannot downgrade it.
        let script = r#"
            local old = tonumber(redis.call('HGET',KEYS[1],'quota_version') or '0')
            local expiry = tonumber(redis.call('HGET',KEYS[1],'expires_at_ms') or '0')
            local new = tonumber(ARGV[1])
            if not old or not expiry or old > new then return 0 end
            if old == new and expiry > tonumber(ARGV[2]) then return 0 end
            redis.call('DEL',KEYS[1])
            redis.call('HSET',KEYS[1],'expires_at_ms',ARGV[2],unpack(ARGV,3))
            redis.call('PEXPIREAT',KEYS[1],ARGV[2])
            return 1
        "#;
        let name = key.name(&self.env).map_err(|_| invalid())?;
        if expires <= now() {
            return Err(stale());
        }
        let mut args = vec![version.to_string(), expires.to_string()];
        for (k, v) in fields {
            args.extend([k, v]);
        }
        let args = args.iter().map(String::as_str).collect::<Vec<_>>();
        let reply = self
            .cache
            .eval(script, &[&name], &args)
            .await
            .map_err(|e| Error::new(Kind::UnknownWrite, "publish Commerce cache").with_source(e))?;
        Ok(from_redis_value::<i64>(&reply).map_err(|_| invalid())? == 1)
    }

    pub async fn catalog(&self) -> Result<Option<Catalog>, Error> {
        let Some((fields, expires)) = self.get(Key::Plans).await? else {
            return Ok(None);
        };
        let plans: Vec<Plan> =
            serde_json::from_str(field(&fields, "plans")?).map_err(|_| invalid())?;
        validate_catalog(&plans)?;
        Ok(Some(Catalog { plans, expires }))
    }

    pub async fn put_catalog(&self, catalog: &Catalog) -> Result<bool, Error> {
        let plans = serde_json::to_string(&catalog.plans).map_err(|_| invalid())?;
        self.put(
            Key::Plans,
            Fields::from([("plans".into(), plans)]),
            catalog.expires,
            0,
        )
        .await
    }

    // Allocate the version before issuing HTTP. Concurrent late replies then
    // lose both the publication check and the per-slice admission check.
    fn version_key(&self, org: &str) -> Result<String, Error> {
        let key = Key::Quota(BUCKETS[0], org)
            .name(&self.env)
            .map_err(|_| invalid())?;
        Ok(format!("{key}:authorization"))
    }

    pub async fn next_version(&self, org: &str) -> Result<u64, Error> {
        let key = self.version_key(org)?;
        let reply = self
            .cache
            .eval(
                "local old = tonumber(redis.call('hget',KEYS[1],'issued') or '0')
             local t = redis.call('time')
             local v = math.max(old+1,tonumber(t[1])*1000000+tonumber(t[2]))
             if v > 9007199254740991 then return 0 end
             redis.call('hset',KEYS[1],'issued',string.format('%.0f',v))
             return v",
                &[&key],
                &[],
            )
            .await
            .map_err(|_| stale())?;
        let version: u64 = from_redis_value(&reply).map_err(|_| invalid())?;
        if version == 0 {
            return Err(invalid());
        }
        Ok(version)
    }

    pub async fn entitlement(
        &self,
        org: &str,
        requested: Option<u64>,
    ) -> Result<Option<Entitlement>, Error> {
        let Some((fields, expires_at_ms)) = self.get(Key::Entitlements(org)).await? else {
            return Ok(None);
        };
        let quota_version = number(&fields, "quota_version")?;
        if quota_version == 0 || requested.is_some_and(|v| quota_version > v) {
            return Err(stale());
        }
        if requested.is_some_and(|v| quota_version < v) {
            return Ok(None);
        }
        let org_limit = match field(&fields, "unlimited")? {
            "1" if !fields.contains_key("org_limit") => None,
            "0" => Some(number(&fields, "org_limit")?),
            _ => return Err(invalid()),
        };
        let entitlements = match field(&fields, "entitlements")? {
            "active" => Status::Active,
            "suspended" => Status::Suspended,
            _ => return Err(invalid()),
        };
        let per_box_limits: PerBoxLimits =
            serde_json::from_str(field(&fields, "per_box_limits")?).map_err(|_| invalid())?;
        per_box_limits.validate()?;
        let plan_id = field(&fields, "plan_id")?.to_owned();
        if plan_id.trim().is_empty() {
            return Err(invalid());
        }
        Ok(Some(Entitlement {
            plan_id,
            entitlements,
            org_limit,
            per_box_limits,
            quota_version,
            expires_at_ms,
        }))
    }

    pub async fn put_entitlement(&self, org: &str, value: &Entitlement) -> Result<bool, Error> {
        let mut fields = Fields::from([
            ("plan_id".into(), value.plan_id.clone()),
            (
                "entitlements".into(),
                match value.entitlements {
                    Status::Active => "active",
                    Status::Suspended => "suspended",
                }
                .into(),
            ),
            (
                "unlimited".into(),
                u8::from(value.org_limit.is_none()).to_string(),
            ),
            ("quota_version".into(), value.quota_version.to_string()),
            (
                "per_box_limits".into(),
                serde_json::to_string(&value.per_box_limits).map_err(|_| invalid())?,
            ),
        ]);
        if let Some(n) = value.org_limit {
            fields.insert("org_limit".into(), n.to_string());
        }
        self.put(
            Key::Entitlements(org),
            fields,
            value.expires_at_ms,
            value.quota_version,
        )
        .await
    }
}

fn field<'a>(fields: &'a Fields, key: &str) -> Result<&'a str, Error> {
    fields.get(key).map(String::as_str).ok_or_else(invalid)
}

fn number(fields: &Fields, key: &str) -> Result<u64, Error> {
    field(fields, key)?
        .parse::<u64>()
        .ok()
        .filter(|n| *n <= MAX_LUA)
        .ok_or_else(invalid)
}
