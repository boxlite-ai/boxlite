use super::*;
use futures_util::{StreamExt, stream};

impl Controller {
    pub(super) async fn budget(
        &mut self,
        rt: &Runtime,
        obs: &Observation,
        charged: &[(crate::gcp::Candidate, u32)],
    ) -> Result<Budget> {
        let peak = !obs.reading.waiting.is_empty() || !charged.is_empty();
        if self
            .quota
            .as_ref()
            .is_none_or(|b| b.refresh_due(obs.at, peak, false))
        {
            self.quota = Some(rt.cloud.capacity(obs.at).await?);
        }
        let mut b = self.quota.clone().ok_or("unknown quota")?;
        // New inventory can include retired machine types. Use their frozen
        // price. Never count an unidentified instance as free or zero-cost.
        let mut cost = 0u64;
        load_history(rt, obs, &mut self.frozen, false).await?;
        for vm in &obs.machines {
            let candidate = &self.frozen[&vm.plan_id].candidate;
            b.deduct_lag(vm, candidate);
            cost = cost.checked_add(candidate.cost).ok_or("price overflow")?;
        }
        let cash = b.remaining.get_mut("cost").ok_or("missing price budget")?;
        *cash = cash.saturating_sub(cost);
        for (c, n) in charged {
            // Usage can lag new authorizations. If this reservation now
            // exceeds quota, publish zero headroom, not a negative balance.
            for (k, amount) in &c.charges {
                if let Some(value) = b.remaining.get_mut(k) {
                    *value = value.saturating_sub(amount.saturating_mul(u64::from(*n)));
                }
            }
        }
        self.stock.retain(|_, until| *until > obs.at);
        b.candidates.retain(|c| {
            !self
                .stock
                .contains_key(&(c.zone.clone(), c.machine.clone()))
        });
        Ok(b)
    }

    pub(super) async fn expand(
        &mut self,
        rt: &Runtime,
        g: &Grant,
        obs: &Observation,
        mut state: Snapshot,
        budget: Budget,
        counts: Vec<u32>,
    ) -> Result<()> {
        let tag = state
            .control
            .stable_candidate_tag
            .as_deref()
            .ok_or("stable release unavailable")?;
        let sha = state
            .control
            .stable_manifest_sha256
            .as_deref()
            .ok_or("stable hash unavailable")?;
        let release = rt.cloud.prepare(tag, sha).await?;
        let delegated = rt.cloud.mac_delivery();
        if delegated && counts.iter().copied().filter(|&n| n != 0).ne([1]) {
            return Err("expected exactly one delegated host".into());
        }
        for (c, count) in budget.candidates.iter().zip(counts).flat_map(|(c, n)| {
            (0..n)
                .step_by(5000)
                .map(move |start| (c, (n - start).min(5000)))
        }) {
            obs.fresh()?;
            let plan_id = Uuid::new_v4().to_string();
            let request_id = Uuid::new_v4().to_string();
            let b = if delegated && !rt.settings.gcp.is_mock_pool() {
                release.delegated_batch(&plan_id, &request_id, &budget, &c.zone)?
            } else if delegated {
                release.rehearsal_batch(&plan_id, &request_id, &budget)?
            } else {
                release.batch(&plan_id, &request_id, c, count)?
            };
            let spec = NewPlan {
                plan_id,
                request_id,
                action: "create".into(),
                config_version: self.version,
                target_count: count,
                request_spec: serde_json::to_value(&b)?,
                expires_at_ms: Some(obs.at + 300_000),
            };
            let p = rt.store.create(g, &state, &spec).await?;
            state.plans.push(p.clone());
            state
                .plans
                .sort_by(|a, b| a.spec.plan_id.cmp(&b.spec.plan_id));
            let intent = if delegated {
                json!({"executor":"mac"})
            } else {
                json!({})
            };
            let p = rt
                .store
                .advance_checked(g, &p, "submitting", intent, &state)
                .await?;
            self.quota = None;
            if delegated {
                // The Mac consumes this exact durable intent. The elected
                // controller still owns reconciliation and terminal status.
                return Ok(());
            }
            g.check()?;
            eprintln!(
                "submitting plan={} request={} count={}",
                b.plan_id, b.request_id, b.count
            );
            let receipt = rt.cloud.submit(&b).await?;
            let p = rt
                .store
                .advance(g, &p, "submitting", serde_json::to_value(receipt)?)
                .await?;
            let index = state
                .plans
                .iter()
                .position(|x| x.spec.plan_id == b.plan_id)
                .ok_or("lost batch")?;
            state.plans[index] = p;
        }
        Ok(())
    }

    pub(super) async fn check_delivery(
        &mut self,
        rt: &Runtime,
        g: &Grant,
        obs: &Observation,
        plan: &Plan,
    ) -> Result<()> {
        let b = batch(plan)?;
        let saved: Option<Receipt> = if plan.summary["operation_id"].is_string() {
            Some(serde_json::from_value(plan.summary.clone())?)
        } else {
            None
        };
        let report = rt
            .cloud
            .reconcile(&b, saved.as_ref(), &obs.machines)
            .await?;
        for failure in &report.failures {
            match failure {
                Failure::Quota => self.quota = None,
                Failure::Stock => {
                    self.stock.insert(
                        (b.candidate.zone.clone(), b.candidate.machine.clone()),
                        obs.at + 60_000,
                    );
                }
                Failure::Rejected | Failure::Other => {
                    self.halted = true;
                    eprintln!("blocked by cloud rejection plan={}", b.plan_id);
                }
            }
        }
        // An open batch may become terminal this round. Reload its frozen
        // delivery count before accounting for newly visible instances.
        self.frozen.remove(&b.plan_id);
        let lookup = obs.index();
        let ready = report
            .delivered
            .iter()
            .filter(|v| {
                lookup.get(v.id.as_str()).is_some_and(|(i, s, l)| {
                    i.zone == v.zone
                        && b.matches_registration(i)
                        && i.can_create(s, l, obs.at)
                        && s.accepting_start
                })
            })
            .count();
        // Label completion is independent of registration. Never resubmit
        // bulkInsert on a setLabels failure, conflict or ambiguous response.
        let delegated = plan.summary["executor"] == "mac";
        let mut labels = stream::iter(
            report
                .delivered
                .iter()
                .filter(|v| !delegated && !v.labeled()),
        )
        .map(|vm| rt.cloud.label_guarded(vm, || g.check()))
        .buffer_unordered(16);
        let mut complete = !delegated || report.delivered.iter().all(Vm::labeled);
        while let Some(result) = labels.next().await {
            complete &= result.is_ok();
        }
        let mut summary = report
            .receipt
            .as_ref()
            .map(serde_json::to_value)
            .transpose()?
            .unwrap_or(json!({}));
        summary["ready"] = json!(ready);
        summary["failed"] = json!(report.failed);
        summary["unknown"] = json!(report.unknown);
        summary["delivered"] = json!(report.delivered.len());
        summary["failures"] = json!(report.failures);
        summary["labels_complete"] = json!(complete);
        if b.native.is_some() && b.pool_id.starts_with("ultra-") {
            let mut targets = std::collections::BTreeMap::new();
            for vm in &report.delivered {
                if report.confirmed_insert(vm) {
                    targets.insert(
                        &vm.id,
                        json!([vm.name, vm.zone, vm.disks[0].name, vm.disks[1].name]),
                    );
                }
            }
            summary["issuer_targets"] = json!(targets);
        }
        if delegated {
            summary["executor"] = json!("mac");
            if plan.summary["candidate_request_id"].is_string() {
                for key in ["candidate_request_id", "release_id"] {
                    summary[key] = plan.summary[key].clone();
                }
            }
        }
        let phase = if report.unknown != 0 || !complete || ready != report.delivered.len() {
            "submitting"
        } else if ready == 0 {
            "failed"
        } else {
            "delivered"
        };
        if phase != plan.status || plan.summary != summary {
            eprintln!(
                "reconciling plan={} phase={phase} ready={ready} failed={} unknown={}",
                b.plan_id, report.failed, report.unknown
            );
            rt.store.advance(g, plan, phase, summary).await?;
            self.quota = None;
        }
        Ok(())
    }

    pub(super) fn growth_candidate<'a>(
        rt: &Runtime,
        obs: &'a Observation,
        state: &Snapshot,
        budget: &Budget,
    ) -> Option<&'a Vm> {
        // Only a Runner that advertises online filesystem expansion and a
        // pre-budgeted disk target is eligible. Other cases require a new VM.
        if state.has_inflight()
            || rt.settings.gcp.is_mock_pool()
            || !rt.settings.pool.regions[0].allow_scale_out
        {
            return None;
        }
        let max = rt.settings.gcp.storage.data_gib;
        let idx = obs.index();
        obs.machines.iter().find(|v| {
            idx.get(v.id.as_str()).is_some_and(|(i, s, l)| {
                let size = (i.physical.disk_bytes).div_ceil(1 << 30);
                size < max
                    && max - size <= budget.remaining.get("gib").copied().unwrap_or(0)
                    && v.labeled()
                    && i.can_create(s, l, obs.at)
                    && i.capabilities
                        .iter()
                        .any(|c| c == "online_hyperdisk_growth")
            })
        })
    }

    pub(super) async fn grow(
        &self,
        rt: &Runtime,
        g: &Grant,
        obs: &Observation,
        state: &Snapshot,
        vm: &Vm,
        needed: u64,
    ) -> Result<()> {
        let old = rt.cloud.size_gib(vm).await?;
        let size = old
            .saturating_add(needed.div_ceil(1 << 30))
            .min(rt.settings.gcp.storage.data_gib);
        if size <= old {
            return Err("disk growth not yet reflected on host".into());
        }
        let request_id = Uuid::new_v4().to_string();
        obs.fresh()?;
        let spec = NewPlan {
            plan_id: Uuid::new_v4().to_string(),
            request_id,
            action: "grow_disk".into(),
            target_count: 1,
            config_version: self.version,
            request_spec: json!({"vm":vm,"size":size,"old":old}),
            expires_at_ms: None,
        };
        let p = rt.store.create(g, state, &spec).await?;
        let mut expected = state.clone();
        expected.plans.push(p.clone());
        expected
            .plans
            .sort_by(|a, b| a.spec.plan_id.cmp(&b.spec.plan_id));
        rt.store
            .advance_checked(g, &p, "submitting", json!({}), &expected)
            .await?;
        rt.cloud
            .resize_guarded(vm, size, &spec.request_id, || g.check())
            .await
    }

    pub(super) async fn check_growth(
        rt: &Runtime,
        g: &Grant,
        obs: &Observation,
        p: &Plan,
    ) -> Result<()> {
        let vm: Vm = serde_json::from_value(p.spec.request_spec["vm"].clone())?;
        let size = p.spec.request_spec["size"]
            .as_u64()
            .ok_or("missing growth target")?;
        if rt.cloud.size_gib(&vm).await? == size
            && obs.index().get(vm.id.as_str()).is_some_and(|(i, s, l)| {
                i.can_create(s, l, obs.at) && s.physical.disk_bytes >= size << 30
            })
        {
            rt.store
                .advance(g, p, "delivered", json!({"size_gib":size}))
                .await?;
        }
        Ok(())
    }
}
