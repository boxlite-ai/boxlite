use super::score::Pressure;
use crate::{
    Action, Overcommit, now,
    store::{
        operation::{Operation, Target},
        runner::Snapshot,
    },
};
use cp_contracts::{
    redis::Fields,
    types::{MAX_LUA, Resources},
};
use serde_json::Value;
use sha2::{Digest, Sha256};
use uuid::Uuid;

#[derive(PartialEq, Eq)]
pub(super) struct Candidate {
    target: Target,
    sampled: u64,
    create: bool,
    start: bool,
    physical: Resources,
    available: Resources,
    score: u8,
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
        if reg.get("last_heartbeat")? != hb.get("heartbeat_seq")?
            || field(reg, "route_until_ms")? != field(hb, "heartbeat_ts")? + 60_000
            || reg.get("tag")? != "default"
            || host.control.draining
            || host.control.retiring
            || hb.get("runner_id")? != &host.id
            || hb.get("runner_process_id")? != &host.process
            || hb.get("region_id")? != reg.get("region_id")?
            || hb.get("capabilities")? != reg.get("capabilities")?
            || field(hb, "stream_epoch")? != host.position.stream_epoch
            || field(hb, "draining")? != 0
            || field(hb, "retiring")? != 0
            || field(hb, "acked_seq")? > host.position.acked_seq
        {
            return None;
        }
        let health: Vec<Value> = serde_json::from_str(hb.get("service_health")?).ok()?;
        if !["runtime", "disk"].iter().all(|name| {
            health
                .iter()
                .any(|v| v["service_name"] == *name && v["healthy"] == true)
        }) {
            return None;
        }
        let budget = |dimension: &str, bps: u32| {
            let physical = format!("physical_{dimension}");
            let total = field(reg, &physical)?;
            if field(hb, &physical)? != total {
                return None;
            }
            let net = total
                .saturating_sub(field(hb, &format!("reserved_{dimension}"))?)
                .saturating_sub(field(hb, &format!("host_overhead_{dimension}"))?);
            let limit = u128::from(net) * u128::from(bps) / 10_000;
            if limit > u128::from(MAX_LUA) {
                return None;
            }
            let limit = limit as u64;
            let used = field(&s.ledger, &format!("allocated_{dimension}"))?
                + field(&s.ledger, &format!("held_{dimension}"))?;
            Some((
                total,
                limit.saturating_sub(used),
                used as f64 / limit.max(1) as f64,
            ))
        };
        let (cpu, free_cpu, cpu_usage) = budget("cpu_milli", overcommit.cpu_bps)?;
        let (mem, free_mem, mem_usage) = budget("mem_mib", overcommit.memory_bps)?;
        let disk = field(hb, "disk_total_bytes")?;
        if disk == 0 {
            return None;
        }
        let pressure = Pressure {
            cpu: field(hb, "cpu_util_pct")? as f64 / 100.,
            memory: field(hb, "mem_util_pct")? as f64 / 100.,
            disk: field(hb, "disk_used_bytes")? as f64 / disk as f64,
            load_per_core: field(hb, "cpu_load_avg")? as f64 / 1000.,
        };
        Some(Self {
            capabilities: serde_json::from_str(reg.get("capabilities")?).ok()?,
            target: Target {
                runner: host.id,
                process: host.process,
                stream: host.position.stream_epoch,
                ledger: host.ledger,
                acked_before: host.position.acked_seq,
                revision: field(&s.ledger, "revision")?,
                heartbeat: field(hb, "heartbeat_seq")?,
                policy_version: 0,
                control_rev: host.control.control_version,
                hold: String::new(),
                token: String::new(),
            },
            sampled: field(hb, "heartbeat_ts")?,
            create: field(hb, "accepting_create")? == 1,
            start: field(hb, "accepting_start")? == 1,
            physical: Resources {
                cpu_milli: cpu,
                memory_mib: mem,
                disk_bytes: 0,
            },
            available: Resources {
                cpu_milli: free_cpu,
                memory_mib: free_mem,
                disk_bytes: 0,
            },
            score: pressure.score(cpu_usage, mem_usage, field(&s.ledger, "holds")?),
        })
    }

    fn fits(&self, need: Resources, at: u64) -> bool {
        self.sampled <= at
            && at - self.sampled < 60_000
            && self.physical.cpu_milli > need.cpu_milli
            && self.physical.memory_mib > need.memory_mib
            && self.available.cpu_milli >= need.cpu_milli
            && self.available.memory_mib >= need.memory_mib
    }
}

pub(super) fn rank<'a>(
    candidates: impl Iterator<Item = &'a Candidate>,
    op: &Operation,
    min: u8,
    policy_version: Option<u64>,
) -> Vec<Target> {
    let Some(policy_version) = policy_version else {
        return Vec::new();
    };
    let at = now();
    let mut best = Vec::with_capacity(4);
    for c in candidates {
        let eligible = match op.action {
            Action::Start => c.start && c.target.runner == op.runner,
            Action::Create => c.create && c.score >= min,
            _ => false,
        };
        if !eligible
            || !c.fits(op.amount, at)
            || !op
                .required_caps
                .iter()
                .all(|cap| c.capabilities.contains(cap))
        {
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
            if op.action == Action::Create {
                target.hold = Uuid::new_v4().to_string();
                target.token = Uuid::new_v4().to_string();
            }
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
        assert!(candidate.fits(need, 60_009));
        assert!(!candidate.fits(need, 60_010));
        assert!(!candidate.fits(need, 9));
        assert!(!candidate.fits(need, 60_011));
        candidate.available.memory_mib -= 1;
        assert!(!candidate.fits(need, 10));
        candidate.available = need;
        candidate.physical.cpu_milli = need.cpu_milli;
        assert!(!candidate.fits(need, 10));
        candidate.physical.cpu_milli += 1;
        candidate.physical.memory_mib = need.memory_mib;
        assert!(!candidate.fits(need, 10));
    }
}
