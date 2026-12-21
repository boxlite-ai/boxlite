//! Authenticated Commerce reads and metering writes for the API.
//! The API owns quota versions and slice grants. Commerce never mutates them.
mod cache;
mod usage;

use cache::{Cache, Catalog, Shared};
use cp_common::{
    error::{Error, Kind},
    telemetry::Stage,
};
use cp_contracts::{redis::Key, types::MAX_LUA};
use cp_http::{Client as Http, Credentials};
use cp_valkey::Valkey;
use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::HashSet, fmt, sync::Arc, time::Duration};
pub use usage::{Allocation, Balance, BillingState, ClosedPeriod};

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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Plan {
    pub id: String,
    // Missing and null have opposite admission semantics.
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub concurrency_limit: Option<u64>,
}

fn validate_catalog(plans: &[Plan]) -> Result<(), Error> {
    let mut ids = HashSet::new();
    if plans.is_empty()
        || plans.iter().any(|p| {
            p.id.trim().is_empty()
                || !ids.insert(&p.id)
                || p.concurrency_limit.is_some_and(|n| n > MAX_LUA)
        })
    {
        return Err(invalid());
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PerBoxLimits {
    pub max_cpu_per_box: u64,
    pub max_memory_per_box: u64,
    pub max_disk_per_box: u64,
}

impl Default for PerBoxLimits {
    fn default() -> Self {
        Self {
            max_cpu_per_box: 4,
            max_memory_per_box: 8,
            max_disk_per_box: 10,
        }
    }
}

impl PerBoxLimits {
    fn validate(self) -> Result<(), Error> {
        if [
            self.max_cpu_per_box,
            self.max_memory_per_box,
            self.max_disk_per_box,
        ]
        .iter()
        .all(|n| (1..=MAX_LUA).contains(n))
        {
            Ok(())
        } else {
            Err(invalid())
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    #[default]
    Active,
    Suspended,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrganizationPlan {
    pub plan_id: String,
    #[serde(default)]
    pub entitlements: Status,
    #[serde(default)]
    pub per_box_limits: PerBoxLimits,
}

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
    public: Http,
    internal: Http,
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
        let auth: Credentials = Arc::new(move || {
            let token = credentials()?;
            if token.trim().is_empty() {
                return Err(Error::new(Kind::Rejected, "missing Commerce bearer"));
            }
            Ok(token.trim().to_owned())
        });
        let public = Http::authenticated(
            public.trim_end_matches('/'),
            cp_http::Config {
                request: config.request.min(Duration::from_secs(2)),
                ..config
            },
            auth.clone(),
        )?;
        let internal = Http::authenticated(internal.trim_end_matches('/'), config, auth)?;
        Ok(Self {
            public,
            internal,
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
        let plans: Vec<Plan> = self.public.get(&["plan"]).await?.json().await?;
        validate_catalog(&plans)?;
        let catalog = Arc::new(Catalog { plans, expires });
        if let Some(shared) = &self.shared {
            shared.put_catalog(&catalog).await?;
        }
        *slot = Some(catalog.clone());
        Ok(catalog)
    }

    /// The legacy no-subscription response is exactly an empty JSON object.
    pub async fn organization_plan(&self, org: &str) -> Result<Option<OrganizationPlan>, Error> {
        if org.trim().is_empty() {
            return Err(invalid());
        }
        let data: Value = self
            .public
            .get(&["organization", org, "plan"])
            .await?
            .json()
            .await?;
        let object = data.as_object().ok_or_else(invalid)?;
        if object.is_empty() {
            return Ok(None);
        }
        let plan: OrganizationPlan =
            serde_json::from_value(object.get("plan").ok_or_else(invalid)?.clone())
                .map_err(|_| invalid())?;
        if plan.plan_id.trim().is_empty() {
            return Err(invalid());
        }
        plan.per_box_limits.validate()?;
        Ok(Some(plan))
    }

    /// Pass the current authorization version from the control plane. Recheck
    /// expiry and slice version at the admission boundary after any queue wait.
    pub async fn entitlements(
        &self,
        org: &str,
        quota_version: u64,
        admin: PerBoxLimits,
    ) -> Result<Entitlement, Error> {
        if !(1..=MAX_LUA).contains(&quota_version) || org.trim().is_empty() {
            return Err(invalid());
        }
        let cell = self.local.organization(org).await?;
        let mut slot = cell.lock().await;
        if let Some(value) = slot.as_ref() {
            if value.quota_version > quota_version {
                return Err(stale());
            }
            if value.quota_version == quota_version && value.expires_at_ms > now() {
                return value.clone().effective(admin);
            }
        }
        if let Some(shared) = &self.shared
            && let Some(value) = shared.entitlement(org, quota_version).await?
        {
            *slot = Some(value.clone());
            return value.effective(admin);
        }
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
        let value = Entitlement {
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
        if let Some(shared) = &self.shared {
            shared.put_entitlement(org, &value).await?;
        }
        *slot = Some(value.clone());
        value.effective(admin)
    }

    /// Read the existing internal referral endpoint. A 404 is the only remote miss.
    pub async fn referral_organization(&self, raw: &str) -> Result<Option<uuid::Uuid>, Error> {
        let code = raw.trim().to_ascii_uppercase();
        if code.len() != 10
            || !code
                .bytes()
                .all(|b| b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789".contains(&b))
        {
            return Ok(None);
        }
        let response = self
            .internal
            .send(
                Method::GET,
                &["internal", "organization"],
                &[("referral-code", &code)],
                None,
                Stage::Http,
            )
            .await;
        match response {
            Ok(reply) => {
                let data: Value = reply.json().await?;
                let id = data["organizationId"].as_str().ok_or_else(invalid)?;
                Ok(Some(uuid::Uuid::parse_str(id).map_err(|_| invalid())?))
            }
            Err(e)
                if std::error::Error::source(&e)
                    .and_then(|s| s.downcast_ref::<reqwest::Error>())
                    .and_then(|r| r.status())
                    == Some(reqwest::StatusCode::NOT_FOUND) =>
            {
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }

    pub async fn close(&self) -> Result<(), Error> {
        let (a, b) = tokio::join!(self.public.close(), self.internal.close());
        a.and(b)
    }
}
