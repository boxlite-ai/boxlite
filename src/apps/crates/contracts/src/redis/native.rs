//! Native dispatch records. The prototype's host_epoch is not a process ID.
use super::{Field, Fields, HashRecord, Resources, Result};
pub use crate::runner::valid_binary_digest;

// Define each field once so the writer and reader cannot disagree about
// the projection of an embedded vector into a Redis hash.
macro_rules! record {
    ($name:ident { $($key:ident: $ty:ty,)* } $(compute { $($pair:ident,)* })?
        $(deferred { $($later:ident: $inner:ty,)* })?) => {
        #[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
        pub struct $name {
            $(pub $key: $ty,)*
            $($(pub $pair: Resources,)*)?
            $($(pub $later: Option<$inner>,)*)?
        }
        impl HashRecord for $name {
            fn fields(&self) -> Result<Fields> {
                let mut fields = Fields::new();
                $(self.$key.put(stringify!($key), &mut fields)?;)*
                $($(
                    self.$pair.cpu_milli.put(concat!(stringify!($pair), "_cpu_milli"), &mut fields)?;
                    self.$pair.memory_mib.put(concat!(stringify!($pair), "_mem_mib"), &mut fields)?;
                )*)?
                Ok(fields)
            }
            fn read(fields: &Fields) -> Result<Self> {
                Ok(Self {
                    $($key: Field::read(stringify!($key), fields)?,)*
                    // HSET retains omitted fields. A previous writer's value
                    // is not evidence from the current Runner.
                    $($($later: None,)*)?
                    $($($pair: Resources {
                        cpu_milli: u64::read(concat!(stringify!($pair), "_cpu_milli"), fields)?,
                        memory_mib: u64::read(concat!(stringify!($pair), "_mem_mib"), fields)?,
                        disk_bytes: 0,
                    },)*)?
                })
            }
        }
    };
}

record!(RunnerInfo {
    runner_id: String,
    project_id: String,
    vm_instance_id: String,
    region_id: String,
    zone: String,
    tag: String,
    physical: Resources,
    data_disk_ref: String,
    runner_process_id: String,
    boot_seq: u64,
    control_rev: u64,
    draining: bool,
    rpc_addr: String,
    route_until_ms: u64,
    runtime_version: String,
    rpc_version: String,
    supported_wire_formats: Vec<String>,
    capabilities: Vec<String>,
    image_digest: String,
    binary_digest: String,
});

record!(RunnerSnapshot {
    runner_id: String,
    region_id: String,
    runner_process_id: String,
    ledger_epoch: u64,
    stream_epoch: u64,
    sampled_through: u64,
    heartbeat_seq: u64,
    heartbeat_at_ms: u64,
    heartbeat_valid_until_ms: u64,
    snapshot_seq: u64,
    snapshot_at_ms: u64,
    snapshot_valid_until_ms: u64,
    health: String,
    applied_control_rev: Option<u64>,
    retiring: bool,
    retired: bool,
    accepting_create: bool,
    accepting_start: bool,
    physical: Resources,
    allocated: Resources,
    usage: Resources,
    pending_start: Resources,
    pending_write_bytes: u64,
    event_seq: u64,
    acked_seq: u64,
    pending_exec_events: u32,
} compute { host_overhead, reserved, } deferred { orphan_candidates: u32, });

record!(RunnerLedger {
    runner_id: String,
    region_id: String,
    runner_process_id: String,
    ledger_epoch: u64,
    stream_epoch: u64,
    applied_through: u64,
    allocated: Resources,
    revision: u64,
    applied_snapshot_seq: u64,
    sampled_through: u64,
    policy_version: u64,
    held: Resources,
    held_estimate: Resources,
});

pub const SAMPLE_TTL_MS: u64 = 60_000;

impl RunnerInfo {
    pub fn matches_binary(&self, expected: &str) -> bool {
        valid_binary_digest(expected) && self.binary_digest == expected
    }

    pub fn check_identity(&self, project: &str, region: &str) -> Result<()> {
        if self.project_id != project
            || project.is_empty()
            || self.region_id != region
            || !crate::config::in_region(&self.zone, region)
            || self.vm_instance_id.starts_with('0')
            || self.vm_instance_id.parse::<u64>().is_err()
            || !self.vm_instance_id.bytes().all(|c| c.is_ascii_digit())
            || self.runner_id.is_empty()
            || !uuid::Uuid::parse_str(&self.runner_process_id).is_ok_and(|id| {
                !id.is_nil()
                    && id
                        .hyphenated()
                        .encode_lower(&mut uuid::Uuid::encode_buffer())
                        == self.runner_process_id.as_str()
            })
            || self.data_disk_ref.is_empty()
            || self.boot_seq == 0
            || self.control_rev == 0
            || !valid_binary_digest(&self.binary_digest)
            || !valid_binary_digest(&self.image_digest)
            || !self.supported_wire_formats.iter().any(|f| f == "prost-v1")
        {
            return Err("invalid native registration");
        }
        Ok(())
    }

    pub fn check_successor(&self, old: &Self) -> Result<()> {
        self.check_identity(&old.project_id, &old.region_id)?;
        let retry = self.runner_process_id == old.runner_process_id;
        if self.vm_instance_id != old.vm_instance_id
            || self.zone != old.zone
            || self.runner_id != old.runner_id
            || self.data_disk_ref != old.data_disk_ref
            || self.control_rev < old.control_rev
            || (self.control_rev == old.control_rev && self.draining != old.draining)
            || (retry
                && (self.boot_seq != old.boot_seq
                    || self.binary_digest != old.binary_digest
                    || self.image_digest != old.image_digest
                    || self.rpc_addr != old.rpc_addr
                    || self.runtime_version != old.runtime_version
                    || self.rpc_version != old.rpc_version
                    || self.capabilities != old.capabilities
                    || self.supported_wire_formats != old.supported_wire_formats))
            || (!retry && self.boot_seq <= old.boot_seq)
        {
            return Err("stale or conflicting registration");
        }
        Ok(())
    }

    fn current_at(&self, s: &RunnerSnapshot, now: u64, revision: u64) -> bool {
        s.applied_control_rev == Some(revision)
            && self.runner_id == s.runner_id
            && self.region_id == s.region_id
            && !self.runner_process_id.is_empty()
            && self.runner_process_id == s.runner_process_id
            && s.heartbeat_seq > 0
            && s.heartbeat_seq == s.snapshot_seq
            && s.heartbeat_at_ms == s.snapshot_at_ms
            && s.heartbeat_at_ms <= now
            && s.heartbeat_valid_until_ms == s.snapshot_valid_until_ms
            && s.heartbeat_valid_until_ms <= s.heartbeat_at_ms.saturating_add(SAMPLE_TTL_MS)
            && now <= s.heartbeat_valid_until_ms
            && s.heartbeat_at_ms < s.heartbeat_valid_until_ms
    }

    fn aligned_at(&self, s: &RunnerSnapshot, l: &RunnerLedger, now: u64, revision: u64) -> bool {
        self.current_at(s, now, revision)
            && s.health == "ready"
            && self.runner_id == l.runner_id
            && self.region_id == l.region_id
            && self.runner_process_id == l.runner_process_id
            && s.stream_epoch != 0
            && s.stream_epoch == l.stream_epoch
            && s.ledger_epoch != 0
            && s.ledger_epoch == l.ledger_epoch
            && s.sampled_through <= l.applied_through
            && s.sampled_through <= s.event_seq
            && s.acked_seq <= s.event_seq
            && s.acked_seq <= l.applied_through
            && s.pending_start.disk_bytes == 0
            && s.physical.cpu_milli != 0
            && s.physical.memory_mib != 0
            && s.physical.disk_bytes != 0
            && (s.event_seq != l.applied_through
                || (s.allocated.cpu_milli == l.allocated.cpu_milli
                    && s.allocated.memory_mib == l.allocated.memory_mib))
    }

    /// The API supplies the still-outstanding startup estimates indexed by
    /// acceptance sequence, and commits the new ledger and index together.
    /// Unaccepted holds have no sequence and stay in held_estimate.
    pub fn adopt(
        &mut self,
        s: &RunnerSnapshot,
        l: &mut RunnerLedger,
        now: u64,
        outstanding: &mut std::collections::BTreeMap<u64, Resources>,
    ) -> bool {
        if self.route_until_ms <= now
            || !self.aligned_at(s, l, now, self.control_rev)
            || s.snapshot_seq <= l.applied_snapshot_seq
            || s.sampled_through < l.sampled_through
            || l.revision >= crate::types::MAX_LUA
            || outstanding
                .first_key_value()
                .is_some_and(|(&seq, _)| seq <= l.sampled_through)
            || outstanding
                .last_key_value()
                .is_some_and(|(&seq, _)| seq > l.applied_through)
        {
            return false;
        }
        let Some(remaining) = outstanding
            .range(..=s.sampled_through)
            .try_fold(l.held_estimate, |sum, (_, amount)| sum.checked_sub(*amount))
        else {
            return false;
        };
        while outstanding
            .first_key_value()
            .is_some_and(|(&seq, _)| seq <= s.sampled_through)
        {
            outstanding.pop_first();
        }
        self.physical = s.physical;
        self.route_until_ms = s.heartbeat_valid_until_ms;
        l.held_estimate = remaining;
        l.revision += 1;
        l.applied_snapshot_seq = s.snapshot_seq;
        l.sampled_through = s.sampled_through;
        true
    }

    pub fn sample_matches(&self, s: &RunnerSnapshot, l: &RunnerLedger, now: u64) -> bool {
        self.aligned_at(s, l, now, self.control_rev)
            && self.physical == s.physical
            && s.snapshot_seq == l.applied_snapshot_seq
            && s.sampled_through == l.sampled_through
    }
    /// A new heartbeat at the direct predecessor cannot be adopted. It can
    /// identify a delivery gap, never capacity or a completed transition.
    pub fn pending_control(&self, s: &RunnerSnapshot, l: &RunnerLedger, now: u64) -> bool {
        self.control_rev > 1
            && self.aligned_at(s, l, now, self.control_rev - 1)
            && !s.retiring
            && !s.retired
            && self.route_until_ms > now
            && self.route_until_ms == s.heartbeat_valid_until_ms
            // The mount can grow while delivery is pending. Only a sample
            // at the published revision may update registered capacity.
            && self.physical.cpu_milli == s.physical.cpu_milli
            && self.physical.memory_mib == s.physical.memory_mib
            && self.physical.disk_bytes != 0
            && l.applied_snapshot_seq > 0
            && s.snapshot_seq > l.applied_snapshot_seq
            && s.sampled_through >= l.sampled_through
            && s.event_seq == l.applied_through
            && s.acked_seq == l.applied_through
    }
    pub fn can_create(&self, s: &RunnerSnapshot, l: &RunnerLedger, now: u64) -> bool {
        !self.draining
            && !s.retiring
            && !s.retired
            && s.accepting_create
            && now < self.route_until_ms
            && self.sample_matches(s, l, now)
    }
    pub fn drain_confirmed(&self, s: &RunnerSnapshot, now: u64) -> bool {
        self.draining
            && !s.accepting_create
            && !s.accepting_start
            && self.current_at(s, now, self.control_rev)
    }
    pub fn drained_sample(&self, s: &RunnerSnapshot, l: &RunnerLedger, now: u64) -> bool {
        self.drain_confirmed(s, now)
            && self.sample_matches(s, l, now)
            && s.event_seq == s.acked_seq
            && s.acked_seq == l.applied_through
            && s.sampled_through == s.event_seq
            && s.pending_exec_events == 0
            && s.pending_start == Resources::default()
            && s.pending_write_bytes == 0
            && s.allocated == Resources::default()
            && l.held == Resources::default()
            && l.allocated == Resources::default()
            && l.held_estimate == Resources::default()
    }
}
