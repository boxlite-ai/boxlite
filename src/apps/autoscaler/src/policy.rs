//! P1 regional decisions. Inputs are complete, already reconciled inventories.
//! A pending machine can cover demand once, including a late delivery, but
//! only a registered and accepting machine counts towards the ready floor.
use crate::{
    Result, Sample, Waiting, eligible,
    gcp::Budget,
    observations::{Fleet, History, ScaleIn, Spare},
    solver::{Placement, Problem, vector},
    sub_floor,
};
use cp_contracts::{scheduling::OrganizationQuota, types::Resources};
use std::cmp::Reverse;

#[derive(Default, Clone, Copy, Debug)]
pub struct Limits {
    pub min: u32,
    pub max: u32,
    /// All extant VMs, even if unhealthy or draining.
    pub existing: u32,
    /// In-flight requests absent from inventory, deduplicated by instance.
    pub unseen: u32,
    /// Maximum active manual floor and preheat target.
    pub floor: u32,
    pub takeover: Option<u32>,
    pub paused: bool,
    pub pause_in: bool,
    pub unknown: bool,
    pub last_ready_ms: u64,
    pub recovering: u32,
    pub reclaimed: u32,
    /// Confirmed Hyperdisk growth is possible within the delivery deadline.
    pub grow_disk: bool,
    /// Restrict an isolated test run to one new VM after the previous step settles.
    pub single_step: bool,
}

#[derive(Debug, Clone)]
pub struct Pending {
    pub physical: Resources,
    pub capabilities: Vec<String>,
    pub count: u32,
    pub on_time: u32,
}

pub struct Input<'a> {
    pub now_ms: u64,
    pub region: &'a str,
    pub samples: &'a [Sample],
    pub waiting: &'a [Waiting],
    pub grants: &'a [OrganizationQuota],
    pub limits: Limits,
    pub budget: &'a Budget,
    pub pending: &'a [Pending],
}

#[derive(Debug, serde::Serialize)]
pub struct Decision {
    /// In the same order as the supplied budget candidates.
    pub add: Vec<u32>,
    pub drain: Vec<String>,
    pub can_remove: Vec<String>,
    pub can_finish: bool,
    pub rebound: bool,
    pub window_ready: bool,
    pub recovery_window_ready: bool,
    pub grow_bytes: u64,
    pub ready: u32,
    pub eligible: usize,
    pub queued: Resources,
    pub used: Resources,
    pub capacity: Resources,
    /// Deadline shortfall, including capacity expected to be late.
    pub shortfall: Resources,
    pub floor_shortfall: u32,
    pub uncovered: Resources,
    pub missing: u32,
    pub unplaced: usize,
    pub method: &'static str,
}

pub struct Engine {
    history: History,
    reserve_bps: u64,
}

impl Default for Engine {
    fn default() -> Self {
        Self {
            history: History::default(),
            reserve_bps: 3000,
        }
    }
}

fn product(size: Resources, n: u32) -> Result<Resources> {
    let mul = |x: u64| x.checked_mul(n.into()).ok_or("pending capacity overflow");
    Ok(Resources {
        cpu_milli: mul(size.cpu_milli)?,
        memory_mib: mul(size.memory_mib)?,
        disk_bytes: mul(size.disk_bytes)?,
    })
}

pub(crate) fn shrink_safe(used: Resources, total: Resources, strict: bool) -> bool {
    vector(used).into_iter().zip(vector(total)).all(|(u, t)| {
        let occupied = u128::from(u) * 5;
        let allowed = u128::from(t) * 3;
        if strict {
            occupied < allowed
        } else {
            occupied <= allowed
        }
    })
}

impl Engine {
    pub fn with_reserve_ratio(ratio: f64) -> Result<Self> {
        if !(0.0..0.4).contains(&ratio) {
            return Err("expansion watermark must be below 40%".into());
        }
        Ok(Self {
            reserve_bps: (ratio * 10_000.).round() as u64,
            ..Default::default()
        })
    }

    pub(crate) fn configured(ratio: f64, scale_in: ScaleIn) -> Result<Self> {
        let mut engine = Self::with_reserve_ratio(ratio)?;
        engine.history.scale_in = scale_in;
        Ok(engine)
    }

    /// Call when any source, even an empty page, could not be trusted.
    pub fn interrupted(&mut self) {
        self.history.interrupted()
    }

    pub async fn decide(&mut self, input: Input<'_>) -> Result<Decision> {
        let decision = self.evaluate(input).await;
        if decision.is_err() {
            self.interrupted()
        }
        decision
    }

    async fn evaluate(&mut self, input: Input<'_>) -> Result<Decision> {
        let Input {
            now_ms,
            region,
            samples,
            waiting,
            grants,
            limits: l,
            budget,
            pending,
        } = input;
        if l.min > l.max
            || samples.len() > l.existing as usize
            || budget
                .candidates
                .iter()
                .any(|c| c.cost == 0 || vector(c.physical).contains(&0))
        {
            return Err("inconsistent pool bounds, inventory or machine specification".into());
        }
        let fleet = self.history.fleet(samples, region, now_ms)?;
        let mut requests =
            eligible(now_ms, region, waiting, grants).ok_or("incomplete queue or grants")?;
        let eligible = requests.len();
        requests.sort_unstable_by_key(|op| Reverse((op.required_caps.len(), vector(op.requested))));
        let mut placement = Placement::default();
        for ((info, _, _), used) in &fleet.hosts {
            placement.push(
                info.physical,
                &info.capabilities,
                sub_floor(info.physical, *used),
            );
        }
        let occupied = l
            .existing
            .checked_add(l.unseen)
            .ok_or("occupied count overflow")?;
        let mut on_time = fleet.capacity;
        let mut covered = fleet.capacity;
        let mut soon = fleet.ready;
        let mut committed = fleet.ready;
        for p in pending {
            committed = committed
                .checked_add(p.count)
                .ok_or("pending count overflow")?;
            if p.on_time > p.count || committed > occupied || vector(p.physical).contains(&0) {
                return Err("invalid or duplicate pending coverage".into());
            }
            soon += p.on_time;
            on_time = on_time
                .checked_add(product(p.physical, p.on_time)?)
                .ok_or("deadline capacity overflow")?;
            covered = covered
                .checked_add(product(p.physical, p.count)?)
                .ok_or("coverage overflow")?;
            for _ in 0..(p.count as usize).min(eligible) {
                placement.push(p.physical, &p.capabilities, p.physical);
            }
        }
        let floor = l.takeover.unwrap_or(l.floor).clamp(l.min, l.max);
        let mut problem = Problem {
            budget,
            minimum: floor.saturating_sub(committed),
            need: Resources::default(),
            slots: l.max.saturating_sub(occupied),
            queue: vec![],
        };
        let mut queued = Resources::default();
        let mut unsupported = 0;
        for op in requests {
            if !placement.place(op) {
                if !problem.supported(op) {
                    unsupported += 1;
                    continue;
                }
                problem.queue.push(op);
            }
            queued = queued.checked_add(op.requested).ok_or("queue overflow")?;
        }
        let expected = fleet.used.checked_add(queued).ok_or("demand overflow")?;
        let target = |n: u64| {
            u64::try_from((u128::from(n) * 10_000).div_ceil(u128::from(10_000 - self.reserve_bps)))
        };
        let desired = Resources {
            cpu_milli: target(expected.cpu_milli)?,
            memory_mib: target(expected.memory_mib)?,
            disk_bytes: target(expected.disk_bytes)?,
        };
        let deficit = sub_floor(desired, covered);
        let urgent = !problem.queue.is_empty() || (eligible > 0 && deficit != Resources::default());
        let shrink_allowed = !l.paused
            && !l.unknown
            && eligible == 0
            && pending.is_empty()
            && l.unseen == 0
            && samples.len() == l.existing as usize;
        // Starting a drain needs strictly more than 40% spare. The trial
        // may leave exactly 40% after fencing. That still proves the same
        // operation safe, but cannot authorize another drain.
        let spare = if !shrink_allowed || l.pause_in || l.takeover.is_some() {
            Spare::Insufficient
        } else if shrink_safe(fleet.used, fleet.capacity, true) {
            Spare::NewDrain
        } else if l.recovering > 0 && shrink_safe(fleet.used, fleet.capacity, false) {
            Spare::ExistingDrain
        } else {
            Spare::Insufficient
        };
        let window =
            self.history
                .record(now_ms, fleet.ready, floor, spare, l.last_ready_ms, urgent);
        let can_finish = shrink_allowed
            && fleet.ready >= window.floor
            && shrink_safe(fleet.used, fleet.capacity, false);
        let mut can_remove = vec![];
        let mut drain = vec![];
        if can_finish {
            can_remove = removable(&fleet, window.floor, now_ms, None);
            let scale_in = self.history.scale_in;
            if window.scale_in_due {
                let rate = (window.peak / 10)
                    .max(scale_in.minimum_budget)
                    .saturating_sub(l.reclaimed)
                    .saturating_sub(l.recovering);
                drain = removable(&fleet, window.floor, now_ms, Some((rate, scale_in)));
            }
        }
        let grow_bytes = if l.grow_disk
            && fleet.ready > 0
            && !l.paused
            && window.scale_out_due
            && l.takeover.is_none()
            && problem.minimum == 0
            && problem.queue.is_empty()
            && deficit.cpu_milli == 0
            && deficit.memory_mib == 0
        {
            deficit.disk_bytes
        } else {
            0
        };
        if l.takeover.is_none() {
            problem.need = deficit;
        } else {
            problem.queue.clear();
            problem.slots = problem.slots.min(problem.minimum);
        }
        if l.paused || grow_bytes > 0 || !window.scale_out_due {
            problem.slots = 0;
        }
        if l.single_step {
            let settled = !l.unknown
                && pending.is_empty()
                && l.unseen == 0
                && l.recovering == 0
                && fleet.ready == l.existing
                && (l.last_ready_ms == 0 || now_ms.saturating_sub(l.last_ready_ms) >= 15_000);
            problem.slots = problem.slots.min(u32::from(settled));
        }
        let (plan, method) = problem.solve().await?;
        Ok(Decision {
            add: plan.counts,
            drain,
            can_remove,
            can_finish,
            rebound: eligible > 0
                || fleet.ready < floor
                || !shrink_safe(fleet.used, fleet.capacity, false),
            window_ready: window.complete,
            recovery_window_ready: window.recovery_complete,
            grow_bytes,
            ready: fleet.ready,
            eligible,
            queued,
            used: fleet.used,
            capacity: fleet.capacity,
            shortfall: sub_floor(desired, on_time),
            floor_shortfall: floor.saturating_sub(soon),
            uncovered: plan.unmet,
            missing: plan.missing,
            unplaced: unsupported + plan.unplaced,
            method,
        })
    }
}

/// Manual candidates are evaluated independently. Automatic candidates are
/// subtracted cumulatively in longest-idle-first order.
fn removable(fleet: &Fleet<'_>, floor: u32, now: u64, rate: Option<(u32, ScaleIn)>) -> Vec<String> {
    let mut selected = vec![];
    let mut capacity = fleet.capacity;
    let mut ready = fleet.ready;
    for ((reg, _, _), idle, since) in &fleet.idle {
        if ready <= floor || rate.is_some_and(|(n, _)| selected.len() >= n as usize) {
            break;
        }
        if rate.is_some_and(|(_, timing)| {
            now.saturating_sub(*since) < timing.ready_ms
                || now.saturating_sub(*idle) < timing.idle_ms
        }) {
            continue;
        }
        let Some(left) = capacity.checked_sub(reg.physical) else {
            continue;
        };
        if shrink_safe(fleet.used, left, false) {
            selected.push(reg.vm_instance_id.clone());
            if rate.is_some() {
                capacity = left;
                ready -= 1;
            }
        }
    }
    selected
}

#[cfg(test)]
mod tests;
