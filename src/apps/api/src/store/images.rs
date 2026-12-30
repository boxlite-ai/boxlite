//! Tenant aliases come from the Dashboard catalog. A curated tag instead
//! names the first build the selected Runner successfully booted.
use super::Cache;
use crate::{ApiError, INVALID, ResultOf, UNAVAILABLE, now};
use cp_contracts::redis::Key;
use cp_database::Database;
use oci_spec::distribution::Reference;
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Image {
    pub reference: String,
    pub name: Option<String>,
    pub tag: Option<String>,
}

pub(crate) fn valid_digest(digest: &str) -> bool {
    digest.strip_prefix("sha256:").is_some_and(|s| {
        s.len() == 64
            && s.bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
    })
}

fn parse(reference: &str) -> ResultOf<(String, Option<String>)> {
    let r: Reference = reference.parse().map_err(|_| INVALID)?;
    let name = format!("{}/{}", r.registry(), r.repository());
    if name.len() > 255 || r.digest().is_some_and(|s| !valid_digest(s)) {
        return Err(INVALID);
    }
    let tag = r
        .digest()
        .is_none()
        .then(|| r.tag().unwrap_or("latest").to_owned());
    Ok((name, tag))
}

#[test]
fn catalog_keys_match_the_dashboard() {
    for r in ["alpine", "library/alpine", "docker.io/alpine:latest"] {
        assert_eq!(
            parse(r).unwrap(),
            ("docker.io/library/alpine".into(), Some("latest".into()))
        );
    }
    assert_eq!(
        parse("localhost:5000/team/app:v2").unwrap(),
        ("localhost:5000/team/app".into(), Some("v2".into()))
    );
    assert!(
        parse(&format!("acme/app@sha256:{}", "f".repeat(64)))
            .unwrap()
            .1
            .is_none()
    );
    for r in ["../path", "acme/app@sha256:bad", "acme/app:", "repo//app"] {
        assert!(parse(r).is_err(), "{r}");
    }
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn curated_pins_survive_replica_changes_and_never_cross_runners()
-> Result<(), Box<dyn std::error::Error>> {
    let url = std::env::var("CP_DATABASE_URL")?;
    let kv = std::env::var("CP_VALKEY_URL")?;
    for endpoint in [&url, &kv] {
        assert_eq!(url::Url::parse(endpoint)?.host_str(), Some("127.0.0.1"));
    }
    let db = Database::connect(&url, &Default::default()).await?;
    let valkey = Arc::new(cp_valkey::Valkey::connect(&kv, &Default::default()).await?);
    let cache = Cache::new(
        valkey.clone(),
        uuid::Uuid::new_v4().simple().to_string(),
        "local".into(),
        1,
    )?;
    let replica = |tag: &str| {
        Images::new(
            db.clone(),
            cache.clone(),
            vec![("tools".into(), format!("example.com/team/tools:{tag}"))],
        )
    };
    let first = replica("v1");
    let second = replica("v1");
    let image = first.resolve("tenant-a", "tools").await?;
    let a = format!("sha256:{}", "a".repeat(64));
    let b = format!("sha256:{}", "b".repeat(64));
    assert_eq!(second.for_runner("one", &image).await?, image.reference);
    first.recorded("tenant-a", "one", &image, &a).await?;
    second.recorded("tenant-b", "one", &image, &b).await?;
    assert_eq!(
        second.for_runner("one", &image).await?,
        format!("example.com/team/tools@{a}")
    );
    assert_eq!(second.for_runner("two", &image).await?, image.reference);
    second.recorded("tenant-b", "two", &image, &b).await?;
    assert_eq!(
        first.for_runner("two", &image).await?,
        format!("example.com/team/tools@{b}")
    );
    let rotated = replica("v2").resolve("tenant-a", "tools").await?;
    assert_eq!(second.for_runner("one", &rotated).await?, rotated.reference);
    valkey.close().await?;
    assert_eq!(
        second.for_runner("one", &image).await?,
        format!("example.com/team/tools@{a}")
    );
    db.close().await?;
    Ok(())
}

// Bounded FIFO. The per-organization lock also fences a late fill against
// invalidation and coalesces checks of the shared Dashboard epoch.
struct Entries<T> {
    keys: VecDeque<String>,
    values: HashMap<String, T>,
}

impl<T> Default for Entries<T> {
    fn default() -> Self {
        Self {
            keys: VecDeque::new(),
            values: HashMap::new(),
        }
    }
}

impl<T> Entries<T> {
    fn put(&mut self, key: String, value: T, limit: usize) {
        if !self.values.contains_key(&key) {
            if self.keys.len() == limit {
                self.values.remove(&self.keys.pop_front().unwrap());
            }
            self.keys.push_back(key.clone());
        }
        self.values.insert(key, value);
    }
}

#[derive(Default)]
struct Catalog {
    epoch: Option<i64>,
    check_at: u64,
    aliases: Entries<(u64, Image)>,
}

type SharedCatalog = Arc<tokio::sync::Mutex<Catalog>>;

pub(crate) struct Images {
    db: Database,
    cache: Cache,
    curated: Vec<(String, String)>,
    catalogs: Mutex<Entries<SharedCatalog>>,
    pins: Mutex<Entries<(u64, String)>>,
}

impl Images {
    pub fn new(db: Database, cache: Cache, curated: Vec<(String, String)>) -> Self {
        Self {
            db,
            cache,
            curated,
            catalogs: Default::default(),
            pins: Default::default(),
        }
    }

    pub fn prewarm(&self) -> Vec<String> {
        self.curated.iter().map(|(_, r)| r.clone()).collect()
    }

    fn catalog(&self, org: &str) -> SharedCatalog {
        let mut all = self.catalogs.lock().unwrap();
        if let Some(catalog) = all.values.get(org) {
            return catalog.clone();
        }
        let catalog = SharedCatalog::default();
        all.put(org.into(), catalog.clone(), 4096);
        catalog
    }

    pub async fn resolve(&self, org: &str, requested: &str) -> ResultOf<Image> {
        if let Some((_, reference)) = self
            .curated
            .iter()
            .find(|(n, r)| requested == n || requested == r)
        {
            parse(reference)?;
            return Ok(Image {
                reference: reference.clone(),
                name: None,
                tag: None,
            });
        }
        let (name, tag) = parse(requested)?;
        let catalog = self.catalog(org);
        let mut local = catalog.lock().await;
        let at = now();
        if local.check_at <= at {
            let epoch = self
                .cache
                .read::<Option<i64>>(redis::cmd("GET").arg(format!("image:catalog-epoch:{org}")))
                .await?;
            if epoch != local.epoch {
                local.aliases = Entries::default();
                local.epoch = epoch;
            }
            local.check_at = at + 1000;
        }
        if let Some((end, image)) = local.aliases.values.get(requested)
            && at < *end
        {
            return Ok(image.clone());
        }
        let (room, digest): (bool, Option<String>) = sqlx::query_as(
            r#"
            WITH held AS (SELECT id FROM image WHERE "organizationId"=$1::text::uuid
                AND "deletedAt" IS NULL AND name=$2)
            SELECT CASE WHEN EXISTS(SELECT FROM held) THEN true ELSE
                (SELECT count(*) FROM image WHERE "organizationId"=$1::text::uuid
                    AND "deletedAt" IS NULL) < catalog_limit($1::text::uuid,false) END,
                (SELECT v.digest FROM held i JOIN image_tag t ON t."imageId"=i.id
                 JOIN image_version v ON v.id=t."versionId" AND v."imageId"=i.id
                 WHERE t.name=$3 AND v.state='ready')"#,
        )
        .bind(org)
        .bind(&name)
        .bind(&tag)
        .fetch_one(self.db.pool())
        .await
        .map_err(|_| UNAVAILABLE)?;
        if !room {
            return Err(ApiError::new(403, "image_limit_reached"));
        }
        let (reference, tag, ttl) = match digest {
            Some(d) if valid_digest(&d) => (format!("{name}@{d}"), None, 600_000),
            Some(_) => return Err(UNAVAILABLE),
            None => (requested.to_owned(), tag, 60_000),
        };
        let image = Image {
            reference,
            name: Some(name),
            tag,
        };
        local
            .aliases
            .put(requested.into(), (at + ttl, image.clone()), 64);
        Ok(image)
    }

    fn pin(&self, key: &str) -> Option<String> {
        self.pins
            .lock()
            .unwrap()
            .values
            .get(key)
            .filter(|(end, _)| now() < *end)
            .map(|(_, d)| d.clone())
    }

    pub async fn for_runner(&self, runner: &str, image: &Image) -> ResultOf<String> {
        let r = &image.reference;
        if image.name.is_some() || r.contains('@') {
            return Ok(r.clone());
        }
        let key = format!("{runner}\n{r}");
        let digest = if let Some(pin) = self.pin(&key) {
            pin
        } else {
            let pins = self.cache.key(Key::CuratedPins(runner))?;
            let Some(d) = self
                .cache
                .read::<Option<String>>(redis::cmd("HGET").arg(pins).arg(r))
                .await?
            else {
                return Ok(r.clone());
            };
            self.cache_pin(key, &d)?;
            d
        };
        Ok(format!("{}@{digest}", parse(r)?.0))
    }

    fn cache_pin(&self, key: String, digest: &str) -> ResultOf<()> {
        if !valid_digest(digest) {
            return Err(UNAVAILABLE);
        }
        self.pins
            .lock()
            .unwrap()
            .put(key, (now() + 21_600_000, digest.into()), 10_000);
        Ok(())
    }

    pub async fn recorded(
        &self,
        org: &str,
        runner: &str,
        image: &Image,
        digest: &str,
    ) -> ResultOf<()> {
        if !valid_digest(digest) || image.reference.contains('@') {
            return Ok(());
        }
        if image.name.is_some() {
            // Use the very same counter as ImageResolverService.
            let mut catalog = self.catalog(org).lock_owned().await;
            *catalog = Catalog::default();
            self.cache
                .eval::<i64>(
                    "return redis.call('incr',KEYS[1])",
                    &[format!("image:catalog-epoch:{org}")],
                    &[],
                )
                .await?;
            return Ok(());
        }
        let key = format!("{runner}\n{}", image.reference);
        if self.pin(&key).is_none() {
            let pins = self.cache.key(Key::CuratedPins(runner))?;
            let winner = self.cache.eval::<String>(
                "redis.call('hsetnx',KEYS[1],ARGV[1],ARGV[2]); return redis.call('hget',KEYS[1],ARGV[1])",
                &[pins], &[&image.reference, digest]).await?;
            self.cache_pin(key, &winner)?;
        }
        Ok(())
    }
}
