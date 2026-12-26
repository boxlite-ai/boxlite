//! Admission policy, local caches and Valkey version fencing for Commerce plans.
mod cache;

use cache::{Cache, Catalog, Shared};
use cp_commerce::{Commerce as Client, validate_catalog};
pub use cp_commerce::{OrganizationPlan, PerBoxLimits, Plan, Status};
use cp_common::error::{Error, Kind};
use cp_contracts::{redis::Key, types::MAX_LUA};
use cp_http::Credentials;
use cp_valkey::Valkey;
use std::{fmt, sync::Arc};

fn invalid() -> Error {
    Error::new(Kind::Permanent, "unverified Commerce data")
}
fn stale() -> Error {
    Error::new(Kind::Rejected, "stale Commerce authorization")
}
fn now() -> u64 {
    chrono::Utc::now().timestamp_millis().max(0) as u64
}
const TTL_MS: u64 = 30_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entitlement {
    pub plan_id: String,
    pub entitlements: Status,
    pub org_limit: Option<u64>,
    pub per_box_limits: PerBoxLimits,
    pub quota_version: u64,
    pub expires_at_ms: u64,
}

impl Entitlement {
    fn effective(mut self, admin: PerBoxLimits) -> Result<Self, Error> {
        admin.validate()?;
        if admin != PerBoxLimits::default() {
            self.per_box_limits = admin;
        }
        if self.expires_at_ms <= now() {
            return Err(stale());
        }
        Ok(self)
    }
}

#[derive(Clone)]
pub struct Commerce {
    pub(crate) client: Client,
    local: Arc<Cache>,
    shared: Option<Shared>,
}

impl fmt::Debug for Commerce {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Commerce")
            .field("shared_cache", &self.shared.is_some())
            .finish_non_exhaustive()
    }
}

impl Commerce {
    /// Construct once per process. Configure public and metering path prefixes
    /// independently. The credential provider is queried for every request.
    pub fn new(
        public: &str,
        internal: &str,
        credentials: Credentials,
        config: cp_http::Config,
    ) -> Result<Self, Error> {
        Ok(Self {
            client: Client::new(public, internal, credentials, config)?,
            local: Arc::default(),
            shared: None,
        })
    }

    pub fn with_shared_cache(mut self, cache: Arc<Valkey>, env: &str) -> Result<Self, Error> {
        Key::Plans.name(env).map_err(|_| invalid())?;
        self.shared = Some(Shared {
            cache,
            env: env.to_owned(),
        });
        self.local = Arc::default();
        Ok(self)
    }

    pub async fn plans(&self) -> Result<Vec<Plan>, Error> {
        Ok(self.catalog(None).await?.plans.clone())
    }

    async fn catalog(&self, refresh: Option<&Arc<Catalog>>) -> Result<Arc<Catalog>, Error> {
        let mut slot = self.local.catalog.lock().await;
        if let Some(value) = slot.as_ref()
            && value.expires > now()
            && refresh.is_none_or(|old| !Arc::ptr_eq(old, value))
        {
            return Ok(value.clone());
        }
        if refresh.is_none()
            && let Some(shared) = &self.shared
            && let Some(catalog) = shared.catalog().await?
        {
            let loaded = Arc::new(catalog);
            *slot = Some(loaded.clone());
            return Ok(loaded);
        }
        let expires = now() + TTL_MS;
        let plans = self.client.plans().await?;
        let mut catalog = Catalog { plans, expires };
        if let Some(shared) = &self.shared
            && !shared.put_catalog(&catalog).await?
        {
            catalog = shared.catalog().await?.ok_or_else(stale)?;
        }
        let catalog = Arc::new(catalog);
        *slot = Some(catalog.clone());
        Ok(catalog)
    }

    pub async fn organization_plan(&self, org: &str) -> Result<Option<OrganizationPlan>, Error> {
        self.client.organization_plan(org).await
    }

    /// Pass the current authorization version from the control plane. Recheck
    /// expiry and slice version at the admission boundary after any queue wait.
    pub async fn entitlements(
        &self,
        org: &str,
        quota_version: u64,
        admin: PerBoxLimits,
    ) -> Result<Entitlement, Error> {
        self.load(org, Some(quota_version), admin).await
    }

    /// The scheduler follows the live authorization. A denied old version
    /// invalidates only that entry, never a newer load from a concurrent request.
    pub(crate) async fn current(
        &self,
        org: &str,
        admin: PerBoxLimits,
        stale_version: Option<u64>,
    ) -> Result<Entitlement, Error> {
        if let Some(version) = stale_version {
            let cell = self.local.organization(org).await?;
            let mut cached = cell.lock().await;
            if cached.as_ref().is_some_and(|v| v.quota_version == version) {
                *cached = None;
            }
        }
        self.load(org, None, admin).await
    }

    async fn load(
        &self,
        org: &str,
        requested: Option<u64>,
        admin: PerBoxLimits,
    ) -> Result<Entitlement, Error> {
        if requested.is_some_and(|v| !(1..=MAX_LUA).contains(&v)) || org.trim().is_empty() {
            return Err(invalid());
        }
        let cell = self.local.organization(org).await?;
        let mut slot = cell.lock().await;
        if let Some(value) = slot.as_ref() {
            if requested.is_some_and(|v| value.quota_version > v) {
                return Err(stale());
            }
            if requested.is_none_or(|v| value.quota_version == v) && value.expires_at_ms > now() {
                return value.clone().effective(admin);
            }
        }
        if let Some(shared) = &self.shared
            && let Some(value) = shared.entitlement(org, requested).await?
        {
            *slot = Some(value.clone());
            return value.effective(admin);
        }
        let quota_version = match requested {
            Some(v) => v,
            None => {
                self.shared
                    .as_ref()
                    .ok_or_else(invalid)?
                    .next_version(org)
                    .await?
            }
        };
        // Start the subscription TTL after the catalog read. A cold catalog
        // and all of its dependent grants then share one absolute deadline.
        let mut catalog = self.catalog(None).await?;
        let expires = now() + TTL_MS;
        let subscription = self.organization_plan(org).await?;
        let active = subscription
            .as_ref()
            .filter(|p| p.entitlements == Status::Active);
        let selected = if let Some(plan) = active {
            let find = |p: &&Plan| p.id == plan.plan_id;
            if !catalog.plans.iter().any(|p| p.id == plan.plan_id) {
                catalog = self.catalog(Some(&catalog)).await?;
            }
            catalog.plans.iter().find(find).ok_or_else(invalid)?
        } else {
            catalog.plans.first().ok_or_else(invalid)?
        };
        let mut value = Entitlement {
            plan_id: selected.id.clone(),
            entitlements: subscription
                .as_ref()
                .map(|p| p.entitlements)
                .unwrap_or_default(),
            org_limit: selected.concurrency_limit,
            per_box_limits: subscription.map(|p| p.per_box_limits).unwrap_or_default(),
            quota_version,
            expires_at_ms: expires.min(catalog.expires),
        };
        if let Some(shared) = &self.shared
            && !shared.put_entitlement(org, &value).await?
        {
            // A peer published while HTTP was in flight. Follow its current
            // decision, preserving strict equality for version-pinned callers.
            value = shared
                .entitlement(org, requested)
                .await?
                .ok_or_else(stale)?;
        }
        *slot = Some(value.clone());
        value.effective(admin)
    }

    pub async fn close(&self) -> Result<(), Error> {
        self.client.close().await
    }
}
