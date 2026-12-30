//! Tenant aliases come from the Dashboard catalog. A curated tag instead
//! names the first build the selected Runner successfully booted.
use super::{Cache, flights::Flights};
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
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub registered: bool,
}

pub(crate) fn valid_digest(digest: &str) -> bool {
    digest.strip_prefix("sha256:").is_some_and(|s| {
        s.len() == 64
            && s.bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
    })
}

fn parse(reference: &str) -> ResultOf<Reference> {
    let r: Reference = reference.parse().map_err(|_| INVALID)?;
    if r.registry().len() + 1 + r.repository().len() > 255
        || r.digest().is_some_and(|s| !valid_digest(s))
    {
        return Err(INVALID);
    }
    Ok(r)
}

fn catalog_key(r: Reference) -> (String, Option<String>) {
    let name = format!("{}/{}", r.registry(), r.repository());
    let tag = r
        .digest()
        .is_none()
        .then(|| r.tag().unwrap_or("latest").to_owned());
    (name, tag)
}

#[test]
fn catalog_keys_match_the_dashboard() {
    for r in ["alpine", "library/alpine", "docker.io/alpine:latest"] {
        assert_eq!(
            catalog_key(parse(r).unwrap()),
            ("docker.io/library/alpine".into(), Some("latest".into()))
        );
    }
    assert_eq!(
        catalog_key(parse("localhost:5000/team/app:v2").unwrap()),
        ("localhost:5000/team/app".into(), Some("v2".into()))
    );
    assert!(
        catalog_key(parse(&format!("acme/app@sha256:{}", "f".repeat(64))).unwrap())
            .1
            .is_none()
    );
    assert!(parse(&format!("example.org/{}", "a".repeat(243))).is_ok());
    assert!(parse(&format!("example.org/{}", "a".repeat(244))).is_err());
    for r in ["../path", "acme/app@sha256:bad", "acme/app:", "repo//app"] {
        assert!(parse(r).is_err(), "{r}");
    }
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn curated_pins_survive_replica_changes_and_never_cross_runners()
-> Result<(), Box<dyn std::error::Error>> {
    use std::sync::atomic::Ordering::Relaxed;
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
    let read = || second.for_runner("one", &image);
    let (left, right) = tokio::try_join!(read(), read())?;
    assert_eq!(left, image.reference);
    assert_eq!(right, image.reference);
    assert_eq!(second.pin_reads.load(Relaxed), 1);
    first.recorded("tenant-a", "one", &image, &a);
    first.cache.invalidations.close();
    first.cache.invalidations.wait().await;
    // A miss has no negative TTL. The pair shares a fresh read while another
    // Runner and a rotated reference each need their own.
    let rotated = replica("v2").resolve("tenant-a", "tools").await?;
    let (left, right, other, new_tag) = tokio::try_join!(
        read(),
        read(),
        second.for_runner("two", &image),
        second.for_runner("one", &rotated)
    )?;
    assert_eq!(left, format!("example.com/team/tools@{a}"));
    assert_eq!(right, left);
    assert_eq!(other, image.reference);
    assert_eq!(new_tag, rotated.reference);
    assert_eq!(second.pin_reads.load(Relaxed), 4);
    let peer = replica("v1");
    peer.recorded("tenant-b", "one", &image, &b);
    peer.cache.invalidations.wait().await;
    assert_eq!(peer.for_runner("one", &image).await?, left);

    // A background publication during a cancelled lookup wins before the
    // waiter takes over. No additional HGET is needed.
    let key = format!("two\n{}", image.reference);
    let mut pending = Box::pin(second.pin_lookups.run(key, std::future::pending()));
    assert!(futures::poll!(&mut pending).is_pending());
    let mut waiter = Box::pin(second.for_runner("two", &image));
    assert!(futures::poll!(&mut waiter).is_pending());
    second.recorded("tenant-b", "two", &image, &b);
    second.cache.invalidations.wait().await;
    drop(pending);
    assert_eq!(waiter.await?, format!("example.com/team/tools@{b}"));
    assert_eq!(second.pin_reads.load(Relaxed), 4);
    assert_eq!(
        first.for_runner("two", &image).await?,
        format!("example.com/team/tools@{b}")
    );
    let pins = cache.key(Key::CuratedPins("one"))?;
    let put = |digest: &str| {
        redis::cmd("HSET")
            .arg(&pins)
            .arg(&rotated.reference)
            .arg(digest)
            .clone()
    };
    valkey
        .pipeline(vec![put("invalid")], cp_valkey::Effect::Write)
        .await?;
    let retry = || second.for_runner("one", &rotated);
    let (left, right) = tokio::join!(retry(), retry());
    assert_eq!(left.unwrap_err().status, 503);
    assert_eq!(right.unwrap_err().status, 503);
    assert_eq!(second.pin_reads.load(Relaxed), 5);
    valkey
        .pipeline(vec![put(&b)], cp_valkey::Effect::Write)
        .await?;
    assert_eq!(retry().await?, format!("example.com/team/tools@{b}"));
    assert_eq!(second.pin_reads.load(Relaxed), 6);
    valkey.close().await?;
    first.recorded("tenant-a", "offline", &image, &a);
    first.cache.invalidations.wait().await;
    assert_eq!(
        second.for_runner("one", &image).await?,
        format!("example.com/team/tools@{a}")
    );
    assert_eq!(second.pin_reads.load(Relaxed), 6);
    db.close().await?;
    Ok(())
}

// Bounded FIFO.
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

impl Entries<(u64, String)> {
    fn pin(&self, key: &str) -> Option<&String> {
        let (end, digest) = self.values.get(key)?;
        (now() < *end).then_some(digest)
    }
}

#[derive(Default)]
struct Catalog {
    generation: u64,
    epoch: Option<i64>,
    check_at: u64,
    aliases: Entries<(u64, Image)>,
}

impl Catalog {
    fn alias(&self, requested: &str, at: u64) -> Option<&Image> {
        let (end, image) = self.aliases.values.get(requested)?;
        (at < *end).then_some(image)
    }

    fn invalidate(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.aliases = Entries::default();
    }
}

#[derive(Default)]
struct Organization {
    local: Mutex<Catalog>,
    checks: Flights<u64, ()>,
    lookups: Flights<(u64, String), Image>,
}

type SharedCatalog = Arc<Organization>;
type Pins = Arc<Mutex<Entries<(u64, String)>>>;

pub(crate) struct Images {
    db: Database,
    cache: Cache,
    curated: Vec<(String, String)>,
    catalogs: Mutex<Entries<SharedCatalog>>,
    pins: Pins,
    pin_lookups: Flights<String, Option<String>>,
    #[cfg(test)]
    pin_reads: std::sync::atomic::AtomicUsize,
}

impl Images {
    pub fn new(db: Database, cache: Cache, curated: Vec<(String, String)>) -> Self {
        Self {
            db,
            cache,
            curated,
            catalogs: Default::default(),
            pins: Default::default(),
            pin_lookups: Default::default(),
            #[cfg(test)]
            pin_reads: Default::default(),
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
                registered: false,
            });
        }
        let reference = parse(requested)?;
        let catalog = self.catalog(org);
        let at = now();
        let (generation, check) = {
            let local = catalog.local.lock().unwrap();
            let check = local.check_at <= at;
            if !check && let Some(image) = local.alias(requested, at) {
                return Ok(image.clone());
            }
            (local.generation, check)
        };
        let generation = if check {
            catalog
                .checks
                .run(generation, async {
                    let epoch = self
                        .cache
                        .read::<Option<i64>>(
                            redis::cmd("GET").arg(format!("image:catalog-epoch:{org}")),
                        )
                        .await?;
                    let mut local = catalog.local.lock().unwrap();
                    if local.generation == generation {
                        if epoch != local.epoch {
                            local.invalidate();
                            local.epoch = epoch;
                        }
                        local.check_at = at + 1000;
                    }
                    Ok(())
                })
                .await?;
            let local = catalog.local.lock().unwrap();
            if let Some(image) = local.alias(requested, at) {
                return Ok(image.clone());
            }
            local.generation
        } else {
            generation
        };
        catalog
            .lookups
            .run((generation, requested.into()), async {
                let (name, tag) = catalog_key(reference);
                let (held, image) = self.lookup(org, requested, name, tag).await?;
                // Never reuse permission to spend a free slot. Another replica
                // may have taken it even if we have not seen its epoch bump.
                if held {
                    let mut local = catalog.local.lock().unwrap();
                    if local.generation == generation {
                        let ttl = if image.registered { 600_000 } else { 60_000 };
                        local
                            .aliases
                            .put(requested.into(), (at + ttl, image.clone()), 64);
                    }
                }
                Ok(image)
            })
            .await
    }

    async fn lookup(
        &self,
        org: &str,
        requested: &str,
        name: String,
        tag: Option<String>,
    ) -> ResultOf<(bool, Image)> {
        let (held, room, digest): (bool, bool, Option<String>) = sqlx::query_as(
            r#"
            WITH held AS (SELECT id FROM image WHERE "organizationId"=$1::text::uuid
                AND "deletedAt" IS NULL AND name=$2)
            SELECT EXISTS(SELECT FROM held), CASE WHEN EXISTS(SELECT FROM held) THEN true ELSE
                (SELECT count(*) FROM image WHERE "organizationId"=$1::text::uuid
                    AND "deletedAt" IS NULL) < catalog_limit($1::text::uuid,false) END,
                CASE WHEN $3::text IS NULL THEN
                (SELECT v.digest FROM held i JOIN image_version v ON v."imageId"=i.id
                 WHERE v.digest=$4 AND v.state='ready')
                ELSE (SELECT v.digest FROM held i JOIN image_tag t ON t."imageId"=i.id
                 JOIN image_version v ON v.id=t."versionId" AND v."imageId"=i.id
                 WHERE t.name=$3 AND v.state='ready') END"#,
        )
        .bind(org)
        .bind(&name)
        .bind(&tag)
        .bind(requested.rsplit_once('@').map(|(_, d)| d))
        .fetch_one(self.db.pool())
        .await
        .map_err(|_| UNAVAILABLE)?;
        if !room {
            return Err(ApiError::new(403, "image_limit_reached"));
        }
        let registered = digest.is_some();
        let (reference, tag) = match digest {
            Some(d) if valid_digest(&d) && tag.is_some() => (format!("{name}@{d}"), None),
            Some(d) if valid_digest(&d) => (requested.to_owned(), None),
            Some(_) => return Err(UNAVAILABLE),
            // Until a binding is visible, even a version tag can resolve to
            // different builds across Creates. Use repo@sha256:… in hot-path
            // tests to skip tag resolution during this window.
            None => (requested.to_owned(), tag),
        };
        let image = Image {
            reference,
            name: Some(name),
            tag,
            registered,
        };
        Ok((held, image))
    }

    pub async fn for_runner(&self, runner: &str, image: &Image) -> ResultOf<String> {
        let r = &image.reference;
        if image.name.is_some() || r.contains('@') {
            return Ok(r.clone());
        }
        let key = format!("{runner}\n{r}");
        let pin = self.pins.lock().unwrap().pin(&key).cloned();
        let digest = if let Some(pin) = pin {
            pin
        } else {
            let digest = self
                .pin_lookups
                .run(key.clone(), async {
                    // A previous reader or the asynchronous first-write-wins
                    // callback may have filled the cache before we took over.
                    if let Some(pin) = self.pins.lock().unwrap().pin(&key) {
                        return Ok(Some(pin.clone()));
                    }
                    let pins = self.cache.key(Key::CuratedPins(runner))?;
                    #[cfg(test)]
                    self.pin_reads
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let digest = self
                        .cache
                        .read::<Option<String>>(redis::cmd("HGET").arg(pins).arg(r))
                        .await?;
                    if let Some(d) = &digest {
                        Self::cache_pin(&self.pins, key, d)?;
                    }
                    Ok(digest)
                })
                .await?;
            let Some(d) = digest else {
                return Ok(r.clone());
            };
            d
        };
        let parsed = parse(r)?;
        Ok(format!(
            "{}/{}@{digest}",
            parsed.registry(),
            parsed.repository()
        ))
    }

    fn cache_pin(pins: &Pins, key: String, digest: &str) -> ResultOf<()> {
        if !valid_digest(digest) {
            return Err(UNAVAILABLE);
        }
        pins.lock()
            .unwrap()
            .put(key, (now() + 21_600_000, digest.into()), 10_000);
        Ok(())
    }

    pub fn recorded(&self, org: &str, runner: &str, image: &Image, digest: &str) {
        if image.registered || !valid_digest(digest) {
            return;
        }
        if image.name.is_some() {
            // This callback can replay, so it only invalidates the tenant catalog.
            // TODO: Define how delayed registration batches interact with Delete
            // and Unpin. An older boot could recreate a deleted image or rebind
            // a tag the user has since unpinned.
            self.catalog(org).local.lock().unwrap().invalidate();
            let key = format!("image:catalog-epoch:{org}");
            let cache = self.cache.clone();
            self.cache.invalidations.spawn(async move {
                if cache
                    .eval::<i64>("return redis.call('incr',KEYS[1])", &[key], &[])
                    .await
                    .is_err()
                {
                    tracing::warn!("could not invalidate image catalog");
                }
            });
            return;
        }
        if image.reference.contains('@') {
            return;
        }
        let key = format!("{runner}\n{}", image.reference);
        if self.pins.lock().unwrap().pin(&key).is_some() {
            return;
        }
        let Ok(pins) = self.cache.key(Key::CuratedPins(runner)) else {
            return;
        };
        let reference = image.reference.clone();
        let digest = digest.to_owned();
        let local = self.pins.clone();
        let cache = self.cache.clone();
        self.cache.invalidations.spawn(async move {
            let winner = cache.eval::<String>(
                "redis.call('hsetnx',KEYS[1],ARGV[1],ARGV[2]); return redis.call('hget',KEYS[1],ARGV[1])",
                &[pins], &[&reference, &digest]).await;
            if winner.and_then(|d| Self::cache_pin(&local, key, &d)).is_err() {
                tracing::warn!("could not save Runner image pin");
            }
        });
    }
}
