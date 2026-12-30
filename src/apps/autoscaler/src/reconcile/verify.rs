use super::*;
use std::collections::BTreeMap;

impl admin::Verifier for Verifier {
    fn native_replacement(&self) -> bool {
        let rt = self.0.borrow();
        rt.cloud.mac_delivery()
            && rt.settings.gcp.native_delivery_shape()
            && matches!(rt.settings.mode.as_str(), "observe" | "scale_out")
    }

    async fn candidates(&self, tag: &str, sha: &str, inv: &admin::Inventory) -> Result<Vec<Batch>> {
        let rt = self.0.borrow().clone();
        let area = &rt.settings.pool.regions[0];
        if !self.native_replacement()
            || !area.allow_create
            || !area.allow_scale_out
            || rt.settings.pool.config_version != inv.config_version
        {
            return Err("candidate delivery not enabled".into());
        }
        let release = rt.cloud.prepare(tag, sha).await?;
        let obs = Observation::fetch(&rt).await?;
        let mut budget = Controller::default().budget(&rt, &obs, &[]).await?;
        if obs.machines.len() != inv.instances as usize
            || obs.reading.samples.len() != obs.machines.len()
            || obs.reading.samples.iter().any(|(i, s, l)| {
                inv.runners.get(&i.runner_id).is_none_or(|v| {
                    v["vm_instance_id"] != i.vm_instance_id
                        || v["runner_process_id"] != i.runner_process_id
                }) || !i.can_create(s, l, now())
                    || !s.accepting_start
                    || i.matches_binary(release.binary_digest())
            })
            || budget.refresh_due(now(), true, false)
        {
            return Err("changed or unverified candidate inventory".into());
        }
        let mut batches = Vec::new();
        let mut used = HashSet::new();
        for _ in 0..inv.instances {
            let selected = budget
                .candidates
                .iter()
                .filter(|c| budget.limit(c) > 0 && c.capabilities.iter().any(|k| k == "kvm"))
                .min_by_key(|c| (used.contains(&c.zone), c.cost, &c.zone))
                .ok_or("insufficient reserved candidate quota")?
                .clone();
            let batch = release.delegated_batch(
                &Uuid::new_v4().to_string(),
                &Uuid::new_v4().to_string(),
                &budget,
                &selected.zone,
            )?;
            budget.reserve(&selected, 1)?;
            used.insert(selected.zone);
            batches.push(batch);
        }
        obs.fresh()?;
        Ok(batches)
    }

    async fn inventory(&self) -> Result<admin::Inventory> {
        let rt = self.0.borrow().clone();
        let obs = Observation::fetch(&rt).await?;
        let idx = obs.index();
        let mut runners = BTreeMap::new();
        let mut verified = idx.len() == obs.machines.len();
        let mut ready = 0;
        load_history(&rt, &obs, &mut HashMap::new(), true).await?;
        for vm in &obs.machines {
            let Some((i, s, l)) = idx.get(vm.id.as_str()).copied() else {
                verified = false;
                continue;
            };
            verified &= vm.status == "RUNNING"
                && vm.labeled()
                && vm.zone == i.zone
                && vm.project == i.project_id
                && i.sample_matches(s, l, now());
            if i.can_create(s, l, now()) && s.accepting_start {
                ready += 1;
                let target = Target::new(&vm.plan_id, &vm.name, i)?;
                runners.insert(i.runner_id.clone(), serde_json::to_value(&target)?);
            }
        }
        let state = rt.store.snapshot().await?;
        let (min_instances, max_instances) = bounds(&rt);
        let target = state
            .manual("takeover", obs.at)
            .or_else(|| state.manual("floor", obs.at))
            .unwrap_or_default()
            .clamp(min_instances, max_instances);
        obs.fresh()?;
        Ok(admin::Inventory {
            mode: rt.settings.mode,
            config_version: rt.settings.pool.config_version,
            min_instances,
            max_instances,
            instances: obs.machines.len().try_into()?,
            ready,
            verified,
            inflight: state
                .plans
                .iter()
                .filter(|p| matches!(p.spec.action.as_str(), "create" | "grow_disk" | "drain"))
                .map(|p| p.spec.target_count)
                .try_fold(0u32, u32::checked_add)
                .ok_or("inflight overflow")?,
            deficit: target.saturating_sub(ready),
            runners,
        })
    }

    async fn manifest(&self, tag: &str, sha256: &str) -> Result<()> {
        let cloud = self.0.borrow().cloud.clone();
        cloud.prepare(tag, sha256).await?;
        Ok(())
    }

    async fn running(&self, tag: &str, sha256: &str) -> Result<()> {
        let rt = self.0.borrow().clone();
        let expected = rt.cloud.prepare(tag, sha256).await?;
        let obs = Observation::fetch(&rt).await?;
        let idx = obs.index();
        load_history(&rt, &obs, &mut HashMap::new(), true).await?;
        if idx.len() != obs.machines.len()
            || idx.is_empty()
            || obs.machines.iter().any(|v| {
                !v.labeled()
                    || v.status != "RUNNING"
                    || idx.get(v.id.as_str()).is_none_or(|(i, s, l)| {
                        i.zone != v.zone
                            || i.project_id != v.project
                            || !i.matches_binary(expected.binary_digest())
                            || !i.can_create(s, l, now())
                            || !s.accepting_start
                    })
            })
        {
            return Err("incomplete current process or admission proof".into());
        }
        obs.fresh()
    }
}
