//! The local indexes predict which keys to fetch together. Only the shared
//! credential, committed route and current Runner lease can authorise a hit.
use super::{
    LifecycleStore,
    access::{Authorization, DENIED, UNAUTHENTICATED},
    route::Route,
};
use crate::{
    BoxCredential, ResultOf, UNAVAILABLE, now,
    store::{
        Cache,
        accounts::Credential,
        flights::Flights,
        runner::{Lease, RunnerStore},
    },
};
use cp_contracts::redis::Key;
use redis::FromRedisValue;
use std::{
    collections::{HashMap, VecDeque},
    sync::Mutex,
};
use uuid::Uuid;

// One pair per API environment and region. Keep only identifiers. A missing
// hint costs a dependent read; eviction never affects a permission decision.
#[derive(Default)]
struct Hints {
    values: HashMap<String, String>,
    order: VecDeque<String>,
}

impl Hints {
    const CAPACITY: usize = 16_384;

    fn remember(&mut self, key: &str, value: &str) {
        if let Some(old) = self.values.get_mut(key) {
            if old != value {
                value.clone_into(old);
            }
            return;
        }
        if self.order.len() == Self::CAPACITY {
            self.values.remove(&self.order.pop_front().unwrap());
        }
        self.order.push_back(key.into());
        self.values.insert(key.into(), value.into());
    }
}

#[derive(Clone, Eq, PartialEq, Hash)]
struct Query {
    digest: String,
    credential_version: String,
    org: Option<Uuid>,
    id: String,
    write: bool,
    route_version: Option<(String, String)>,
}

#[derive(Default)]
pub(super) struct Reads {
    orgs: Mutex<Hints>,
    runners: Mutex<Hints>,
    queries: Flights<Query, Authorization>,
    hosts: Flights<String, Lease>,
}

struct Prefetch {
    credential: Credential,
    route: Option<Route>,
    lease: Option<Lease>,
}

impl Reads {
    async fn remember_access(
        &self,
        cache: &Cache,
        digest: &str,
        id: &str,
        prefetch: &Prefetch,
        auth: &Authorization,
        started: u64,
    ) {
        let Some(principal) = auth.principal.as_ref().filter(|p| p.cacheable()) else {
            return;
        };
        let org = &principal.who.org_id;
        self.orgs.lock().unwrap().remember(digest, org);
        let assignment = async {
            if let Ok(target) = &auth.target
                && target.binding.box_id == id
                && target.cacheable()
            {
                let key = cache.key(Key::Route(org, &cache.region, id))?;
                self.runners
                    .lock()
                    .unwrap()
                    .remember(&key, &target.binding.runner_id);
                if let Some(route) = &prefetch.route {
                    route.fill(cache, target, started).await?;
                }
            }
            ResultOf::Ok(())
        };
        let (account, assignment) =
            tokio::join!(prefetch.credential.fill(cache, principal), assignment);
        if account.is_err() || assignment.is_err() {
            tracing::warn!("could not cache Box access");
        }
    }
}

impl LifecycleStore {
    pub(crate) async fn exec_lease(&self, runners: &RunnerStore, id: &str) -> ResultOf<Lease> {
        self.reads.hosts.run(id.into(), runners.lease(id)).await
    }

    async fn prefetch(
        &self,
        runners: &RunnerStore,
        digest: &str,
        org: Option<Uuid>,
        id: &str,
        route: bool,
    ) -> ResultOf<Prefetch> {
        let cache = &runners.cache;
        let key = cache.key(Key::Credential(digest))?;
        let mut commands = vec![redis::cmd("GET").arg(&key).clone()];
        let hint = org
            .map(|v| v.to_string())
            .or_else(|| self.reads.orgs.lock().unwrap().values.get(digest).cloned());
        let mut runner = None;
        if let Some(org) = hint.as_deref().filter(|_| route) {
            commands.push(Route::query(cache, org, id)?);
            let key = cache.key(Key::Route(org, &self.region, id))?;
            runner = self.reads.runners.lock().unwrap().values.get(&key).cloned();
            if let Some(id) = &runner {
                commands.extend(runners.projections(id)?);
            }
        }
        let mut replies = cache.batch::<redis::Value>(commands).await?.into_iter();
        let raw = Option::<String>::from_owned_redis_value(replies.next().ok_or(UNAVAILABLE)?)
            .map_err(|_| UNAVAILABLE)?;
        let credential = Credential::read(key, raw);
        let route = match hint {
            Some(org) => replies.next().and_then(|v| Route::read(cache, &org, id, v)),
            None => None,
        };
        let lease = runner.and_then(|id| runners.projected_lease(&id, &mut replies));
        Ok(Prefetch {
            credential,
            route,
            lease,
        })
    }

    pub(crate) async fn cached_access(
        &self,
        runners: &RunnerStore,
        digest: String,
        org: Option<Uuid>,
        id: &str,
        write: bool,
        route: bool,
    ) -> ResultOf<Authorization> {
        // The primary allows twelve ASCII letters or digits. A namesake
        // can hit only if the primary actually returned this exact ID.
        if id.len() != 12 || !id.bytes().all(|c| c.is_ascii_alphanumeric()) {
            return self
                .authorize(BoxCredential::ApiKeyDigest(digest), org, id, write)
                .await;
        }
        let cache = &runners.cache;
        let Ok(mut prefetch) = self.prefetch(runners, &digest, org, id, route).await else {
            return self
                .authorize(BoxCredential::ApiKeyDigest(digest), org, id, write)
                .await;
        };
        let credential = &prefetch.credential;
        if let Some(principal) = &credential.principal {
            let who = &principal.who;
            if org.is_some_and(|v| v.to_string() != who.org_id) {
                return self
                    .authorize(BoxCredential::ApiKeyDigest(digest), org, id, write)
                    .await;
            }
            self.reads
                .orgs
                .lock()
                .unwrap()
                .remember(&digest, &who.org_id);
            if route {
                if write && !who.permissions.write {
                    return Err(DENIED);
                }
                let key = cache.key(Key::Route(&who.org_id, &self.region, id))?;
                if prefetch.route.as_ref().is_none_or(|r| r.key != key) {
                    prefetch.lease = None;
                    let mut command = Route::query(cache, &who.org_id, id)?;
                    prefetch.route = cache
                        .read(&mut command)
                        .await
                        .ok()
                        .and_then(|v| Route::read(cache, &who.org_id, id, v));
                }
                if let Some(mut target) = prefetch.route.as_mut().and_then(|r| r.target.take()) {
                    if !principal.cacheable() {
                        return Err(UNAUTHENTICATED);
                    }
                    self.reads
                        .runners
                        .lock()
                        .unwrap()
                        .remember(&key, &target.binding.runner_id);
                    target.lease = prefetch
                        .lease
                        .filter(|v| v.host.id == target.binding.runner_id);
                    return Ok(Authorization {
                        who: who.clone(),
                        target: Ok(target),
                        principal: None,
                    });
                }
            }
        }

        let query = Query {
            digest: digest.clone(),
            credential_version: credential.version.clone(),
            org,
            id: id.into(),
            write,
            route_version: prefetch
                .route
                .as_ref()
                .map(|r| (r.key.clone(), r.generation.clone())),
        };
        let mut result = self
            .reads
            .queries
            .run(query, async {
                let started = now();
                // GET still reads the full committed response. An exec miss must
                // obtain both the principal and the assignment in one snapshot.
                let input = match &credential.principal {
                    Some(p) if !route => BoxCredential::Verified(p.who.clone()),
                    _ => BoxCredential::ApiKeyDigest(digest.clone()),
                };
                let auth = self.authorize(input, org, id, write).await?;
                self.reads
                    .remember_access(cache, &digest, id, &prefetch, &auth, started)
                    .await;
                Ok(auth)
            })
            .await?;
        if result
            .principal
            .as_ref()
            .or(credential.principal.as_ref())
            .is_some_and(|p| p.expires <= now())
        {
            return Err(UNAUTHENTICATED);
        }
        // Waiters share the primary result, never another request's prefetch.
        if result.principal.as_ref().is_some_and(|p| p.cacheable())
            && let Ok(target) = &mut result.target
            && target.binding.box_id == id
            && let Some(route) = prefetch.route
            && route.key == cache.key(Key::Route(&result.who.org_id, &self.region, id))?
        {
            target.lease = prefetch
                .lease
                .filter(|v| v.host.id == target.binding.runner_id);
        }
        Ok(result)
    }
}

#[test]
fn hint_updates_do_not_grow_the_eviction_queue() {
    let mut hints = Hints::default();
    for i in 0..=Hints::CAPACITY {
        let key = i.to_string();
        hints.remember(&key, "first");
        hints.remember(&key, "replacement");
    }
    assert_eq!(hints.values.len(), Hints::CAPACITY);
    assert_eq!(hints.order.len(), Hints::CAPACITY);
    assert!(!hints.values.contains_key("0"));
    assert_eq!(hints.values["1"], "replacement");
}
