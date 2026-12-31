use super::{replica::Hosts, score::Pressure};
use crate::{
    Action, Overcommit, now,
    store::{
        operation::{Operation, Target},
        runner::Snapshot,
    },
};
use cp_contracts::{
    redis::{
        Fields, HashRecord,
        native::{RunnerInfo, RunnerLedger, RunnerSnapshot},
    },
    types::{MAX_LUA, Resources},
};
use sha2::{Digest, Sha256};
use uuid::Uuid;

#[derive(PartialEq, Eq)]
pub(super) struct Candidate {
    target: Target,
    pub(super) sampled: u64,
    expires: u64,
    create: bool,
    start: bool,
    physical: Resources,
    available: Resources,
    pub(super) score: u8,
    capabilities: Vec<String>,
}

fn field(fields: &Fields, name: &str) -> Option<u64> {
    fields.get(name)?.parse().ok().filter(|v| *v <= MAX_LUA)
}

impl Candidate {
    pub fn sample(s: Snapshot, overcommit: Overcommit) -> Option<Self> {
        let hb = &s.sample;
        let reg = &s.registration;
        let host = s.host;
        let info = RunnerInfo::read(reg).ok()?;
        info.check_identity(&info.project_id, &info.region_id)
            .ok()?;
        let sample = RunnerSnapshot::read(hb).ok()?;
        let ledger = RunnerLedger::read(&s.ledger).ok()?;
        let at = now();
        if !info.sample_matches(&sample, &ledger, at)
            || field(reg, "last_heartbeat")? != sample.heartbeat_seq
            || info.route_until_ms != sample.heartbeat_valid_until_ms
            || info.route_until_ms <= at
            || info.tag != "default"
            || info.draining
            || host.control.retiring
            || sample.retiring
            || sample.retired
            || hb.get("capabilities")? != reg.get("capabilities")?
            || field(hb, "draining")? != 0
            || sample.pending_write_bytes != 0
        {
            return None;
        }
        // Startup estimates belong to the physical sample. The logical
        // budget includes the same work exactly once, as held or allocated.
        let budget = |total: u64, reserved, overhead, allocated: u64, held, bps: u32| {
            let net = total.saturating_sub(reserved).saturating_sub(overhead);
            let limit = u128::from(net) * u128::from(bps) / 10_000;
            if limit > u128::from(MAX_LUA) {
                return None;
            }
            let limit = limit as u64;
            let used = allocated.checked_add(held)?;
            Some((
                limit.saturating_sub(used),
                used as f64 / limit.max(1) as f64,
            ))
        };
        let (free_cpu, cpu_usage) = budget(
            info.physical.cpu_milli,
            sample.reserved.cpu_milli,
            sample.host_overhead.cpu_milli,
            ledger.allocated.cpu_milli,
            ledger.held.cpu_milli,
            overcommit.cpu_bps,
        )?;
        let (free_mem, mem_usage) = budget(
            info.physical.memory_mib,
            sample.reserved.memory_mib,
            sample.host_overhead.memory_mib,
            ledger.allocated.memory_mib,
            ledger.held.memory_mib,
            overcommit.memory_bps,
        )?;
        let pressure = Pressure {
            cpu: sample.usage.cpu_milli as f64 / info.physical.cpu_milli as f64,
            memory: sample.usage.memory_mib as f64 / info.physical.memory_mib as f64,
            disk: sample.usage.disk_bytes as f64 / info.physical.disk_bytes as f64,
            load_per_core: field(hb, "cpu_load_avg")? as f64 / 1000.,
        };
        Some(Self {
            capabilities: info.capabilities,
            target: Target {
                runner: host.id,
                process: host.process,
                stream: host.position.stream_epoch,
                ledger: host.position.ledger_epoch,
                acked_before: host.position.acked_seq,
                revision: ledger.revision,
                heartbeat: sample.heartbeat_seq,
                policy_version: ledger.policy_version,
                control_rev: host.control.control_version,
                hold: String::new(),
                token: String::new(),
            },
            sampled: sample.heartbeat_at_ms,
            expires: info.route_until_ms,
            create: sample.accepting_create,
            start: sample.accepting_start,
            physical: info.physical,
            available: Resources {
                cpu_milli: free_cpu,
                memory_mib: free_mem,
                disk_bytes: 0,
            },
            score: pressure.score(cpu_usage, mem_usage, field(&s.ledger, "holds")?),
        })
    }

    fn current(&self, at: u64) -> bool {
        self.sampled <= at && at < self.expires
    }

    fn fits(&self, need: Resources) -> bool {
        self.physical.cpu_milli > need.cpu_milli
            && self.physical.memory_mib > need.memory_mib
            && self.available.cpu_milli >= need.cpu_milli
            && self.available.memory_mib >= need.memory_mib
    }
}

pub(super) fn targets(
    hosts: &Hosts,
    op: &Operation,
    min: u8,
    policy_version: Option<u64>,
) -> Vec<Target> {
    let Some(policy_version) = policy_version else {
        return Vec::new();
    };
    let at = now();
    let ready = |c: &Candidate| {
        c.current(at)
            && policy_version >= c.target.policy_version
            && op
                .required_caps
                .iter()
                .all(|cap| c.capabilities.contains(cap))
    };
    // A stopped Box already has an owner. Only Create competes for headroom.
    if op.action == Action::Start {
        let Some(host) = hosts.get(&op.runner).filter(|c| c.start && ready(c)) else {
            return Vec::new();
        };
        let mut target = host.target.clone();
        target.policy_version = policy_version;
        return vec![target];
    }
    if op.action != Action::Create {
        return Vec::new();
    }
    let mut best = Vec::with_capacity(4);
    for c in hosts.values() {
        if !c.create || c.score < min || !c.fits(op.amount) || !ready(c) {
            continue;
        }
        let tie = Sha256::new()
            .chain_update(&op.id)
            .chain_update(&c.target.runner)
            .finalize();
        best.push(((c.score, tie), &c.target));
        best.sort_unstable_by_key(|c| std::cmp::Reverse(c.0));
        best.truncate(3);
    }
    best.into_iter()
        .map(|(_, t)| {
            let mut target = t.clone();
            target.policy_version = policy_version;
            target.hold = Uuid::new_v4().to_string();
            target.token = Uuid::new_v4().to_string();
            target
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn physical_limits_are_strict_but_logical_limits_are_inclusive() {
        let need = Resources {
            cpu_milli: 4000,
            memory_mib: 8192,
            disk_bytes: 20 << 30,
        };
        let mut candidate = Candidate {
            target: Target {
                runner: "r".into(),
                process: "p".into(),
                stream: 1,
                ledger: 1,
                acked_before: 0,
                revision: 1,
                heartbeat: 1,
                policy_version: 1,
                control_rev: 1,
                hold: String::new(),
                token: String::new(),
            },
            sampled: 10,
            expires: 60_010,
            create: true,
            start: true,
            score: 80,
            capabilities: Vec::new(),
            physical: Resources {
                cpu_milli: 8000,
                memory_mib: 16384,
                disk_bytes: 4 << 30,
            },
            available: Resources {
                disk_bytes: 0,
                ..need
            },
        };
        assert!(candidate.current(60_009));
        assert!(!candidate.current(60_010));
        assert!(!candidate.current(9));
        assert!(!candidate.current(60_011));
        assert!(candidate.fits(need));
        candidate.available.memory_mib -= 1;
        assert!(!candidate.fits(need));
        candidate.available = need;
        candidate.physical.cpu_milli = need.cpu_milli;
        assert!(!candidate.fits(need));
        candidate.physical.cpu_milli += 1;
        candidate.physical.memory_mib = need.memory_mib;
        assert!(!candidate.fits(need));
    }
}
