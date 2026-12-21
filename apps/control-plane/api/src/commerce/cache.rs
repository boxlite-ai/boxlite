use super::*;
use cp_contracts::redis::Fields;
use cp_valkey::Effect;
use redis::{cmd, from_redis_value};
use std::collections::HashMap;
use tokio::sync::Mutex;

type Cell = Arc<Mutex<Option<Entitlement>>>;

#[derive(Default)]
pub(super) struct Cache {
    pub catalog: Mutex<Option<Arc<Catalog>>>,
    organizations: Mutex<HashMap<String, Cell>>,
}

impl Cache {
    pub async fn organization(&self, org: &str) -> Result<Cell, Error> {
        let mut cells = self.organizations.lock().await;
        if let Some(existing) = cells.get(org) {
            return Ok(existing.clone());
        }
        // Keep one lock per active organization. No global lock spans network I/O.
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
    ) -> Result<(), Error> {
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
        if from_redis_value::<i64>(&reply).map_err(|_| invalid())? != 1 {
            return Err(stale());
        }
        Ok(())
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

    pub async fn put_catalog(&self, catalog: &Catalog) -> Result<(), Error> {
        let plans = serde_json::to_string(&catalog.plans).map_err(|_| invalid())?;
        self.put(
            Key::Plans,
            Fields::from([("plans".into(), plans)]),
            catalog.expires,
            0,
        )
        .await
    }

    pub async fn entitlement(
        &self,
        org: &str,
        requested: u64,
    ) -> Result<Option<Entitlement>, Error> {
        let Some((fields, expires_at_ms)) = self.get(Key::Entitlements(org)).await? else {
            return Ok(None);
        };
        let quota_version = number(&fields, "quota_version")?;
        if quota_version > requested {
            return Err(stale());
        }
        if quota_version < requested {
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

    pub async fn put_entitlement(&self, org: &str, value: &Entitlement) -> Result<(), Error> {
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
