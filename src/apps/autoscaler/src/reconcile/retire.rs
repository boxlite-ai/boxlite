use super::*;
use cp_contracts::runner::drain::Origin;

#[cfg(test)]
mod tests;

fn verified_target(env: &str, p: &Plan) -> Result<(Target, Origin)> {
    let spec = &p.spec;
    let (original, origin) =
        Target::original(&spec.plan_id, &spec.request_id, spec.request_spec.clone())
            .ok_or("unverified original drain request")?;
    if original.runner_id
        != cp_gce::runner_id(
            env,
            &original.project_id,
            &original.zone,
            &original.vm_instance_id,
        )
    {
        return Err("drain plan belongs to a different Runner".into());
    }
    if p.status == "planned" {
        return Ok((original, origin));
    }
    let current: Target = serde_json::from_value(p.summary["target"].clone())?;
    if !original.allows_projection(&current)
        || !matches!(
            (p.status.as_str(), current.stage),
            ("draining", Stage::Planned | Stage::Draining)
                | ("cancelling", Stage::Cancelling)
                | ("resuming", Stage::Resuming)
                | ("deleting", Stage::Deleting)
        )
    {
        return Err("drain target changed".into());
    }
    Ok((current, origin))
}

fn control_target(rt: &Runtime, state: &Snapshot, p: &Plan) -> Result<(Target, Origin)> {
    let (target, origin) = verified_target(&rt.store.env, p)?;
    if matches!(origin, Origin::Release { .. }) && delegated_drain(rt, state) != Some(p) {
        return Err("delegated drain lost its authorized executor".into());
    }
    Ok((target, origin))
}

fn original_vm<'a>(obs: &'a Observation, t: &Target) -> Result<&'a Vm> {
    obs.machines
        .iter()
        .find(|v| {
            v.id == t.vm_instance_id
                && v.name == t.name
                && v.zone == t.zone
                && v.project == t.project_id
        })
        .ok_or_else(|| "drain target is no longer in inventory".into())
}

fn intent(
    state: &Snapshot,
    d: &Decision,
    plan: &Plan,
    target: &Target,
    origin: Origin,
    mode: &str,
    version: u64,
) -> Intent {
    let automatic = origin == Origin::Automatic;
    let delegated = matches!(origin, Origin::Release { .. });
    let fenced = state.control.pause_state != "active"
        || mode != "auto" && !delegated
        || plan.spec.config_version != version;
    if fenced || d.rebound || plan.spec.expires_at_ms.is_some_and(|t| t <= now()) {
        return Intent::Cancel;
    }
    if automatic
        && match target.stage {
            Stage::Planned => !d.window_ready,
            Stage::Draining => !d.recovery_window_ready,
            _ => false,
        }
    {
        return Intent::Hold;
    }
    if target.stage == Stage::Planned && d.can_remove.contains(&target.vm_instance_id)
        || d.can_finish && target.stage != Stage::Planned
        || matches!(target.stage, Stage::Cancelling | Stage::Resuming)
    {
        Intent::Proceed
    } else {
        Intent::Hold
    }
}

pub(super) enum Step<'a> {
    Redeliver(&'a Sample),
    Cancel,
    Policy(&'a Decision),
}

pub(super) fn recovery<'a>(
    rt: &Runtime,
    state: &Snapshot,
    p: &Plan,
    sample: Option<&'a Sample>,
    at: u64,
) -> Result<Option<Step<'a>>> {
    if matches!(p.status.as_str(), "draining" | "cancelling" | "resuming")
        && let Some(sample @ (info, snap, ledger)) = sample
        && info.pending_control(snap, ledger, at)
    {
        return Ok(Some(Step::Redeliver(sample)));
    }
    Ok(match p.status.as_str() {
        "cancelling" | "resuming" => Some(Step::Cancel),
        "planned" | "draining" if p.spec.expires_at_ms.is_some_and(|end| end <= at) => {
            Some(Step::Cancel)
        }
        "planned" | "draining" if state.control.scale_in_suspended => {
            let (_, origin) = control_target(rt, state, p)?;
            match origin {
                Origin::Manual => None,
                Origin::Automatic | Origin::Release { .. } => Some(Step::Cancel),
            }
        }
        _ => None,
    })
}

impl Controller {
    pub(super) async fn retire(
        &self,
        rt: &Runtime,
        g: &Grant,
        obs: &Observation,
        state: &Snapshot,
        step: Step<'_>,
        p: &Plan,
    ) -> Result<()> {
        if p.status == "deleting" {
            return Ok(());
        }
        let (t, origin) = control_target(rt, state, p)?;
        let delegated = matches!(origin, Origin::Release { .. });
        let (mut action, policy) = match step {
            Step::Redeliver(sample) => {
                original_vm(obs, &t)?;
                return Api::new(rt.api.clone()).redeliver(&t, sample, now()).await;
            }
            Step::Cancel => (Intent::Cancel, None),
            Step::Policy(d) => (
                intent(state, d, p, &t, origin, &rt.settings.mode, self.version),
                Some(d),
            ),
        };
        // A busy host can be fenced before it is empty only if the
        // remaining fleet can carry all current load. Retirement itself
        // still requires all ledger, session and API evidence.
        if let Some(d) = policy
            && delegated
            && t.stage == Stage::Planned
            && action == Intent::Hold
            && d.can_finish
            && let Some((i, s, l)) = obs.index().get(t.vm_instance_id.as_str()).copied()
            && i.can_create(s, l, now())
            && s.accepting_start
            && d.ready
                > bounds(rt)
                    .0
                    .max(state.manual("floor", now()).unwrap_or_default())
            && d.capacity
                .checked_sub(i.physical)
                .is_some_and(|left| crate::policy::shrink_safe(d.used, left, false))
        {
            action = Intent::Proceed;
        }
        // The dispatch barrier has been crossed. A lost stop receipt must be
        // inspected under its original key, even if the host now looks busy.
        if let Some(d) = policy
            && t.stage == Stage::Planned
            && p.status == "draining"
            && action == Intent::Hold
            && obs
                .index()
                .get(t.vm_instance_id.as_str())
                .is_some_and(|s| s.0.draining)
            && d.can_finish
        {
            action = Intent::Proceed;
        }
        if p.status == "planned" {
            if action == Intent::Cancel {
                rt.store.advance(g, p, "cancelled", json!({})).await?;
            } else if action == Intent::Proceed {
                rt.store
                    .advance_checked(g, p, "draining", json!({"target":t}), state)
                    .await?;
            }
            return Ok(());
        }
        if action == Intent::Hold {
            return Ok(());
        }
        let vm = original_vm(obs, &t)?;
        let sample = obs
            .index()
            .get(vm.id.as_str())
            .copied()
            .ok_or("missing drain registration")?;
        g.check()?;
        let next = Api::new(rt.api.clone())
            .advance(&t, sample, now(), action)
            .await?;
        if next == t {
            return Ok(());
        }
        let status = match next.stage {
            Stage::Planned => return Err("unexpected drain restart".into()),
            Stage::Draining => "draining",
            Stage::Cancelling => "cancelling",
            Stage::Resuming => "resuming",
            Stage::Cancelled => "cancelled",
            Stage::Deleting => "deleting",
            Stage::Deleted => return Err("premature deletion".into()),
        };
        let mut progress = json!({"target":next});
        if status == "deleting" {
            if rt.settings.gcp.is_mock_pool() {
                return Err("mock retirement cannot authorize a destructive plan".into());
            }
            obs.fresh()?;
            if !policy.is_some_and(|d| d.can_finish)
                || !vm.labeled()
                || !sample.0.drained_sample(&sample.1, &sample.2, now())
                || state.plans.iter().any(|plan| {
                    plan.spec.plan_id != t.plan_id
                        && matches!(plan.spec.action.as_str(), "create" | "drain" | "grow_disk")
                })
            {
                return Err("incomplete final drain proof".into());
            }
            progress["vm"] = serde_json::to_value(vm)?;
            if delegated {
                progress["executor"] = json!("mac");
            }
        }
        let persisted = rt
            .store
            .advance_checked(g, p, status, progress.clone(), state)
            .await?;
        if status == "deleting" && !delegated {
            let receipt = rt
                .cloud
                .delete_guarded(vm, &next.delete_request_id, || {
                    obs.fresh()?;
                    g.check()
                })
                .await?;
            progress["operation_id"] = json!(receipt.operation_id);
            rt.store.advance(g, &persisted, status, progress).await?;
        }
        Ok(())
    }

    pub(super) async fn check_delete(rt: &Runtime, g: &Grant, p: &Plan) -> Result<()> {
        let vm: Vm = serde_json::from_value(p.summary["vm"].clone())?;
        let (t, _) = verified_target(&rt.store.env, p)?;
        if vm.project != t.project_id
            || vm.id != t.vm_instance_id
            || vm.zone != t.zone
            || vm.name != t.name
            || t.plan_id != p.spec.plan_id
        {
            return Err("deleted target identity conflict".into());
        }
        let saved = p
            .summary
            .get("operation_id")
            .map(|op| op.as_str().ok_or("bad deletion operation ID"))
            .transpose()?;
        g.check()?;
        let operation = rt
            .cloud
            .deleted(&vm, &t.delete_request_id, saved)
            .await?
            .ok_or("original instance removal still unconfirmed")?;
        g.check()?;
        let retired = Api::new(rt.api.clone())
            .confirm_removed(&t, &operation)
            .await?;
        let done = t.settled(true, retired.disks_reconciled, retired.credentials_revoked)?;
        rt.store
            .advance(
                g,
                p,
                "deleted",
                json!({
                    "target":done, "vm":vm, "operation_id":operation,
                    "disks_reconciled":retired.disks_reconciled,
                    "credentials_revoked":retired.credentials_revoked,
                }),
            )
            .await?;
        Ok(())
    }
}
