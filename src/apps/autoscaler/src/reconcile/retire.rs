use super::*;

fn intent(
    state: &Snapshot,
    d: &Decision,
    plan: &Plan,
    target: &Target,
    delegated: bool,
    mode: &str,
    version: u64,
) -> Intent {
    let automatic = plan.spec.request_spec["automatic"] == true;
    let fenced = state.control.pause_state != "active"
        || mode != "auto" && !delegated
        || delegated && state.control.scale_in_suspended
        || plan.spec.config_version != version
        || automatic && state.control.scale_in_suspended;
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

impl Controller {
    pub(super) async fn retire(
        &self,
        rt: &Runtime,
        g: &Grant,
        obs: &Observation,
        state: &Snapshot,
        d: &Decision,
        p: &Plan,
    ) -> Result<()> {
        if p.status == "deleting" {
            return Ok(());
        }
        let spec = if p.status == "planned" {
            &p.spec.request_spec
        } else {
            &p.summary["target"]
        };
        let t: Target = serde_json::from_value(spec.clone())?;
        if t.plan_id != p.spec.plan_id {
            return Err("wrong drain owner".into());
        }
        let delegated = delegated_drain(rt, state) == Some(p);
        if p.spec.request_spec["candidate_request_id"].is_string() && !delegated {
            return Err("delegated drain lost its authorized executor".into());
        }
        let mut action = intent(state, d, p, &t, delegated, &rt.settings.mode, self.version);
        // A busy host can be fenced before it is empty only if the
        // remaining fleet can carry all current load. Retirement itself
        // still requires all ledger, session and API evidence.
        if delegated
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
        if t.stage == Stage::Planned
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
        let vm = obs
            .machines
            .iter()
            .find(|v| {
                v.id == t.vm_instance_id
                    && v.name == t.name
                    && v.zone == t.zone
                    && v.project == t.project_id
            })
            .ok_or("drain target is no longer in inventory")?;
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
            if !d.can_finish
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
        let t: Target = serde_json::from_value(p.summary["target"].clone())?;
        if vm.id != t.vm_instance_id
            || vm.zone != t.zone
            || vm.name != t.name
            || t.plan_id != p.spec.plan_id
        {
            return Err("deleted target identity conflict".into());
        }
        if !rt.cloud.deleted(&vm).await? {
            return Ok(());
        }
        g.check()?;
        let retired = Api::new(rt.api.clone()).confirm_removed(&t).await?;
        let done = t.settled(true, retired, retired)?;
        rt.store
            .advance(g, p, "deleted", json!({"target":done,"vm":vm}))
            .await?;
        Ok(())
    }
}
