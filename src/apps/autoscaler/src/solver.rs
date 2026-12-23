//! Continuous answers are suggestions. Only exact integer arithmetic consumes
//! the shared quota vector and determines what may be submitted.
use crate::{
    Result,
    gcp::{Budget, Candidate},
    sub_floor,
};
use cp_contracts::{scheduling::CreateOperation, types::Resources};
use std::{collections::HashMap, process::Stdio, time::Duration};
use tokio::{io::AsyncWriteExt, process::Command};

pub(crate) fn vector(r: Resources) -> [u64; 3] {
    [r.cpu_milli, r.memory_mib, r.disk_bytes]
}

#[derive(Clone)]
struct Bin<'a> {
    physical: Resources,
    caps: &'a [String],
    free: Resources,
}
fn compatible(size: Resources, caps: &[String], op: &CreateOperation) -> bool {
    size.cpu_milli > op.requested.cpu_milli
        && size.memory_mib > op.requested.memory_mib
        && size.disk_bytes >= op.requested.disk_bytes
        && op.required_caps.iter().all(|cap| caps.contains(cap))
}

#[derive(Clone, Default)]
pub(crate) struct Placement<'a> {
    bins: Vec<Bin<'a>>,
    cursors: HashMap<([u64; 3], &'a [String]), usize>,
}
impl<'a> Placement<'a> {
    pub fn push(&mut self, physical: Resources, caps: &'a [String], free: Resources) {
        self.bins.push(Bin {
            physical,
            caps,
            free,
        })
    }
    pub fn place(&mut self, op: &'a CreateOperation) -> bool {
        // Bins only shrink or append. Earlier failures for this exact shape
        // cannot become feasible again within the trial.
        let cursor = self
            .cursors
            .entry((vector(op.requested), &op.required_caps))
            .or_default();
        while let Some(bin) = self.bins.get_mut(*cursor) {
            if let Some(next) = bin.free.checked_sub(op.requested)
                && compatible(bin.physical, bin.caps, op)
            {
                bin.free = next;
                return true;
            }
            *cursor += 1;
        }
        false
    }
}

pub(crate) struct Problem<'a> {
    pub budget: &'a Budget,
    pub need: Resources,
    pub minimum: u32,
    pub slots: u32,
    pub queue: Vec<&'a CreateOperation>,
}
pub(crate) struct Plan {
    pub counts: Vec<u32>,
    pub unmet: Resources,
    pub missing: u32,
    pub unplaced: usize,
    cost: u128,
}

impl Plan {
    fn rank(&self) -> (usize, u32, u128, u128) {
        (
            self.unplaced,
            self.missing,
            vector(self.unmet).into_iter().map(u128::from).sum(),
            self.cost,
        )
    }
}

impl<'a> Problem<'a> {
    pub fn supported(&self, op: &CreateOperation) -> bool {
        self.budget
            .candidates
            .iter()
            .any(|m| compatible(m.physical, &m.capabilities, op))
    }

    pub async fn solve(&self) -> Result<(Plan, &'static str)> {
        let mut available = self
            .budget
            .candidates
            .iter()
            .filter(|c| self.budget.limit(c) > 0);
        if self.slots == 0
            || (self.queue.is_empty() && self.need == Resources::default() && self.minimum == 0)
            || available.next().is_none()
        {
            return Ok((self.empty(), "idle"));
        }
        let mut types = self
            .budget
            .candidates
            .iter()
            .filter(|c| self.budget.limit(c) > 0);
        let machine = &types.next().unwrap().machine;
        if types.all(|c| c.machine == *machine) {
            return Ok((self.trial(None, true)?, "direct"));
        }
        let solution = tokio::time::timeout(Duration::from_secs(2), self.glop())
            .await
            .ok()
            .and_then(Result::ok);
        self.correct(solution.as_deref())
    }

    fn empty(&self) -> Plan {
        Plan {
            counts: vec![0; self.budget.candidates.len()],
            unmet: self.need,
            missing: self.minimum,
            unplaced: self.queue.len(),
            cost: 0,
        }
    }

    fn correct(&self, continuous: Option<&[f64]>) -> Result<(Plan, &'static str)> {
        let mut best = self.trial(None, false)?;
        let cheap = self.trial(None, true)?;
        if cheap.rank() < best.rank() {
            best = cheap;
        }
        let mut method = "greedy";
        if let Some(solution) = continuous
            && solution.len() == self.budget.candidates.len()
            && solution
                .iter()
                .all(|&x| x.is_finite() && x >= 0.0 && x <= f64::from(self.slots))
            && let Ok(plan) = self.trial(Some(solution), false)
            && plan.rank() <= best.rank()
        {
            method = "glop";
            best = plan;
        }
        Ok((best, method))
    }

    fn trial(&self, seed: Option<&[f64]>, cheap: bool) -> Result<Plan> {
        let mut remaining = self.budget.clone();
        let mut plan = self.empty();
        let mut slots = self.slots;
        let mut placement = Placement::default();
        let add = |i: usize,
                   n: u32,
                   plan: &mut Plan,
                   budget: &mut Budget,
                   slots: &mut u32,
                   bins: &mut Placement<'a>|
         -> Result<()> {
            let candidate = &self.budget.candidates[i];
            if n > *slots || n > budget.limit(candidate) {
                return Err("unsafe integer assignment".into());
            }
            budget.reserve(candidate, n)?;
            *slots -= n;
            plan.counts[i] += n;
            plan.cost += u128::from(candidate.cost) * u128::from(n);
            plan.missing = plan.missing.saturating_sub(n);
            let scale = |value: u64| value.saturating_mul(n.into());
            let size = candidate.physical;
            plan.unmet = sub_floor(
                plan.unmet,
                Resources {
                    cpu_milli: scale(size.cpu_milli),
                    memory_mib: scale(size.memory_mib),
                    disk_bytes: scale(size.disk_bytes),
                },
            );
            for _ in 0..n.min(u32::try_from(plan.unplaced).unwrap_or(u32::MAX)) {
                bins.push(size, &candidate.capabilities, size);
            }
            Ok(())
        };
        if let Some(seed) = seed {
            for (i, x) in seed.iter().enumerate() {
                if *x >= 1.0 {
                    add(
                        i,
                        x.floor() as u32,
                        &mut plan,
                        &mut remaining,
                        &mut slots,
                        &mut placement,
                    )?
                }
            }
        }
        for op in &self.queue {
            if !placement.place(op) {
                if slots == 0 {
                    continue;
                }
                let Some(i) = choose(&remaining, &plan, Some(op), cheap) else {
                    continue;
                };
                add(i, 1, &mut plan, &mut remaining, &mut slots, &mut placement)?;
                if !placement.place(op) {
                    return Err("inconsistent single-host feasibility".into());
                }
            }
            plan.unplaced -= 1;
        }
        while slots > 0 && (plan.missing > 0 || plan.unmet != Resources::default()) {
            let Some(i) = choose(&remaining, &plan, None, cheap) else {
                break;
            };
            let candidate = &self.budget.candidates[i];
            let count = if cheap {
                let mut n = u64::from(plan.missing);
                for (need, size) in vector(plan.unmet)
                    .into_iter()
                    .zip(vector(candidate.physical))
                {
                    n = n.max(need.div_ceil(size));
                }
                n.min(u64::from(slots.min(remaining.limit(candidate)))) as u32
            } else {
                1
            };
            add(
                i,
                count,
                &mut plan,
                &mut remaining,
                &mut slots,
                &mut placement,
            )?;
        }
        Ok(plan)
    }

    async fn glop(&self) -> Result<Vec<f64>> {
        let machines:Vec<_>=self.budget.candidates.iter().map(|m|serde_json::json!({
            "cost":m.cost,"charges":m.charges,"limit":self.budget.limit(m),"size":vector(m.physical)
        })).collect();
        let model = serde_json::json!({"slots":self.slots,"minimum":self.minimum,"need":vector(self.need),
            "remaining":self.budget.remaining,"machines":machines});
        let mut process = Command::new("python3")
            .args(["-I", "-c", include_str!("solver/glop.py")])
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        process
            .stdin
            .take()
            .ok_or("missing solver input")?
            .write_all(&serde_json::to_vec(&model)?)
            .await?;
        let output = process.wait_with_output().await?;
        if !output.status.success() {
            return Err("GLOP unavailable".into());
        }
        Ok(serde_json::from_slice(&output.stdout)?)
    }
}

fn choose(
    budget: &Budget,
    plan: &Plan,
    op: Option<&CreateOperation>,
    cheap: bool,
) -> Option<usize> {
    let score = |m: &Candidate| {
        if cheap {
            return 1.0 / m.cost as f64;
        }
        let coverage = vector(plan.unmet)
            .into_iter()
            .zip(vector(m.physical))
            .filter(|(need, _)| *need > 0)
            .map(|(need, size)| size.min(need) as f64 / need as f64)
            .sum::<f64>();
        (coverage + f64::from(plan.missing > 0 || op.is_some())) / m.cost as f64
    };
    budget
        .candidates
        .iter()
        .enumerate()
        .filter(|(_, c)| {
            budget.limit(c) > 0 && op.is_none_or(|o| compatible(c.physical, &c.capabilities, o))
        })
        .min_by(|(_, a), (_, b)| score(b).total_cmp(&score(a)).then(a.cost.cmp(&b.cost)))
        .map(|(i, _)| i)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cp_contracts::samples::unit;

    #[test]
    fn fractional_solution_is_repaired_without_overbooking_shared_ips() {
        let budget = Budget {
            sampled_ms: 0,
            candidates: (1..=3)
                .map(|i| Candidate {
                    machine: format!("m{i}"),
                    zone: "us-east5-a".into(),
                    physical: unit(),
                    capabilities: vec![],
                    cost: 1,
                    charges: [("ip".into(), 1)].into(),
                })
                .collect(),
            remaining: [("ip".into(), 36)].into(),
        };
        let p = Problem {
            budget: &budget,
            need: Resources::default(),
            minimum: 36,
            slots: 36,
            queue: vec![],
        };
        let (answer, method) = p.correct(Some(&[12.3, 15.6, 8.1])).unwrap();
        assert_eq!(method, "glop");
        assert_eq!(answer.counts.iter().sum::<u32>(), 36);
        assert_eq!(answer.counts[1], 15);
        for invalid in [None, Some([f64::NAN, 0., 1.]), Some([36., 2., 1.])] {
            let (answer, method) = p.correct(invalid.as_ref().map(|x| x.as_slice())).unwrap();
            assert_eq!(method, "greedy");
            assert_eq!(answer.counts.iter().sum::<u32>(), 36);
        }
    }
}
