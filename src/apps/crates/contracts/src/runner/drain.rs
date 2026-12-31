//! The original plan distinguishes empty-host drains from delegated replacement.
//! The HTTP target carries only the machine identity and control projection.
use crate::{redis::native::RunnerInfo, types::MAX_LUA};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    Planned,
    Draining,
    Cancelling,
    Resuming,
    Cancelled,
    Deleting,
    Deleted,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Target {
    pub plan_id: String,
    pub project_id: String,
    pub zone: String,
    pub name: String,
    pub vm_instance_id: String,
    pub runner_id: String,
    pub runner_process_id: String,
    pub data_disk_ref: String,
    pub control_rev: u64,
    pub stage: Stage,
    pub delete_request_id: String,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub operation_id: Option<String>,
}

impl Target {
    pub fn new(plan_id: &str, name: &str, info: &RunnerInfo) -> Result<Self, &'static str> {
        if [
            plan_id,
            name,
            &info.project_id,
            &info.zone,
            &info.vm_instance_id,
            &info.runner_id,
            &info.runner_process_id,
            &info.data_disk_ref,
        ]
        .iter()
        .any(|s| s.trim().is_empty())
            || info.boot_seq == 0
            || info.draining
            || info.control_rev == u64::MAX
        {
            return Err("missing scale-in identity or host already fenced");
        }
        Ok(Self {
            plan_id: plan_id.to_owned(),
            project_id: info.project_id.clone(),
            zone: info.zone.clone(),
            name: name.to_owned(),
            vm_instance_id: info.vm_instance_id.clone(),
            runner_id: info.runner_id.clone(),
            runner_process_id: info.runner_process_id.clone(),
            data_disk_ref: info.data_disk_ref.clone(),
            control_rev: info.control_rev,
            stage: Stage::Planned,
            delete_request_id: uuid::Uuid::new_v4().to_string(),
            operation_id: None,
        })
    }

    pub fn settled(
        &self,
        original_gone: bool,
        disks_reconciled: bool,
        credentials_revoked: bool,
    ) -> Result<Self, &'static str> {
        if self.stage != Stage::Deleting
            || !original_gone
            || !disks_reconciled
            || !credentials_revoked
        {
            return Err("incomplete VM retirement evidence");
        }
        Ok(self.transition(Stage::Deleted, self.control_rev))
    }

    pub fn transition(&self, stage: Stage, control_rev: u64) -> Self {
        let mut next = self.clone();
        next.stage = stage;
        next.control_rev = control_rev;
        next
    }

    pub fn matches(&self, info: &RunnerInfo) -> bool {
        self.vm_instance_id == info.vm_instance_id
            && self.runner_id == info.runner_id
            && self.project_id == info.project_id
            && self.zone == info.zone
            && self.runner_process_id == info.runner_process_id
            && self.data_disk_ref == info.data_disk_ref
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    Manual,
    Automatic,
    Release {
        release_id: Uuid,
        candidate_request_id: Uuid,
    },
}

impl Target {
    /// Validate the identifiers carried on the wire, before any inventory
    /// lookup. The plan is a logical request. The deletion has its own UUID.
    pub fn valid_request(&self) -> bool {
        let Ok(plan) = Uuid::parse_str(&self.plan_id) else {
            return false;
        };
        let Ok(delete) = Uuid::parse_str(&self.delete_request_id) else {
            return false;
        };
        !plan.is_nil()
            && !delete.is_nil()
            && plan != delete
            && delete.to_string() == self.delete_request_id
            && Uuid::parse_str(&self.runner_process_id)
                .is_ok_and(|id| !id.is_nil() && id.to_string() == self.runner_process_id)
            && self
                .vm_instance_id
                .parse::<u64>()
                .is_ok_and(|id| id > 0 && id.to_string() == self.vm_instance_id)
            && (1..=MAX_LUA).contains(&self.control_rev)
            && self.operation_id.is_none()
            && [
                &self.project_id,
                &self.zone,
                &self.name,
                &self.runner_id,
                &self.data_disk_ref,
            ]
            .iter()
            .all(|field| !field.trim().is_empty())
    }

    pub fn request_spec(&self, origin: Origin) -> Result<Value, serde_json::Error> {
        let mut spec = serde_json::to_value(self)?;
        match origin {
            Origin::Manual | Origin::Automatic => {
                spec["empty_only"] = json!(true);
                if origin == Origin::Automatic {
                    spec["automatic"] = json!(true);
                }
            }
            Origin::Release {
                release_id,
                candidate_request_id,
            } => {
                spec["release_id"] = json!(release_id.to_string());
                spec["candidate_request_id"] = json!(candidate_request_id.to_string());
            }
        }
        Ok(spec)
    }

    /// Validate the policy independently of the latest stage or current load.
    pub fn original(plan_id: &str, request_id: &str, mut spec: Value) -> Option<(Self, Origin)> {
        let plan = Uuid::parse_str(plan_id).ok()?;
        let request = Uuid::parse_str(request_id).ok()?;
        let fields = spec.as_object_mut()?;
        let origin = match (fields.remove("empty_only"), fields.remove("automatic")) {
            (Some(Value::Bool(true)), None) if plan_id == request_id => Origin::Manual,
            (Some(Value::Bool(true)), Some(Value::Bool(true)))
                if plan != request
                    && plan.get_variant() == uuid::Variant::RFC4122
                    && request.get_variant() == uuid::Variant::RFC4122
                    && plan.get_version_num() == 4
                    && request.get_version_num() == 4 =>
            {
                Origin::Automatic
            }
            (None, None) if plan_id == request_id => {
                let release_id = Uuid::parse_str(fields.remove("release_id")?.as_str()?).ok()?;
                let candidate_request_id =
                    Uuid::parse_str(fields.remove("candidate_request_id")?.as_str()?).ok()?;
                if release_id.is_nil()
                    || candidate_request_id.is_nil()
                    || candidate_request_id == request
                {
                    return None;
                }
                Origin::Release {
                    release_id,
                    candidate_request_id,
                }
            }
            _ => return None,
        };
        let target: Self = serde_json::from_value(spec).ok()?;
        (target.plan_id == plan_id
            && target.stage == Stage::Planned
            && target.valid_request()
            && Uuid::parse_str(&target.delete_request_id).ok()? != request
            && target.control_rev <= MAX_LUA - 2)
            .then_some((target, origin))
    }

    /// Only the stage and control revision may change in a plan's target.
    pub fn allows_projection(&self, current: &Self) -> bool {
        let Some(delta) = current.control_rev.checked_sub(self.control_rev) else {
            return false;
        };
        matches!(
            (current.stage, delta),
            (Stage::Planned, 0)
                | (Stage::Draining, 1)
                | (Stage::Cancelling, 0 | 1)
                | (Stage::Resuming, 1 | 2)
                | (Stage::Deleting, 2)
        ) && self.transition(current.stage, current.control_rev) == *current
    }
}
