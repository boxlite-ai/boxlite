//! A release can reserve one matching cohort in a single decision transaction.
//! These plans never authorize ordinary autoscaling or a controller GCE write.
use super::*;
use crate::gcp::Batch;
use crate::plan_store::NewPlan;

impl<V: Verifier> Admin<V> {
    /// The read token cannot obtain a cloud mutation envelope. The release
    /// client additionally journals the command before sending it to a Mac.
    pub(super) async fn delivery(&self, id: &str) -> Result<Value> {
        if !self.verifier.native_replacement() || Uuid::parse_str(id)?.is_nil() {
            return Err("delivery not enabled".into());
        }
        let (actor, command, result) = self.stored(id).await?.ok_or("unknown delivery")?;
        let mut op: Value = serde_json::from_str(&result)?;
        let command: Value = serde_json::from_str(&command)?;
        let state = self.store.snapshot().await?;
        let c = &state.control;
        if actor != "Release"
            || c.pause_state != "active"
            || c.release_id.is_some()
            || c.scale_in_suspended
            || op["revision"] != c.revision
            || op["request_id"] != id
            || op["release_id"] != command["parameters"]["release_id"]
        {
            return Err("stale replacement claim".into());
        }
        match op["action"].as_str() {
            Some("candidates") => {
                let mut rows = Vec::new();
                for entry in op["plans"].as_array().ok_or("missing delivery plans")? {
                    let p = self
                        .store
                        .history(entry["plan_id"].as_str().ok_or("bad plan")?)
                        .await?
                        .ok_or("missing delivery plan")?;
                    if p.spec.action != "create"
                        || p.spec.request_id != entry["request_id"]
                        || p.summary["executor"] != "mac"
                        || p.summary["candidate_request_id"] != id
                        || p.summary["release_id"] != op["release_id"]
                    {
                        return Err("foreign candidate plan".into());
                    }
                    let fresh = p.status == "submitting"
                        && p.spec.expires_at_ms.unwrap_or_default() > now()? + 30_000
                        && p.summary["operation_id"].is_null()
                        && p.summary["issuer_targets"]
                            .as_object()
                            .is_none_or(|v| v.is_empty());
                    rows.push(
                        json!({"batch":p.spec.request_spec,"phase":p.status,"fresh":fresh,
                        "issuer_targets":p.summary["issuer_targets"]}),
                    );
                }
                op["deliveries"] = json!(rows);
            }
            Some("release-drain") => {
                let p = state
                    .plans
                    .iter()
                    .find(|p| p.spec.plan_id == id)
                    .ok_or("no pending drain")?;
                if p.spec.action != "drain"
                    || p.status != "deleting"
                    || p.summary["executor"] != "mac"
                    || p.spec.request_spec["release_id"] != op["release_id"]
                    || p.summary["target"]["stage"] != "deleting"
                    || p.summary["target"]["plan_id"] != id
                    || p.summary["target"]["vm_instance_id"] != p.summary["vm"]["id"]
                {
                    return Err("no verified retirement".into());
                }
                op["target"] = p.summary["target"].clone();
                op["origin"] = p.summary["vm"]["plan_id"].clone();
                op["candidate_request_id"] = p.spec.request_spec["candidate_request_id"].clone();
            }
            _ => return Err("not a release delivery".into()),
        }
        if self.store.snapshot().await?.control != *c {
            return Err("pool changed while reading".into());
        }
        Ok(op)
    }

    pub(super) async fn replacement(
        &self,
        action: &str,
        cmd: &Command,
        prior: &Snapshot,
        inv: &Inventory,
    ) -> Result<Vec<Batch>> {
        if !self.verifier.native_replacement()
            || self.store.env != "ultra"
            || self.store.region != "us-east5"
            || inv.runners.len() != inv.instances as usize
            || Uuid::parse_str(cmd.release_id.as_deref().ok_or("missing release")?)?.is_nil()
        {
            return Err("replacement delegation unavailable".into());
        }
        commands::decide(action, cmd, prior, Some(inv), now()?)?;
        if action == "candidates" {
            let (tag, pin) = cmd.pointer()?;
            self.verifier
                .running(
                    cmd.expected_tag.as_deref().ok_or("missing base")?,
                    cmd.expected_sha256.as_deref().ok_or("missing digest")?,
                )
                .await?;
            return self.verifier.candidates(tag, pin, inv).await;
        }

        let parent = cmd
            .candidate_request_id
            .as_ref()
            .ok_or("missing candidate request")?;
        let (actor, params, result) = self
            .stored(parent)
            .await?
            .ok_or("unknown candidate request")?;
        let command: Value = serde_json::from_str(&params)?;
        let receipt: Value = serde_json::from_str(&result)?;
        let args = &command["parameters"];
        let rid = cmd.runner.as_ref().ok_or("missing runner")?;
        let plans = receipt["plans"]
            .as_array()
            .ok_or("missing delivery requests")?;
        if actor != "Release"
            || command["action"] != "candidates"
            || args["release_id"] != json!(cmd.release_id)
            || args["expected_tag"] != json!(prior.control.stable_candidate_tag)
            || args["expected_sha256"] != json!(prior.control.stable_manifest_sha256)
            || receipt["retiring"][rid] != inv.runners[rid]["vm_instance_id"]
            || plans.is_empty()
            || plans.len() != args["count"].as_u64().ok_or("missing count")? as usize
            || inv.ready as usize <= plans.len()
        {
            return Err("drain outside candidate release".into());
        }
        let mut hosts = std::collections::HashSet::new();
        for id in plans {
            let p = self
                .store
                .history(id["plan_id"].as_str().ok_or("missing candidate plan")?)
                .await?
                .ok_or("candidate plan gone")?;
            let targets = p.summary["issuer_targets"]
                .as_object()
                .ok_or("unverified delivery")?;
            let host = targets.keys().next().ok_or("missing delivery")?;
            if p.status != "delivered"
                || p.spec.action != "create"
                || p.spec.config_version != inv.config_version
                || p.spec.request_id != id["request_id"]
                || p.spec.request_spec["tag"] != args["tag"]
                || p.spec.request_spec["manifest_sha256"] != args["sha256"]
                || targets.len() != 1
                || !hosts.insert(host.clone())
                || !inv.runners.iter().any(|(k, t)| {
                    k != rid && t["vm_instance_id"] == *host && t["plan_id"] == p.spec.plan_id
                })
            {
                return Err("candidate not confirmed and ready".into());
            }
        }
        Ok(Vec::new())
    }

    pub(super) async fn record_candidates(
        &self,
        tx: &mut sqlx::Transaction<'static, sqlx::Postgres>,
        cmd: &Command,
        batches: Vec<Batch>,
    ) -> Result<Value> {
        if batches.len() != cmd.count.ok_or("missing count")? as usize {
            return Err("incomplete batch".into());
        }
        let mut plans = Vec::new();
        for b in batches {
            if b.count != 1
                || b.pool_id != self.store.pool_id
                || b.region != self.store.region
                || Some(&b.tag) != cmd.tag.as_ref()
                || Some(&b.manifest_sha256) != cmd.sha256.as_ref()
                || b.boot_program().is_none()
            {
                return Err("wrong delegated candidate".into());
            }
            let spec = NewPlan {
                plan_id: b.plan_id.clone(),
                request_id: b.request_id.clone(),
                action: "create".into(),
                target_count: 1,
                config_version: b.config_version,
                request_spec: serde_json::to_value(&b)?,
                expires_at_ms: Some(now()? + 300_000),
            };
            self.store.insert(tx, &spec, "submitting").await?;
            let summary = json!({"executor":"mac","candidate_request_id":cmd.request_id,"release_id":cmd.release_id});
            let updated = sqlx::query("UPDATE scaling_plan SET summary=$3::text::jsonb WHERE plan_id=$1 AND request_id=$2 AND status='submitting' AND revision=1")
                .bind(&spec.plan_id).bind(&spec.request_id).bind(summary.to_string()).execute(&mut **tx).await?;
            if updated.rows_affected() != 1 {
                return Err("candidate claim not unique".into());
            }
            plans.push(json!({"plan_id":b.plan_id, "request_id":b.request_id}));
        }
        Ok(json!(plans))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candidate_limits_and_drain_require_the_separate_release_authority() -> Result<()> {
        use cp_contracts::{
            runner::drain::{Origin, Target},
            samples::{State, native_host},
        };
        let mut host = native_host(1, State::Ready).0;
        host.runner_id = "old".into();
        host.vm_instance_id = "1".into();
        let mut old = Target::new(&Uuid::new_v4().to_string(), "old", &host)?;
        let mut state = Snapshot {
            control: serde_json::from_value(json!({
                "revision":10, "pause_state":"active", "scale_in_suspended":false,
                "stable_candidate_tag":"r1", "stable_manifest_sha256":"1".repeat(64)
            }))?,
            plans: vec![],
        };
        let mut inv = Inventory {
            mode: "observe".into(),
            config_version: 1,
            min_instances: 1,
            max_instances: 4,
            instances: 2,
            ready: 2,
            inflight: 0,
            deficit: 0,
            verified: true,
            runners: BTreeMap::from([
                ("old".into(), json!(old)),
                (
                    "other".into(),
                    json!({"runner_id":"other","vm_instance_id":"2","stage":"planned"}),
                ),
            ]),
        };
        let mut command = Command {
            request_id: Uuid::new_v4().to_string(),
            release_id: Some(Uuid::new_v4().to_string()),
            count: Some(2),
            expected_revision: Some(10),
            expected_tag: Some("r1".into()),
            expected_sha256: Some("1".repeat(64)),
            tag: Some("r2".into()),
            sha256: Some("2".repeat(64)),
            ..Default::default()
        };
        for action in ["candidates", "release-drain"] {
            assert!(
                !Role::Read.allows(action)
                    && !Role::Ops.allows(action)
                    && Role::Release.allows(action)
            );
        }
        for mode in ["observe", "scale_out"] {
            inv.mode = mode.into();
            let decision = commands::decide("candidates", &command, &state, Some(&inv), 0)?;
            assert_eq!(decision.result["retiring"], json!({"old":"1","other":"2"}));
            assert_eq!(decision.control, state.control);
            for invalid in [
                Inventory {
                    max_instances: 3,
                    ..inv.clone()
                },
                Inventory {
                    inflight: 1,
                    ..inv.clone()
                },
                Inventory {
                    verified: false,
                    ..inv.clone()
                },
                Inventory {
                    mode: "auto".into(),
                    ..inv.clone()
                },
                Inventory {
                    ready: 1,
                    ..inv.clone()
                },
            ] {
                assert!(
                    commands::decide("candidates", &command, &state, Some(&invalid), 0).is_err()
                );
            }
        }
        command.runner = Some("old".into());
        assert!(commands::decide("drain", &command, &state, Some(&inv), 0).is_err());
        assert!(commands::decide("release-drain", &command, &state, Some(&inv), 0).is_err());
        command.candidate_request_id = Some(Uuid::new_v4().to_string());
        let decision = commands::decide("release-drain", &command, &state, Some(&inv), 0)?;
        let drain = decision.plan.ok_or("missing release drain")?;
        assert_eq!(drain.request_spec["release_id"], json!(command.release_id));
        assert_eq!(
            drain.request_spec["candidate_request_id"],
            json!(command.candidate_request_id)
        );
        assert_eq!(drain.action, "drain");
        old.plan_id.clone_from(&command.request_id);
        let origin = Origin::Release {
            release_id: Uuid::parse_str(command.release_id.as_deref().unwrap())?,
            candidate_request_id: Uuid::parse_str(
                command.candidate_request_id.as_deref().unwrap(),
            )?,
        };
        assert_eq!(
            Target::original(&drain.plan_id, &drain.request_id, drain.request_spec),
            Some((old, origin))
        );
        state.control.scale_in_suspended = true;
        assert!(commands::decide("release-drain", &command, &state, Some(&inv), 0).is_err());
        Ok(())
    }
}
