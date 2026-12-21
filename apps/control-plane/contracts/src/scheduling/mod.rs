use crate::types::Resources;
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CreateOperation {
    pub operation_id: String,
    pub box_id: String,
    pub request_hash: String,
    pub org_id: String,
    pub slice_id: String,
    pub requested: Resources,
    pub required_caps: Vec<String>,
    pub mode: String,
    pub allowed_regions: Vec<String>,
    pub preferred_region: Option<String>,
    pub ordered_tags: Vec<String>,
    pub phase: String,
    pub op_rev: u64,
    pub pod_uid: Option<String>,
    pub enqueued_ms: Option<u64>,
    pub deadline_ms: Option<u64>,
    pub round_id: u64,
    pub attempt_no: u32,
    pub quota_hold_id: Option<String>,
    pub target_region_id: Option<String>,
    pub runner_id: Option<String>,
    pub hold_id: Option<String>,
}
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct OrganizationQuota {
    pub org_id: String,
    pub slice_id: String,
    pub quota_version: u64,
    pub org_limit: Option<u64>,
    pub granted: u64,
    pub held: u64,
    pub used: u64,
    pub limit_version: u64,
    pub max_queued_per_org: u64,
    pub queue_granted: u64,
    pub queued_count: u64,
}
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ResourceReservation {
    pub org_id: String,
    pub operation_id: String,
    pub box_id: String,
    pub attempt_no: u32,
    pub hold_id: String,
    pub region_id: String,
    pub runner_id: String,
    pub host_epoch: u64,
    pub ledger_epoch: u64,
    pub stream_epoch: u64,
    pub accepted_seq: Option<u64>,
    pub policy_version: u64,
    pub requested: Resources,
    pub startup_estimate: Resources,
    pub state: String,
}

/// Prototype v1: unambiguous length-prefixed UTF-8 tuple, independent of request parameters.
pub fn operation_id(org: &str, caller: &str, key: Option<&str>) -> Result<String, &'static str> {
    use sha2::{Digest, Sha256};
    if org.is_empty() || caller.is_empty() {
        return Err("missing identity");
    }
    let Some(key) = key else {
        return Ok(uuid::Uuid::new_v4().to_string());
    };
    if key.len() != 36 || uuid::Uuid::parse_str(key).is_err() {
        return Err("expected one UUID");
    }
    let mut hash = Sha256::new();
    for component in [org, caller, "createBox", key] {
        hash.update((component.len() as u64).to_be_bytes());
        hash.update(component);
    }
    Ok(format!("{:x}", hash.finalize()))
}
impl OrganizationQuota {
    pub fn available(&self) -> u64 {
        if self.org_limit.is_none() {
            u64::MAX
        } else {
            self.granted
                .saturating_sub(self.used)
                .saturating_sub(self.held)
        }
    }
}
impl CreateOperation {
    pub fn waiting(&self, pod: &str, now: u64) -> bool {
        self.phase == "queued"
            && self.pod_uid.as_deref() == Some(pod)
            && self.enqueued_ms.is_some_and(|t| t <= now)
            && self.deadline_ms.is_some_and(|d| d > now)
            && self.quota_hold_id.is_none()
            && self.hold_id.is_none()
    }
}
pub fn queue_deadline(now: u64, remaining_ms: u64, reserve_ms: u64) -> Option<u64> {
    let budget = remaining_ms.checked_sub(reserve_ms)?.min(120_000);
    now.checked_add(budget).filter(|_| budget > 0)
}
