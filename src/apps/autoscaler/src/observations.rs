//! Each replica owns this history. Replaying a timestamp cannot manufacture
//! elapsed time. Sampling jitter must not be mistaken for a missed tick.
use crate::{Result, Sample};
use cp_contracts::{runner::valid_binary_digest, types::Resources};
use std::collections::{HashMap, HashSet, VecDeque};

const SAMPLE_MS: u64 = 5_000;
// Halfway between an ordinary tick and two periods without a sample.
const GAP_MS: u64 = SAMPLE_MS * 3 / 2;
const MINUTE: u64 = 60_000;
/// Both observed peaks and persisted deletion counts must use the same time span.
#[derive(Clone, Copy)]
pub(crate) struct ScaleIn {
    pub window_ms: u64,
    pub rate_ms: u64,
    pub decision_ms: u64,
    pub ready_ms: u64,
    pub idle_ms: u64,
    pub minimum_budget: u32,
}

impl ScaleIn {
    pub const STANDARD: Self = Self {
        window_ms: 30 * MINUTE,
        rate_ms: 10 * MINUTE,
        decision_ms: MINUTE,
        ready_ms: 15 * MINUTE,
        idle_ms: 0,
        minimum_budget: 0,
    };

    pub const ULTRA_TEST: Self = Self {
        window_ms: 3 * MINUTE,
        rate_ms: MINUTE,
        decision_ms: 15_000,
        ready_ms: 90_000,
        idle_ms: 90_000,
        minimum_budget: 1,
    };
}
impl Default for ScaleIn {
    fn default() -> Self {
        Self::STANDARD
    }
}

#[derive(Clone, Copy)]
struct Tick {
    at: u64,
    ready: u32,
    floor: u32,
}

#[derive(Default)]
pub(crate) struct History {
    pub scale_in: ScaleIn,
    ticks: VecDeque<Tick>,
    hosts: HashMap<String, Host>,
    last_sample: Option<u64>,
    strict_since: Option<u64>,
    last_out: Option<u64>,
    last_in: Option<u64>,
}

struct Host {
    epoch: u64,
    process: String,
    seq: u64,
    snapshot: u64,
    ready_since: Option<u64>,
    idle_since: Option<u64>,
}

#[derive(Default)]
pub(crate) struct Fleet<'a> {
    pub ready: u32,
    pub capacity: Resources,
    pub used: Resources,
    pub hosts: Vec<(&'a Sample, Resources)>,
    pub idle: Vec<(&'a Sample, u64, u64)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Spare {
    Insufficient,
    ExistingDrain,
    NewDrain,
}

pub(crate) struct Window {
    pub recovery_complete: bool,
    pub complete: bool,
    pub peak: u32,
    pub floor: u32,
    pub scale_in_due: bool,
    pub scale_out_due: bool,
}

pub(crate) fn idle((_, snap, ledger): &Sample) -> bool {
    let zero = Resources::default();
    ledger.held == zero
        && ledger.allocated == zero
        && ledger.held_estimate == zero
        && snap.allocated == zero
        && snap.pending_start == zero
        && snap.pending_write_bytes == 0
        && snap.pending_exec_events == 0
        && snap.orphan_candidates.unwrap_or(0) == 0
        && snap.event_seq == snap.acked_seq
        && snap.acked_seq == ledger.applied_through
        && snap.sampled_through == snap.event_seq
}

impl History {
    pub fn interrupted(&mut self) {
        self.ticks.clear();
        self.last_sample = None;
        self.strict_since = None;
        self.last_in = None;
        self.last_out = None;
        for host in self.hosts.values_mut() {
            host.ready_since = None;
            host.idle_since = None;
        }
    }

    pub fn fleet<'a>(
        &mut self,
        samples: &'a [Sample],
        region: &str,
        now: u64,
    ) -> Result<Fleet<'a>> {
        let mut runners = HashSet::new();
        let mut instances = HashSet::new();
        let mut fleet = Fleet::default();
        for tuple @ (reg, snap, ledger) in samples {
            if reg.region_id != region
                || reg.vm_instance_id.is_empty()
                || reg.runner_id.is_empty()
                || reg.host_epoch == 0
                || reg.process_id.is_empty()
                || !valid_binary_digest(&reg.binary_digest)
                || !instances.insert(&reg.vm_instance_id)
                || !runners.insert(&reg.runner_id)
                || !reg.sample_matches(snap, ledger, now)
                || snap.heartbeat_seq == 0
                || snap.snapshot_seq == 0
                || [
                    snap.physical.cpu_milli,
                    snap.physical.memory_mib,
                    snap.physical.disk_bytes,
                ]
                .contains(&0)
            {
                return Err("untrusted fleet identity, digest or sample".into());
            }
            let previous = self.hosts.get(&reg.vm_instance_id);
            if previous.is_some_and(|p| {
                reg.host_epoch < p.epoch
                    || reg.host_epoch == p.epoch
                        && (reg.process_id != p.process
                            || snap.heartbeat_seq < p.seq
                            || snap.snapshot_seq < p.snapshot)
            }) {
                return Err("regressed Runner observation".into());
            }
            let same = previous.filter(|h| h.epoch == reg.host_epoch);
            let ready = reg.can_create(snap, ledger, now) && snap.accepting_start;
            let since = |old: Option<u64>| old.unwrap_or(now);
            let ready_since = ready.then(|| since(same.and_then(|h| h.ready_since)));
            let idle_since = (ready && idle(tuple)).then(|| since(same.and_then(|h| h.idle_since)));
            self.hosts.insert(
                reg.vm_instance_id.clone(),
                Host {
                    epoch: reg.host_epoch,
                    process: reg.process_id.clone(),
                    seq: snap.heartbeat_seq,
                    snapshot: snap.snapshot_seq,
                    ready_since,
                    idle_since,
                },
            );
            if let (Some(idle), Some(start)) = (idle_since, ready_since) {
                fleet.idle.push((tuple, idle, start));
            }
            if !ready {
                continue;
            }
            // usage includes system overhead. Logical reservations and the
            // API's oversell factors never enter the physical watermark.
            let pending = Resources {
                disk_bytes: snap.pending_write_bytes,
                ..snap.pending_start
            };
            let used = snap
                .usage
                .checked_add(pending)
                .and_then(|u| u.checked_add(ledger.held_estimate))
                .ok_or("host usage overflow")?;
            fleet.ready = fleet.ready.checked_add(1).ok_or("host count overflow")?;
            fleet.used = fleet.used.checked_add(used).ok_or("usage overflow")?;
            fleet.capacity = fleet
                .capacity
                .checked_add(snap.physical)
                .ok_or("capacity overflow")?;
            fleet.hosts.push((tuple, used));
        }
        self.hosts.retain(|id, _| instances.contains(id));
        fleet
            .idle
            .sort_unstable_by_key(|(sample, idle, _)| (*idle, &sample.0.vm_instance_id));
        Ok(fleet)
    }

    pub fn record(
        &mut self,
        now: u64,
        ready: u32,
        floor: u32,
        spare: Spare,
        last_ready: u64,
        urgent: bool,
    ) -> Window {
        if self
            .last_sample
            .is_some_and(|last| now < last || now - last >= GAP_MS)
        {
            self.interrupted();
        }
        self.last_sample = Some(now);
        if spare == Spare::NewDrain {
            self.strict_since.get_or_insert(now);
        } else {
            self.strict_since = None;
        }
        if spare == Spare::Insufficient {
            self.ticks.clear();
            self.last_in = None;
        } else {
            if let Some(last) = self
                .ticks
                .back_mut()
                .filter(|t| t.at / SAMPLE_MS == now / SAMPLE_MS)
            {
                last.ready = last.ready.max(ready);
                last.floor = last.floor.max(floor);
            } else {
                self.ticks.push_back(Tick {
                    at: now,
                    ready,
                    floor,
                });
            }
            // Retain the predecessor of the boundary for elapsed-time proof.
            while self
                .ticks
                .get(1)
                .is_some_and(|t| now - t.at >= self.scale_in.window_ms)
            {
                self.ticks.pop_front();
            }
        }
        let recovery_complete = self
            .ticks
            .front()
            .is_some_and(|t| now - t.at >= self.scale_in.window_ms)
            && now.saturating_sub(last_ready) >= self.scale_in.window_ms;
        let complete = recovery_complete
            && self
                .strict_since
                .is_some_and(|start| now - start >= self.scale_in.window_ms);
        let due =
            |last: Option<u64>, period: u64| last.is_none_or(|t| now < t || now - t >= period);
        let scale_in_due = complete && due(self.last_in, self.scale_in.decision_ms);
        let scale_out_due = urgent || due(self.last_out, 15_000);
        if scale_in_due {
            self.last_in = Some(now)
        }
        if scale_out_due {
            self.last_out = Some(now)
        }
        Window {
            complete,
            recovery_complete,
            peak: self
                .ticks
                .iter()
                .filter(|t| now - t.at < self.scale_in.rate_ms)
                .map(|t| t.ready)
                .max()
                .unwrap_or(ready),
            floor: self.ticks.iter().map(|t| t.floor).max().unwrap_or(floor),
            scale_in_due,
            scale_out_due,
        }
    }
}
