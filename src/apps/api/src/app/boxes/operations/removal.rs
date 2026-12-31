//! Only the trusted inventory can attest a cloud operation or a disk's
//! immutable identity. None of these fields is parsed from the HTTP request.
use super::{Boxes, CHANGED, FORBIDDEN, MISSING, RunnerAuthority, Target, now};
use crate::ResultOf;
use serde::Deserialize;
use serde_json::Value;

#[derive(Clone)]
pub struct Deletion {
    pub target: Target,
    pub operation_id: String,
    pub original_gone: bool,
    pub protection_continuous: bool,
}

#[derive(Clone)]
pub enum DiskState {
    Unknown,
    Absent,
    Present {
        id: u64,
        detached: bool,
        handed_over: bool,
    },
}

/// The original numeric ID comes from the protected inventory at retirement.
#[derive(Clone)]
pub struct DiskCheck {
    pub original_id: u64,
    pub name: String,
    pub device: String,
    pub auto_delete: bool,
    pub state: DiskState,
}

#[derive(Deserialize)]
struct Attachment {
    name: String,
    device: String,
    auto_delete: bool,
}

impl DiskCheck {
    fn reconciled(&self, attachment: &Attachment) -> bool {
        if self.original_id == 0
            || self.name.is_empty()
            || self.device.is_empty()
            || self.name != attachment.name
            || self.device != attachment.device
            || self.auto_delete != attachment.auto_delete
        {
            return false;
        }
        match self.state {
            DiskState::Absent => self.auto_delete,
            DiskState::Present {
                id,
                detached,
                handed_over,
            } => !self.auto_delete && id == self.original_id && detached && handed_over,
            DiskState::Unknown => false,
        }
    }
}

/// The verifier checks the original pre-deletion revocation receipt and
/// continuous coverage. A missing observation leaves its own outcome pending.
#[derive(Clone)]
pub struct RemovalChecks {
    pub boot: DiskCheck,
    pub data: DiskCheck,
    pub credentials_revoked: bool,
}

impl Boxes {
    pub(super) async fn removed(
        &self,
        authority: &RunnerAuthority,
        target: &Target,
        saved_operation: Option<&str>,
        attachments: Option<&str>,
    ) -> ResultOf<Value> {
        let deletion = authority.deletion.as_ref().ok_or(MISSING)?;
        if deletion.target != *target
            || saved_operation.is_some_and(|op| op != deletion.operation_id)
        {
            return Err(CHANGED);
        }
        if !deletion.original_gone
            || !deletion.protection_continuous
            || deletion.operation_id.trim().is_empty()
        {
            return Err(MISSING);
        }
        let [boot, data]: [Attachment; 2] =
            serde_json::from_str(attachments.ok_or(MISSING)?).map_err(|_| MISSING)?;
        if boot.name == data.name
            || boot.device == data.device
            || data.device != "data"
            || data.name != target.data_disk_ref
            || data.auto_delete
        {
            return Err(CHANGED);
        }
        // Read only this plan's retained projection after confirming the original
        // operation and disappearance. No live Runner or heartbeat is required.
        let checks = self.core.access.removal_checks(authority, deletion).await?;
        if self.core.stop.is_cancelled() || now() >= authority.valid_until_ms {
            return Err(FORBIDDEN);
        }
        let disks = checks.boot.original_id != checks.data.original_id
            && checks.boot.reconciled(&boot)
            && checks.data.reconciled(&data);
        if !disks || !checks.credentials_revoked {
            tracing::warn!("Runner removal still needs disk or revocation evidence");
        }
        let mut report = authority.report("removed", target, target.control_rev, false);
        report["operation_id"] = Value::String(deletion.operation_id.clone());
        report["disks_reconciled"] = Value::Bool(disks);
        report["credentials_revoked"] = Value::Bool(checks.credentials_revoked);
        Ok(report)
    }
}
