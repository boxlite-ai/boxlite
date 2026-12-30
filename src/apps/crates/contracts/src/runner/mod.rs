pub mod drain;

use crate::types::Resources;
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RunnerInfo {
    pub runner_id: String,
    pub project_id: String,
    pub vm_instance_id: String,
    pub region_id: String,
    pub zone: String,
    pub tag: String,
    pub physical: Resources,
    pub data_disk_ref: String,
    pub process_id: String,
    pub host_epoch: u64,
    pub control_rev: u64,
    pub draining: bool,
    pub rpc_addr: String,
    pub route_until_ms: u64,
    pub runtime_version: String,
    pub rpc_version: String,
    pub supported_wire_formats: Vec<String>,
    pub capabilities: Vec<String>,
    pub image_digest: String,
    #[serde(default)]
    pub binary_digest: String,
}
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RunnerSnapshot {
    pub runner_id: String,
    pub region_id: String,
    pub host_epoch: u64,
    pub ledger_epoch: u64,
    pub stream_epoch: u64,
    pub sampled_through: u64,
    pub heartbeat_seq: u64,
    pub heartbeat_at_ms: u64,
    pub heartbeat_valid_until_ms: u64,
    pub snapshot_seq: u64,
    pub snapshot_at_ms: u64,
    pub snapshot_valid_until_ms: u64,
    pub health: String,
    pub applied_control_rev: Option<u64>,
    pub accepting_create: bool,
    pub accepting_start: bool,
    pub physical: Resources,
    pub host_overhead: Resources,
    pub reserved: Resources,
    pub allocated: Resources,
    pub usage: Resources,
    pub pending_start: Resources,
    pub pending_write_bytes: u64,
    pub event_seq: u64,
    pub acked_seq: u64,
    pub pending_exec_events: u32,
    pub orphan_candidates: Option<u32>,
}
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RunnerLedger {
    pub runner_id: String,
    pub region_id: String,
    pub host_epoch: u64,
    pub ledger_epoch: u64,
    pub stream_epoch: u64,
    pub applied_through: u64,
    pub allocated: Resources,
    pub revision: u64,
    pub applied_snapshot_seq: u64,
    pub sampled_through: u64,
    pub policy_version: u64,
    pub held: Resources,
    pub held_estimate: Resources,
}
pub use crate::rpc::{CapacityAck, CapacityBatch, CapacityEvent, CapacityKind};
impl RunnerInfo {
    fn current(&self, s: &RunnerSnapshot, now: u64) -> bool {
        self.runner_id == s.runner_id
            && self.region_id == s.region_id
            && self.host_epoch == s.host_epoch
            && s.heartbeat_at_ms <= now
            && now < s.heartbeat_valid_until_ms
            && s.applied_control_rev == Some(self.control_rev)
    }
    pub fn drain_confirmed(&self, s: &RunnerSnapshot, now: u64) -> bool {
        self.draining && self.current(s, now) && !s.accepting_create && !s.accepting_start
    }
    pub fn sample_matches(&self, s: &RunnerSnapshot, l: &RunnerLedger, now: u64) -> bool {
        self.current(s, now)
            && self.physical == s.physical
            && s.health == "ready"
            && s.snapshot_at_ms <= now
            && now < s.snapshot_valid_until_ms
            && s.snapshot_seq == l.applied_snapshot_seq
            && s.sampled_through == l.sampled_through
            && l.sampled_through <= l.applied_through
            && s.acked_seq <= s.event_seq
            && s.acked_seq <= l.applied_through
            && s.sampled_through <= s.event_seq
            && l.runner_id == self.runner_id
            && l.region_id == self.region_id
            && l.host_epoch == self.host_epoch
            && l.stream_epoch == s.stream_epoch
            && l.ledger_epoch == s.ledger_epoch
            && (l.sampled_through != l.applied_through || s.allocated == l.allocated)
    }
    pub fn can_create(&self, s: &RunnerSnapshot, l: &RunnerLedger, now: u64) -> bool {
        !self.draining
            && s.accepting_create
            && now < self.route_until_ms
            && self.sample_matches(s, l, now)
    }
    /// Caller still needs PG, local inventory, lease and plan verification.
    pub fn drained_sample(&self, s: &RunnerSnapshot, l: &RunnerLedger, now: u64) -> bool {
        self.drain_confirmed(s, now)
            && self.sample_matches(s, l, now)
            && s.event_seq == s.acked_seq
            && s.acked_seq == l.applied_through
            && s.sampled_through == s.event_seq
            && s.pending_exec_events == 0
            && l.held == Resources::default()
            && l.allocated == Resources::default()
            && l.held_estimate == Resources::default()
    }
}

pub fn valid_binary_digest(value: &str) -> bool {
    value.strip_prefix("sha256:").is_some_and(|hex| {
        hex.len() == 64
            && hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

impl RunnerInfo {
    pub fn matches_binary(&self, expected: &str) -> bool {
        valid_binary_digest(expected) && self.binary_digest == expected
    }

    pub fn check_identity(&self, project: &str, region: &str) -> Result<(), &'static str> {
        if self.project_id != project
            || project.is_empty()
            || self.region_id != region
            || !crate::config::in_region(&self.zone, region)
            || self.vm_instance_id.starts_with('0')
            || self.vm_instance_id.parse::<u64>().is_err()
            || !self.vm_instance_id.bytes().all(|b| b.is_ascii_digit())
            || self.runner_id.is_empty()
            || self.process_id.is_empty()
            || self.data_disk_ref.is_empty()
            || self.host_epoch == 0
            || self.control_rev == 0
            || !valid_binary_digest(&self.binary_digest)
        {
            return Err("invalid registration identity or executable");
        }
        Ok(())
    }

    pub fn check_successor(&self, old: &Self) -> Result<(), &'static str> {
        self.check_identity(&old.project_id, &old.region_id)?;
        let same = self.process_id == old.process_id;
        if self.vm_instance_id != old.vm_instance_id
            || self.zone != old.zone
            || self.runner_id != old.runner_id
            || self.data_disk_ref != old.data_disk_ref
            || self.control_rev < old.control_rev
            || (self.control_rev == old.control_rev && self.draining != old.draining)
            || (same
                && (self.host_epoch != old.host_epoch || self.binary_digest != old.binary_digest))
            || (!same && self.host_epoch <= old.host_epoch)
        {
            return Err("registration identity or epoch conflict");
        }
        Ok(())
    }
}
