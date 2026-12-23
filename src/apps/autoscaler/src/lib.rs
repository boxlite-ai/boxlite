//! Regional controller for the next pool. Only the example seeds test fixtures.
pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
use cp_contracts::{runner::*, scheduling::*, types::Resources};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Waiting {
    pub pod: String,
    pub deadline_ms: u64,
    pub operation: CreateOperation,
}
#[derive(Debug, PartialEq, Eq)]
pub struct Demand {
    pub count: usize,
    pub resources: Resources,
}

/// The three existing environments retain their original resource names.
fn namespace(env: &str) -> String {
    if env == "ultra" {
        env.to_owned()
    } else {
        format!("cp-{env}")
    }
}

pub mod admin;
pub mod drain;
pub mod gcp;
pub mod leader_election;
mod observations;
pub mod plan_store;
pub mod policy;
mod reconcile;
pub mod runtime;
pub mod service;
mod solver;
pub mod valkey_source;

pub fn effective(
    now: u64,
    region: &str,
    rows: &[Waiting],
    grants: &[OrganizationQuota],
) -> Option<Demand> {
    let operations = eligible(now, region, rows, grants)?;
    Some(Demand {
        count: operations.len(),
        resources: operations
            .into_iter()
            .try_fold(Resources::default(), |sum, op| {
                sum.checked_add(op.requested)
            })?,
    })
}

fn eligible<'a>(
    now: u64,
    region: &str,
    rows: &'a [Waiting],
    grants: &[OrganizationQuota],
) -> Option<Vec<&'a CreateOperation>> {
    let mut remaining = HashMap::new();
    for grant in grants {
        let slice = (&grant.org_id, &grant.slice_id);
        if remaining
            .insert(slice, (grant.available(), grant.queued_count))
            .is_some()
        {
            return None;
        }
    }
    let mut total = Vec::new();
    let mut seen = HashMap::new();
    for row in rows {
        let op = &row.operation;
        if let Some(previous) = seen.insert((&op.org_id, &op.operation_id), row) {
            if previous.operation != *op
                || previous.pod != row.pod
                || previous.deadline_ms != row.deadline_ms
            {
                return None;
            }
            continue;
        }
        if op.phase != "queued" {
            continue;
        }
        if op.deadline_ms != Some(row.deadline_ms)
            || op.pod_uid.as_ref() != Some(&row.pod)
            || op.enqueued_ms? > now
        {
            return None;
        }
        let (available, count) = remaining.get_mut(&(&op.org_id, &op.slice_id))?;
        *count = count.checked_sub(1)?;
        if !op.waiting(&row.pod, now)
            || *available == 0
            || !op.allowed_regions.iter().any(|r| r == region)
        {
            continue;
        }
        *available -= 1;
        total.push(op);
    }
    remaining
        .values()
        .all(|(_, count)| *count == 0)
        .then_some(total)
}

pub type Sample = (RunnerInfo, RunnerSnapshot, RunnerLedger);
#[derive(Debug, PartialEq, Eq)]
pub struct Capacity {
    pub deficit: Resources,
    pub missing_hosts: u32,
    pub complete: bool,
}

pub fn assess(
    now: u64,
    region: &str,
    samples: &[Sample],
    demand: &Demand,
    machine: Resources,
) -> Option<Capacity> {
    let mut free = Resources::default();
    let mut complete = true;
    let mut seen = HashSet::new();
    for (i, s, l) in samples {
        if i.region_id != region || !seen.insert(&i.runner_id) {
            return None;
        }
        if !i.sample_matches(s, l, now) {
            complete = false;
            continue;
        }
        if !i.can_create(s, l, now) {
            continue;
        }
        let mut used = s
            .usage
            .checked_add(s.pending_start)?
            .checked_add(s.reserved)?
            .checked_add(s.host_overhead)?
            .checked_add(l.held_estimate)?;
        used.disk_bytes = used.disk_bytes.checked_add(s.pending_write_bytes)?;
        free = free.checked_add(sub_floor(i.physical, used))?;
    }
    let deficit = sub_floor(demand.resources, free);
    let count = [
        (deficit.cpu_milli, machine.cpu_milli),
        (deficit.memory_mib, machine.memory_mib),
        (deficit.disk_bytes, machine.disk_bytes),
    ]
    .into_iter()
    .map(|(need, size)| {
        if size > 0 {
            Some(need.div_ceil(size))
        } else {
            None
        }
    })
    .collect::<Option<Vec<_>>>()?
    .into_iter()
    .max()?;
    Some(Capacity {
        deficit,
        missing_hosts: count.try_into().ok()?,
        complete,
    })
}
fn sub_floor(a: Resources, b: Resources) -> Resources {
    Resources {
        cpu_milli: a.cpu_milli.saturating_sub(b.cpu_milli),
        memory_mib: a.memory_mib.saturating_sub(b.memory_mib),
        disk_bytes: a.disk_bytes.saturating_sub(b.disk_bytes),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use cp_contracts::samples::*;
    #[test]
    fn expiry_cancellation_holds_and_incomplete_pages() {
        let mut rows: Vec<_> = (0..10)
            .map(|i| Waiting {
                pod: "api".into(),
                operation: queued(i, 0),
                deadline_ms: 1000,
            })
            .collect();
        rows.push(rows[1].clone());
        let count = |rows: &[Waiting], g| effective(10, "us-east5", rows, &[g]).map(|d| d.count);
        assert_eq!(count(&rows, quota()), Some(5));
        assert_eq!(count(&rows[..9], quota()), None);
        assert_eq!(
            count(
                &rows,
                OrganizationQuota {
                    used: 15,
                    ..quota()
                }
            ),
            Some(0)
        );
        rows[0].operation.phase = "cancelled".into();
        rows[2].operation.quota_hold_id = Some("hold".into());
        rows[3].operation.deadline_ms = Some(10);
        rows[3].deadline_ms = 10;
        assert_eq!(
            count(
                &rows,
                OrganizationQuota {
                    org_limit: None,
                    queued_count: 9,
                    ..quota()
                }
            ),
            Some(7)
        );
        rows[1].operation.op_rev += 1;
        assert_eq!(count(&rows, quota()), None);
    }
    #[test]
    fn sample_and_epoch_must_match() {
        let mut sample = host(1, State::Ready);
        let d = Demand {
            count: 1,
            resources: unit(),
        };
        let check = |s: Sample| assess(2, "us-east5", &[s], &d, unit()).unwrap();
        assert_eq!(check(sample.clone()).missing_hosts, 0);
        sample.1.host_overhead = sample.0.physical;
        assert_eq!(check(sample.clone()).missing_hosts, 1);
        sample.2.stream_epoch += 1;
        assert!(!check(sample).complete);
        assert_eq!(check(host(1, State::Draining)).missing_hosts, 1);
        assert_eq!(check(host(1, State::Full)).missing_hosts, 1);
    }
}

#[cfg(test)]
mod contract_cases {
    use super::*;
    use cp_contracts::samples::*;
    #[test]
    fn fifty_queue_rows_share_ten_credits_and_stale_control_blocks_drain() {
        let rows = (0..50)
            .map(|i| Waiting {
                pod: "api".into(),
                deadline_ms: 1000,
                operation: queued(i, 0),
            })
            .collect::<Vec<_>>();
        let grant = OrganizationQuota {
            granted: 20,
            used: 10,
            queued_count: 50,
            ..quota()
        };
        let demand = effective(20, "us-east5", &rows, &[grant]).unwrap();
        assert_eq!(demand.count, 10);
        assert_eq!(demand.resources.cpu_milli, 10000);
        let (i, mut s, l) = host(1, State::Draining);
        assert!(i.drained_sample(&s, &l, 2));
        assert!(!i.drained_sample(&s, &l, s.heartbeat_valid_until_ms));
        s.applied_control_rev = Some(0);
        assert!(!i.drain_confirmed(&s, 2));
        s.applied_control_rev = Some(1);
        s.host_epoch += 1;
        assert!(!i.drain_confirmed(&s, 2));
    }
}
