//! Keep all external I/O outside SQL transactions. Only the actor winning
//! the transition from an unsent plan can start a cloud mutation.
mod create;
mod retire;
mod verify;

use crate::{
    Result, Sample, admin,
    drain::{Api, Intent, Stage, Target},
    gcp::{Batch, Budget, Failure, Receipt, Vm},
    leader_election::Grant,
    plan_store::{NewPlan, Plan, Snapshot},
    policy::{Decision, Engine, Input, Limits, Pending},
    service::{Runtime, now},
    valkey_source::Reading,
};
use serde_json::json;
use std::collections::{HashMap, HashSet};
use tokio::sync::watch;
use uuid::Uuid;

pub(crate) struct Verifier(pub watch::Receiver<Runtime>);

pub(crate) struct Observation {
    reading: Reading,
    machines: Vec<Vm>,
    at: u64,
}

impl Observation {
    async fn fetch(rt: &Runtime) -> Result<Self> {
        let pods = rt.pods.list(&rt.store.env).await?;
        let at = now();
        let source = rt.source();
        let (reading, machines) = tokio::try_join!(
            source.sample(&pods, &rt.settings.slices, at),
            rt.cloud.inventory()
        )?;
        if reading.config != rt.settings.pool || rt.pods.list(&rt.store.env).await? != pods {
            return Err("configuration or Pod list changed during read".into());
        }
        Ok(Self {
            reading,
            machines,
            at,
        })
    }
    fn fresh(&self) -> Result<()> {
        let t = now();
        if t < self.at || t - self.at >= 5000 {
            return Err("observation expired".into());
        }
        Ok(())
    }
    fn index(&self) -> HashMap<&str, &Sample> {
        self.reading
            .samples
            .iter()
            .map(|h| (h.0.vm_instance_id.as_str(), h))
            .collect()
    }
}

fn bounds(rt: &Runtime) -> (u32, u32) {
    let cfg = &rt.settings.pool;
    let r = &cfg.regions[0];
    (
        cfg.min_instances.max(r.min_instances),
        cfg.max_instances.min(r.max_instances),
    )
}

struct Frozen {
    candidate: crate::gcp::Candidate,
    project: String,
    image_digest: Option<String>,
    program: Option<cp_gce::BootProgram>,
    release_candidate: Option<(String, String)>,
    count: u32,
}

impl Frozen {
    fn check(&self, vm: &Vm, count: u32) -> Result<()> {
        if self.candidate.zone != vm.zone
            || self.candidate.machine != vm.machine
            || self.project != vm.project
            || self.program != vm.program
            || count > self.count
        {
            return Err("VM differs from frozen batch".into());
        }
        Ok(())
    }
}

async fn load_history(
    rt: &Runtime,
    obs: &Observation,
    frozen: &mut HashMap<String, Frozen>,
    delivered_only: bool,
) -> Result<()> {
    let present: HashMap<_, _> = obs
        .machines
        .iter()
        .map(|vm| (vm.plan_id.as_str(), vm.zone.as_str()))
        .collect();
    frozen.retain(|id, _| present.contains_key(id.as_str()));
    let missing: Vec<_> = present
        .keys()
        .filter(|id| !frozen.contains_key(**id))
        .map(|id| id.to_string())
        .collect();
    for p in rt.store.histories(&missing).await? {
        let spec = batch(&p)?;
        spec.check_native(&rt.settings.gcp)?;
        if spec.pool_id != rt.store.pool_id
            || spec.region != rt.store.region
            || p.spec.action != "create"
            || !(p.status == "delivered" || (!delivered_only && p.status == "submitting"))
        {
            return Err("VM conflicts with plan".into());
        }
        let count = if p.status == "delivered" {
            u32::try_from(
                p.summary["delivered"]
                    .as_u64()
                    .ok_or("missing delivery count")?,
            )?
            .min(spec.count)
        } else {
            spec.count
        };
        let zone = present
            .get(spec.plan_id.as_str())
            .ok_or("unexpected history")?;
        let project = spec.project.clone();
        let image_digest = spec.native.as_ref().map(|n| n.image.clone());
        let program = spec.boot_program();
        let release_candidate = p.summary["candidate_request_id"]
            .is_string()
            .then(|| (spec.tag.clone(), spec.manifest_sha256.clone()));
        let candidate = spec.placed(&rt.settings.gcp, zone)?;
        frozen.insert(
            p.spec.plan_id,
            Frozen {
                candidate,
                project,
                image_digest,
                program,
                release_candidate,
                count,
            },
        );
    }
    let mut counts = HashMap::<&str, u32>::new();
    let registered = obs.index();
    for vm in &obs.machines {
        let count = counts.entry(&vm.plan_id).or_default();
        *count = count.checked_add(1).ok_or("instance count overflow")?;
        let original = frozen.get(&vm.plan_id).ok_or("unrecognized VM plan")?;
        original.check(vm, *count)?;
        // Online upgrades replace the program, never the original boot image.
        if let (Some(image), Some(sample)) =
            (&original.image_digest, registered.get(vm.id.as_str()))
            && sample.0.image_digest != *image
        {
            return Err("Runner boot image differs from create plan".into());
        }
    }
    Ok(())
}

#[derive(Default)]
pub(crate) struct Controller {
    engine: Engine,
    version: u64,
    quota: Option<Budget>,
    stock: HashMap<(String, String), u64>,
    frozen: HashMap<String, Frozen>,
    halted: bool,
}

impl Controller {
    pub async fn observe(&mut self, rt: &Runtime) -> Result<Observation> {
        let r = Observation::fetch(rt).await;
        if r.is_err() {
            self.engine.interrupted()
        }
        r
    }
    pub async fn step(
        &mut self,
        rt: &Runtime,
        leader: Option<&Grant>,
        obs: Observation,
    ) -> Result<()> {
        if self.version != rt.settings.pool.config_version {
            *self = Self {
                engine: rt.settings.policy()?,
                version: rt.settings.pool.config_version,
                ..Default::default()
            };
        }
        let result = self.reconcile(rt, leader, &obs).await;
        if result.is_err() {
            self.engine.interrupted()
        }
        result
    }

    async fn reconcile(
        &mut self,
        rt: &Runtime,
        leader: Option<&Grant>,
        obs: &Observation,
    ) -> Result<()> {
        let mut state = rt.store.snapshot().await?;
        if let Some(g) = leader {
            g.check()?;
            // Settle outstanding effects even when registration has disappeared.
            for plan in &state.plans {
                match (plan.spec.action.as_str(), plan.status.as_str()) {
                    ("create" | "grow_disk", "planned") => {
                        // No transition to submitting, so this intent never left the DB.
                        rt.store
                            .advance(g, plan, "cancelled", json!({"reason":"recompute"}))
                            .await?;
                    }
                    ("create", "submitting") => self.check_delivery(rt, g, obs, plan).await?,
                    ("grow_disk", "submitting") => Self::check_growth(rt, g, obs, plan).await?,
                    ("drain", "deleting") => Self::check_delete(rt, g, plan).await?,
                    _ => {}
                }
            }
            if state.control.pause_state == "pausing" {
                rt.store.complete_pause(g).await?;
            }
            if state.has_inflight() || state.control.pause_state == "pausing" {
                state = rt.store.snapshot().await?
            }
        }

        // A new pool has no monitoring samples yet. Keep the read-only
        // management endpoint available for first binding after a full,
        // consistent empty inventory. Every mutation still checks quota.
        if state.control.stable_candidate_tag.is_none() {
            if !obs.machines.is_empty() || !obs.reading.samples.is_empty() || state.has_inflight() {
                return Err("unbound pool has active hosts or unresolved plans".into());
            }
            return obs.fresh();
        }
        let mut limits = Self::limits(rt, &state, obs).await?;
        let idx = obs.index();
        let mut pending = Vec::new();
        let mut charged = vec![];
        let mut known = HashSet::new();
        for plan in state.plans.iter().filter(|p| p.spec.action == "create") {
            let b = batch(plan)?;
            b.check_native(&rt.settings.gcp)?;
            let mut visible = 0u32;
            let mut ready = 0u32;
            for vm in obs.machines.iter().filter(|vm| vm.plan_id == b.plan_id) {
                known.insert(vm.id.as_str());
                visible += 1;
                if let Some((i, s, l)) = idx.get(vm.id.as_str()).copied()
                    && b.matches_registration(i)
                    && i.can_create(s, l, obs.at)
                    && s.accepting_start
                {
                    ready += 1;
                }
            }
            let failed = plan.summary["failed"].as_u64().unwrap_or(0);
            let requested = b
                .count
                .checked_sub(u32::try_from(failed)?)
                .ok_or("invalid failure count")?;
            let unseen = requested
                .checked_sub(visible)
                .ok_or("inconsistent plan inventory")?;
            limits.unseen = limits
                .unseen
                .checked_add(unseen)
                .ok_or("too many in-flight VMs")?;
            if unseen > 0 {
                charged.push((b.candidate.clone(), unseen))
            }
            let count = requested - ready;
            if count > 0 {
                let on_time = if plan.spec.expires_at_ms.is_some_and(|end| end > obs.at) {
                    count
                } else {
                    0
                };
                pending.push(Pending {
                    physical: b.candidate.physical,
                    capabilities: b.candidate.capabilities,
                    count,
                    on_time,
                });
            }
        }
        for vm in &obs.machines {
            if !idx.contains_key(vm.id.as_str()) && !known.contains(vm.id.as_str()) {
                return Err("VM missing registration outside a known delivery".into());
            }
        }
        let vms: HashMap<_, _> = obs.machines.iter().map(|v| (v.id.as_str(), v)).collect();
        for (i, _, _) in &obs.reading.samples {
            let vm = vms
                .get(i.vm_instance_id.as_str())
                .ok_or("registration without VM")?;
            if vm.zone != i.zone || vm.status != "RUNNING" || vm.project != i.project_id {
                return Err("registration disagrees with VM".into());
            }
        }
        let drains: Vec<_> = state
            .plans
            .iter()
            .filter(|p| p.spec.action == "drain")
            .collect();
        // Delivery and cancellation are already decided. Verify the original
        // inventory before acting, even when the quota service is unavailable.
        if let Some(g) = leader {
            let mut recovering = false;
            for p in &drains {
                let sample = p.spec.request_spec["vm_instance_id"]
                    .as_str()
                    .and_then(|id| idx.get(id).copied());
                let Some(step) = retire::recovery(rt, &state, p, sample, obs.at)? else {
                    continue;
                };
                if !recovering {
                    self.engine.interrupted();
                    load_history(rt, obs, &mut self.frozen, false).await?;
                    recovering = true;
                }
                g.check()?;
                obs.fresh()?;
                self.retire(rt, g, obs, &state, step, p).await?;
            }
            if recovering {
                return Ok(());
            }
        }
        let mut budget = if state.control.pause_state != "active" {
            load_history(rt, obs, &mut self.frozen, false).await?;
            Budget {
                candidates: Vec::new(),
                remaining: Default::default(),
                sampled_ms: obs.at,
            }
        } else {
            self.budget(rt, obs, &charged).await?
        };
        let disk = if rt.cloud.mac_delivery() {
            None
        } else {
            Self::growth_candidate(rt, obs, &state, &budget)
        };
        limits.grow_disk = disk.is_some();
        let d = self
            .engine
            .decide(Input {
                now_ms: obs.at,
                region: &rt.store.region,
                samples: &obs.reading.samples,
                grants: &obs.reading.grants,
                waiting: &obs.reading.waiting,
                limits,
                budget: &budget,
                pending: &pending,
            })
            .await?;
        rt.telemetry
            .start(cp_common::telemetry::Stage::Scale, None)
            .gauge(d.floor_shortfall.into());
        eprintln!(
            "pool={} version={} decision={}",
            rt.store.pool_id,
            self.version,
            serde_json::to_string(&d)?
        );
        let Some(g) = leader else { return Ok(()) };
        g.check()?;
        obs.fresh()?;
        if !drains.is_empty() {
            for plan in drains {
                self.retire(rt, g, obs, &state, retire::Step::Policy(&d), plan)
                    .await?;
            }
            return Ok(());
        }
        // Never let automatic expansion insert the old binary between
        // delegated drains, even if the replacement is interrupted.
        if self.frozen.values().any(|vm| {
            vm.release_candidate.as_ref().is_some_and(|(tag, sha)| {
                state.control.stable_candidate_tag.as_ref() != Some(tag)
                    || state.control.stable_manifest_sha256.as_ref() != Some(sha)
            })
        }) {
            return Ok(());
        }
        if limits.paused || self.halted || state.plans.iter().any(|p| p.spec.action == "grow_disk")
        {
            return Ok(());
        }
        if let Some(vm) = disk
            && d.grow_bytes > 0
        {
            return self.grow(rt, g, obs, &state, vm, d.grow_bytes).await;
        }
        if d.add.iter().any(|n| *n > 0) && rt.settings.pool.regions[0].allow_scale_out {
            // A one-host multi-zone rehearsal must check every eligible zone
            // against the headroom before this decision was charged.
            let rehearsal = rt.cloud.mac_delivery().then(|| budget.clone());
            // Verify all dimensions before authorizing the first batch.
            let mut total = limits
                .existing
                .checked_add(limits.unseen)
                .ok_or("occupancy overflow")?;
            for (c, n) in budget.candidates.clone().iter().zip(&d.add) {
                if *n > 0 {
                    budget.reserve(c, *n)?;
                    total = total.checked_add(*n).ok_or("capacity overflow")?
                }
            }
            if total > limits.max {
                return Err("solver exceeded pool limit".into());
            }
            self.expand(rt, g, obs, state, rehearsal.unwrap_or(budget), d.add)
                .await?;
        } else if let Some(id) = d.drain.first()
            && !limits.pause_in
            && !state.has_inflight()
        {
            let plan_id = Uuid::new_v4().to_string();
            let target = Target::new(&plan_id, &vms[id.as_str()].name, &idx[id.as_str()].0)?;
            let spec = target.request_spec(cp_contracts::runner::drain::Origin::Automatic)?;
            rt.store
                .create(
                    g,
                    &state,
                    &NewPlan {
                        plan_id,
                        request_id: Uuid::new_v4().to_string(),
                        action: "drain".into(),
                        target_count: 1,
                        config_version: self.version,
                        request_spec: spec,
                        expires_at_ms: None,
                    },
                )
                .await?;
        }
        Ok(())
    }

    async fn limits(rt: &Runtime, state: &Snapshot, obs: &Observation) -> Result<Limits> {
        let (min, max) = bounds(rt);
        let (last_ready_ms, reclaimed) =
            rt.store.recent_for(obs.at, rt.settings.scale_in()).await?;
        let recovering = state
            .plans
            .iter()
            .filter(|p| p.spec.action == "drain")
            .count()
            .try_into()?;
        // Only an explicitly authorized single release drain may evaluate
        // safety while observation mode suppresses all autonomous decisions.
        let replacement = delegated_drain(rt, state).is_some();
        Ok(Limits {
            min,
            max,
            existing: obs.machines.len().try_into()?,
            floor: state.manual("floor", obs.at).unwrap_or(0),
            takeover: state.manual("takeover", obs.at),
            paused: rt.settings.mode == "observe" && !replacement
                || state.control.pause_state != "active"
                || state.control.stable_candidate_tag.is_none(),
            pause_in: state.control.scale_in_suspended || rt.settings.mode != "auto",
            recovering,
            reclaimed,
            last_ready_ms,
            single_step: rt.settings.gcp.is_mock_pool() || rt.cloud.mac_delivery(),
            unknown: state.plans.iter().any(|p| p.spec.action == "grow_disk")
                || (rt.settings.gcp.is_mock_pool() || rt.cloud.mac_delivery())
                    && state.has_inflight()
                    && !replacement,
            ..Limits::default()
        })
    }
}

fn delegated_drain<'a>(rt: &Runtime, state: &'a Snapshot) -> Option<&'a Plan> {
    let mut inflight = state
        .plans
        .iter()
        .filter(|p| matches!(p.spec.action.as_str(), "create" | "drain" | "grow_disk"));
    let p = inflight.next()?;
    (rt.cloud.mac_delivery()
        && rt.settings.gcp.native_delivery_shape()
        && inflight.next().is_none()
        && p.spec.action == "drain"
        && p.spec.request_spec["candidate_request_id"].is_string()
        && p.spec.request_spec["release_id"].is_string()
        && p.spec.request_spec["automatic"] != true)
        .then_some(p)
}

fn batch(plan: &Plan) -> Result<Batch> {
    let b: Batch = serde_json::from_value(plan.spec.request_spec.clone())?;
    if b.plan_id != plan.spec.plan_id
        || b.request_id != plan.spec.request_id
        || b.count != plan.spec.target_count
        || b.config_version != plan.spec.config_version
    {
        return Err("batch differs from stored plan".into());
    }
    Ok(b)
}
