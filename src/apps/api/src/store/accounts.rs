//! API key resolution. The key hash is unique in the primary. Its cache
//! entry binds one (organization, caller, permissions) tuple to that key.
//! Only the verified caller ID, never the credential, scopes idempotency.
use super::Cache;
use crate::{
    Action, ApiError, BoxPermissions, Identity, ResultOf, UNAVAILABLE, commerce::PerBoxLimits, now,
};
use cp_contracts::redis::Key;
use cp_database::Database;
use cp_valkey::Effect;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use uuid::Uuid;

const UNAUTHORIZED: ApiError = ApiError::new(401, "unauthorized");

pub(crate) struct Accounts {
    pub db: Database,
    pub cache: Cache,
}

#[derive(Serialize, Deserialize)]
struct Cached<T> {
    key: String,
    expires: u64,
    value: T,
}

impl Accounts {
    async fn get<T: DeserializeOwned>(&self, key: Key<'_>) -> ResultOf<Option<T>> {
        let name = self.cache.key(key)?;
        let data: Option<Vec<u8>> = self.cache.read(redis::cmd("GET").arg(&name)).await?;
        let Some(data) = data else { return Ok(None) };
        let entry: Cached<T> = serde_json::from_slice(&data).map_err(|_| UNAVAILABLE)?;
        let ttl = entry.expires.saturating_sub(now());
        if entry.key != name || ttl > key.ttl_ms(false).ok_or(UNAVAILABLE)? {
            return Err(UNAVAILABLE);
        }
        Ok((ttl != 0).then_some(entry.value))
    }

    async fn put<T: Serialize>(&self, key: Key<'_>, value: &T, expires: u64) -> ResultOf<()> {
        let name = self.cache.key(key)?;
        let ttl = expires.saturating_sub(now());
        if ttl == 0 {
            return Err(UNAVAILABLE);
        }
        let data = serde_json::to_vec(&Cached {
            key: name.clone(),
            expires,
            value,
        })
        .map_err(|_| UNAVAILABLE)?;
        // A delayed read cannot overwrite a concurrent fill. The embedded
        // deadline bounds use even if a proxy delays the write.
        let cmd = redis::cmd("SET")
            .arg(name)
            .arg(data)
            .arg("PX")
            .arg(ttl)
            .arg("NX")
            .clone();
        self.cache
            .db
            .pipeline(vec![cmd], Effect::Write)
            .await
            .map_err(|_| UNAVAILABLE)?
            .pop()
            .ok_or(UNAVAILABLE)?
            .extract_error()
            .map_err(|_| UNAVAILABLE)?;
        Ok(())
    }

    pub async fn authenticate(&self, bearer: &str) -> ResultOf<Identity> {
        if bearer.is_empty() {
            return Err(UNAUTHORIZED);
        }
        let hash = format!("{:x}", Sha256::digest(bearer.as_bytes()));
        let key = Key::Credential(&hash);
        if let Some(who) = self.get(key).await? {
            return Ok(who);
        }
        let deadline = now() + key.ttl_ms(false).ok_or(UNAVAILABLE)?;
        let row: Option<(String, String, bool, bool, Option<i64>)> = sqlx::query_as(r#"
            SELECT k."organizationId"::text, k."userId",
                u.role = 'admin' OR 'write:boxes' = ANY(k.permissions),
                u.role = 'admin' OR 'delete:boxes' = ANY(k.permissions),
                floor(extract(epoch FROM k."expiresAt") * 1000)::bigint
            FROM api_key k
            JOIN "user" u ON u.id = k."userId"
            JOIN organization_user m ON m."organizationId" = k."organizationId" AND m."userId" = k."userId"
            JOIN organization o ON o.id = k."organizationId" AND NOT o.suspended
            WHERE k."keyHash" = $1 AND (k."expiresAt" IS NULL OR k."expiresAt" > (now() AT TIME ZONE 'UTC'))
        "#).bind(&hash).fetch_optional(self.db.pool()).await.map_err(|_| UNAVAILABLE)?;
        let (org_id, caller_id, write, delete, expiration) = row.ok_or(UNAUTHORIZED)?;
        let expires = expiration.map_or(deadline, |end| deadline.min(end.max(0) as u64));
        if expires <= now() || caller_id.is_empty() {
            return Err(UNAUTHORIZED);
        }
        let who = Identity {
            org_id,
            caller_id,
            permissions: BoxPermissions { write, delete },
        };
        self.put(key, &who, expires).await?;
        if expires <= now() {
            return Err(UNAUTHORIZED);
        }
        Ok(who)
    }

    pub fn authorize(who: &Identity, action: Action) -> ResultOf<()> {
        let allowed = match action {
            Action::Get => true,
            Action::Create | Action::Start | Action::Stop => who.permissions.write,
            Action::Delete => who.permissions.delete,
        };
        allowed.then_some(()).ok_or(ApiError::new(403, "forbidden"))
    }

    pub async fn limits(&self, org: &str) -> ResultOf<PerBoxLimits> {
        let org = Uuid::parse_str(org).map_err(|_| UNAVAILABLE)?.to_string();
        let key = Key::BoxLimits(&org);
        if let Some(limits) = self.get::<PerBoxLimits>(key).await? {
            limits.validate().map_err(|_| UNAVAILABLE)?;
            return Ok(limits);
        }
        let deadline = now() + key.ttl_ms(false).ok_or(UNAVAILABLE)?;
        let (cpu, mem, disk): (i64, i64, i64) = sqlx::query_as(
            "SELECT max_cpu_per_box::bigint, max_memory_per_box::bigint, max_disk_per_box::bigint
             FROM organization WHERE id = $1::text::uuid AND NOT suspended",
        )
        .bind(&org)
        .fetch_one(self.db.pool())
        .await
        .map_err(|_| UNAVAILABLE)?;
        let limits = PerBoxLimits {
            max_cpu_per_box: u64::try_from(cpu).map_err(|_| UNAVAILABLE)?,
            max_memory_per_box: u64::try_from(mem).map_err(|_| UNAVAILABLE)?,
            max_disk_per_box: u64::try_from(disk).map_err(|_| UNAVAILABLE)?,
        };
        limits.validate().map_err(|_| UNAVAILABLE)?;
        self.put(key, &limits, deadline).await?;
        Ok(limits)
    }
}

#[cfg(test)]
mod tests;
