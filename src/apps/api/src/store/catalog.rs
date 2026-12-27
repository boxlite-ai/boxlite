//! One regional config per API. Only the publisher writes the shared directory.
use super::Cache;
use crate::{Action, ResultOf, UNAVAILABLE};
use cp_contracts::{
    config::PoolConfig,
    redis::{Fields, Key},
};
use tokio::sync::watch;

#[derive(Clone)]
pub(crate) struct Catalog(watch::Sender<Option<PoolConfig>>);

impl Catalog {
    pub fn new() -> Self {
        Self(watch::Sender::new(None))
    }

    pub fn config_version(&self) -> Option<u64> {
        self.0.borrow().as_ref().map(|pool| pool.config_version)
    }

    pub fn version(&self, action: Action) -> Option<u64> {
        let pool = self.0.borrow();
        let region = pool.as_ref()?.regions.first()?;
        (action != Action::Create || region.allow_create).then_some(region.policy_version)
    }

    pub async fn initial_version(&self, cache: &Cache) -> Option<u64> {
        if self.0.borrow().is_none() {
            self.refresh(cache).await;
        }
        self.0
            .borrow()
            .as_ref()
            .map(|p| p.regions[0].policy_version)
    }

    pub async fn refresh(&self, cache: &Cache) {
        if let Err(error) = self.read(cache).await {
            tracing::warn!(region = cache.region, %error, "regional scheduling policy unavailable");
        }
    }

    async fn read(&self, cache: &Cache) -> ResultOf<()> {
        let key = cache.key(Key::Regions)?;
        let version = self.config_version();
        if let Some(version) = version {
            let meta: String = cache.read(redis::cmd("HGET").arg(&key).arg("meta")).await?;
            let meta: serde_json::Value = serde_json::from_str(&meta).map_err(|_| UNAVAILABLE)?;
            if meta["config_version"].as_u64() == Some(version) {
                return Ok(());
            }
        }
        let fields: Fields = cache.read(redis::cmd("HGETALL").arg(key)).await?;
        let next = PoolConfig::read(&fields).map_err(|_| UNAVAILABLE)?;
        if next.regions[0].region_id != cache.region {
            return Err(UNAVAILABLE);
        }
        // A cold registration and the background reader may finish out of order.
        self.0
            .send_if_modified(|current| {
                if current
                    .as_ref()
                    .is_some_and(|old| next.accept_after(old).is_err())
                {
                    return false;
                }
                *current = Some(next);
                true
            })
            .then_some(())
            .ok_or(UNAVAILABLE)
    }
}
