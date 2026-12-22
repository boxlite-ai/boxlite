use crate::{Commerce, invalid};
use cp_common::error::Error;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;

// The Commerce JSON API represents limits as JavaScript safe integers.
const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Plan {
    pub id: String,
    // Missing and null have opposite admission semantics.
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub concurrency_limit: Option<u64>,
}

pub fn validate_catalog(plans: &[Plan]) -> Result<(), Error> {
    let mut ids = HashSet::new();
    if plans.is_empty()
        || plans.iter().any(|p| {
            p.id.trim().is_empty()
                || !ids.insert(&p.id)
                || p.concurrency_limit.is_some_and(|n| n > MAX_SAFE_INTEGER)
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
    pub fn validate(self) -> Result<(), Error> {
        if [
            self.max_cpu_per_box,
            self.max_memory_per_box,
            self.max_disk_per_box,
        ]
        .iter()
        .all(|n| (1..=MAX_SAFE_INTEGER).contains(n))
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

impl Commerce {
    pub async fn plans(&self) -> Result<Vec<Plan>, Error> {
        let plans: Vec<Plan> = self.public.get(&["plan"]).await?.json().await?;
        validate_catalog(&plans)?;
        Ok(plans)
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
}
