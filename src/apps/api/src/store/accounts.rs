//! API key resolution. The key hash is unique in the primary. Its cache
//! entry binds one (organization, caller, permissions) tuple to that key.
//! Only the verified caller ID, never the credential, scopes idempotency.
mod local;
use super::{Cache, flights::Flights};
use crate::{
    Action, ApiError, BoxPermissions, Identity, ResultOf, UNAVAILABLE, commerce::PerBoxLimits, now,
};
use cp_contracts::redis::Key;
use cp_database::Database;
use cp_valkey::Effect;
pub(super) use local::LocalCredentials;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use sqlx::{Row, postgres::PgRow};
use uuid::Uuid;

const UNAUTHORIZED: ApiError = ApiError::new(401, "unauthorized");

pub(crate) struct Accounts {
    pub db: Database,
    pub cache: Cache,
    pending: Flights<(String, String, u64), Principal>,
}

// The target organisation is selectable by system administrators only.
// A read must return the key's actual permissions too: GET can prime exec.
pub(super) const PRINCIPAL: &str = r#"
principal AS (
    SELECT o.id AS org, k."userId" AS caller, (o.id=k."organizationId") IS TRUE AS home,
        coalesce(u.role='admin', false) AS admin, NOT o.suspended AS active,
        EXISTS(SELECT FROM organization_user m WHERE m."organizationId"=o.id AND m."userId"=u.id) AS member,
        'write:boxes'=ANY(k.permissions) AS can_write,
        'delete:boxes'=ANY(k.permissions) AS can_delete,
        floor(extract(epoch FROM k."expiresAt") * 1000)::bigint AS key_expiry
    FROM api_key k JOIN "user" u ON u.id=k."userId"
    JOIN organization o ON o.id=coalesce((SELECT org FROM requested), k."organizationId")
    WHERE k."keyHash"=$1 AND (k."expiresAt" IS NULL OR k."expiresAt" > (now() AT TIME ZONE 'UTC'))
)
"#;

const AUTHENTICATION_QUERY: &str = const_format::concatcp!(
    "WITH requested AS (SELECT NULL::uuid AS org), ",
    PRINCIPAL,
    "SELECT p.*, p.org::text AS account_org FROM principal p"
);

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Principal {
    pub who: Identity,
    pub admin: bool,
    pub home: bool,
    pub active: bool,
    pub member: bool,
    pub expires: u64,
}

impl Principal {
    pub fn from_row(row: &PgRow, deadline: u64) -> Self {
        let admin = row.get("admin");
        let expires = row
            .get::<Option<i64>, _>("key_expiry")
            .map_or(deadline, |end| deadline.min(end.max(0) as u64));
        Self {
            who: Identity {
                org_id: row.get("account_org"),
                caller_id: row.get("caller"),
                permissions: BoxPermissions {
                    write: admin || row.get::<Option<bool>, _>("can_write") == Some(true),
                    delete: admin || row.get::<Option<bool>, _>("can_delete") == Some(true),
                },
            },
            admin,
            home: row.get("home"),
            active: row.get::<Option<bool>, _>("active") == Some(true),
            member: row.get("member"),
            expires,
        }
    }

    pub fn cacheable(&self) -> bool {
        self.home
            && self.active
            && self.member
            && !self.who.caller_id.is_empty()
            && self.expires > now()
    }
}

/// The exact bytes previously observed act as the credential version.
/// Absence is a version; a failed read is not.
pub(super) struct Credential {
    key: String,
    pub version: String,
    pub principal: Option<Principal>,
}

impl Credential {
    pub fn read(key: String, value: Option<String>) -> Self {
        let version = value.unwrap_or_default();
        let principal = serde_json::from_str::<Cached<Principal>>(&version)
            .ok()
            .filter(|v| {
                v.key == key
                    && v.expires == v.value.expires
                    && v.expires <= Accounts::deadline()
                    && v.value.cacheable()
                    && Uuid::parse_str(&v.value.who.org_id)
                        .is_ok_and(|org| org.to_string() == v.value.who.org_id)
            })
            .map(|v| v.value);
        Self {
            key,
            version,
            principal,
        }
    }

    pub async fn fill(&self, cache: &Cache, value: &Principal) -> ResultOf<bool> {
        if self.principal.is_some() || !value.cacheable() {
            return Ok(false);
        }
        let data = serde_json::to_string(&Cached {
            key: self.key.clone(),
            expires: value.expires,
            value,
        })
        .map_err(|_| UNAVAILABLE)?;
        let written = cache
            .eval::<i64>(
                include_str!("fill.lua"),
                std::slice::from_ref(&self.key),
                &[
                    "credential",
                    &self.version,
                    &value.expires.to_string(),
                    &data,
                ],
            )
            .await?;
        Ok(written == 1)
    }
}

#[derive(Serialize, Deserialize)]
struct Cached<T> {
    key: String,
    expires: u64,
    value: T,
}

impl Accounts {
    pub fn new(db: Database, cache: Cache) -> Self {
        Self {
            db,
            cache,
            pending: Flights::default(),
        }
    }

    pub(super) fn deadline() -> u64 {
        now() + Key::Credential("").ttl_ms(false).expect("credential TTL")
    }

    pub(crate) async fn invalidate(cache: &Cache, digest: &str) -> ResultOf<()> {
        if digest.len() != 64 || !digest.bytes().all(|c| c.is_ascii_hexdigit()) {
            return Err(crate::INVALID);
        }
        let digest = digest.to_ascii_lowercase();
        cache.credentials.lock().unwrap().invalidate(&digest);
        let key = Key::Credential(&digest);
        let cmd = redis::cmd("SET")
            .arg(cache.key(key)?)
            .arg(Uuid::new_v4().to_string())
            .arg("PX")
            .arg(key.ttl_ms(false).ok_or(UNAVAILABLE)?)
            .clone();
        let result = cache.db.pipeline(vec![cmd], Effect::Write).await;
        // Discard reads started while the shared marker was in flight.
        cache.credentials.lock().unwrap().invalidate(&digest);
        result
            .map_err(|_| UNAVAILABLE)?
            .pop()
            .ok_or(UNAVAILABLE)?
            .extract_error()
            .map_err(|_| UNAVAILABLE)?;
        Ok(())
    }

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
        let generation = match self.cache.credentials.lock().unwrap().lookup(&hash, now()) {
            Ok(who) => return Ok(who),
            Err(generation) => generation,
        };
        let principal = self.resolve(&hash, generation).await?;
        if principal.expires <= now() {
            return Err(UNAUTHORIZED);
        }
        Ok(principal.who)
    }

    async fn resolve(&self, hash: &str, generation: u64) -> ResultOf<Principal> {
        let key = self.cache.key(Key::Credential(hash))?;
        let raw = self.cache.read(redis::cmd("GET").arg(&key)).await?;
        let entry = Credential::read(key, raw);
        if let Some(principal) = entry.principal {
            self.cache.credentials.lock().unwrap().remember(
                hash.to_owned(),
                generation,
                &principal,
            );
            return Ok(principal);
        }
        self.pending
            .run(
                (hash.to_owned(), entry.version.clone(), generation),
                async {
                    let deadline = Self::deadline();
                    let row = sqlx::query(AUTHENTICATION_QUERY)
                        .bind(hash)
                        .fetch_optional(self.db.pool())
                        .await
                        .map_err(|_| UNAVAILABLE)?
                        .ok_or(UNAUTHORIZED)?;
                    let principal = Principal::from_row(&row, deadline);
                    if !principal.cacheable() {
                        return Err(UNAUTHORIZED);
                    }
                    // A rejected fill may have raced a revocation on another replica.
                    if entry.fill(&self.cache, &principal).await? {
                        self.cache.credentials.lock().unwrap().remember(
                            hash.to_owned(),
                            generation,
                            &principal,
                        );
                    }
                    Ok(principal)
                },
            )
            .await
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
pub(crate) mod tests;
