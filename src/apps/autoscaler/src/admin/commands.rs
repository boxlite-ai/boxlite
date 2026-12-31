use super::{Command, Inventory, Result, Snapshot};
use crate::plan_store::{Control, NewPlan};
use cp_contracts::runner::drain::{Origin, Stage, Target};
use serde_json::{Value, json};

pub(super) struct Change {
    pub control: Control,
    pub plan: Option<NewPlan>,
    pub replace: Option<&'static str>,
    pub result: Value,
}

impl Command {
    pub(super) fn pointer(&self) -> Result<(&str, &str)> {
        let tag = self.tag.as_deref().ok_or("tag required")?;
        let hash = self.sha256.as_deref().ok_or("sha256 required")?;
        if tag.is_empty()
            || tag.len() > 128
            || !tag.as_bytes()[0].is_ascii_alphanumeric()
            || !tag
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            || hash.len() != 64
            || !hash
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        {
            return Err("invalid release pointer".into());
        }
        Ok((tag, hash))
    }
}

pub(super) fn decide(
    action: &str,
    cmd: &Command,
    state: &Snapshot,
    inventory: Option<&Inventory>,
    now: u64,
) -> Result<Change> {
    let mut c = state.control.clone();
    let mut plan = None;
    let mut replace = None;
    let mut result = json!({"action":action,"request_id":cmd.request_id,"status":"completed","release_id":cmd.release_id});
    let expiry = match cmd.ttl_ms {
        Some(0) => return Err("nonpositive ttl".into()),
        Some(t) => Some(now.checked_add(t).ok_or("expiration overflow")?),
        None => None,
    };
    let renewal = expiry.or_else(|| now.checked_add(900_000));
    let active = c.pause_state == "active";
    let release = cmd
        .release_id
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty() && s.len() <= 128);
    let owner = release && c.release_id == cmd.release_id;
    let paused = owner && c.pause_state == "paused" && c.renew_until_ms.is_some_and(|t| t > now);
    if cmd.expected_revision.is_some_and(|rev| rev != c.revision) {
        return Err("stale pool revision".into());
    }
    let inv = || {
        inventory
            .filter(|i| i.min_instances <= i.max_instances && i.config_version > 0)
            .ok_or("invalid inventory or limits")
    };
    match action {
        "candidates" | "release-drain" if active && release => {
            let i = inv()?;
            let floor = i
                .min_instances
                .max(state.manual("floor", now).unwrap_or_default());
            if !i.verified
                || i.instances == 0
                || i.instances != i.ready
                || i.inflight != 0
                || !matches!(i.mode.as_str(), "observe" | "scale_out")
                || i.max_instances > 4
                || i.instances > i.max_instances
                || state.has_inflight()
                || state.manual("takeover", now).is_some()
                || c.stable_candidate_tag.is_none()
                || c.stable_manifest_sha256.is_none()
                || c.scale_in_suspended
                || c.release_id.is_some()
                || cmd.expected_revision != Some(c.revision)
                || cmd.ttl_ms.is_some()
            {
                return Err("unsafe delegated replacement".into());
            }
            if action == "candidates" {
                cmd.pointer()?;
                if cmd.count != Some(i.instances)
                    || i.instances * 2 > i.max_instances
                    || floor > i.instances
                    || cmd.expected_tag != c.stable_candidate_tag
                    || cmd.expected_sha256 != c.stable_manifest_sha256
                    || cmd.tag == cmd.expected_tag
                    || cmd.candidate_request_id.is_some()
                {
                    return Err("invalid candidate envelope".into());
                }
                result["retiring"] = json!(
                    i.runners
                        .iter()
                        .map(|(rid, target)| (rid, &target["vm_instance_id"]))
                        .collect::<std::collections::BTreeMap<_, _>>()
                );
            } else {
                let rid = cmd.runner.as_ref().ok_or("missing replacement runner")?;
                let mut target = i.runners.get(rid).ok_or("unknown runner")?.clone();
                if i.ready <= floor
                    || target["runner_id"] != *rid
                    || target["stage"] != "planned"
                    || cmd.candidate_request_id.is_none()
                {
                    return Err("unsafe candidate drain".into());
                }
                target["plan_id"] = json!(cmd.request_id);
                target["candidate_request_id"] = json!(cmd.candidate_request_id);
                target["release_id"] = json!(cmd.release_id);
                plan = Some(NewPlan {
                    plan_id: cmd.request_id.clone(),
                    request_id: cmd.request_id.clone(),
                    action: "drain".into(),
                    target_count: 1,
                    config_version: i.config_version,
                    request_spec: target,
                    expires_at_ms: None,
                });
                result["status"] = json!("in_progress");
            }
        }
        "reserve" | "scale" | "drain" if active => {
            let i = inv()?;
            let mut spec = NewPlan {
                plan_id: cmd.request_id.clone(),
                request_id: cmd.request_id.clone(),
                action: action.into(),
                target_count: 1,
                config_version: i.config_version,
                request_spec: json!({"reason":cmd.reason}),
                expires_at_ms: expiry,
            };
            if action == "drain" {
                let runner = cmd.runner.as_ref().ok_or("runner required")?;
                if !i.verified
                    || i.ready
                        <= i.min_instances
                            .max(state.manual("floor", now).unwrap_or_default())
                    || c.stable_candidate_tag.is_none()
                    || i.mode != "auto"
                    || state.has_inflight()
                {
                    return Err("unsafe drain".into());
                }
                let mut target: Target =
                    serde_json::from_value(i.runners.get(runner).ok_or("unknown runner")?.clone())?;
                if target.runner_id != *runner
                    || target.stage != Stage::Planned
                    || target.operation_id.is_some()
                {
                    return Err("ambiguous drain identity".into());
                }
                target.plan_id.clone_from(&spec.plan_id);
                spec.request_spec = target.request_spec(Origin::Manual)?;
                result["status"] = json!("in_progress");
            } else {
                let requested = cmd.count.ok_or("count required")?;
                let target = requested.clamp(i.min_instances, i.max_instances);
                let kind = if action == "reserve" {
                    "floor"
                } else {
                    "takeover"
                };
                replace = Some(kind);
                spec.action = kind.into();
                spec.target_count = target;
                result["requested"] = json!(requested);
                result["target"] = json!(target);
                if requested != target {
                    result["limited_by"] = json!(if requested < target {
                        "minInstances"
                    } else {
                        "maxInstances"
                    });
                }
            }
            plan = Some(spec);
        }
        "auto" if active => replace = Some("takeover"),
        "suspend-scale-in" if active => {
            c.scale_in_suspended = true;
            c.suspend_until_ms = expiry;
        }
        "resume-scale-in" if active => {
            c.scale_in_suspended = false;
            c.suspend_until_ms = None;
        }
        "pause" if active && release && c.stable_candidate_tag.is_some() => {
            c.pause_state = "pausing".into();
            c.pause_reason = Some(cmd.reason.clone());
            c.pause_request_id = Some(cmd.request_id.clone());
            c.release_id = cmd.release_id.clone();
            c.paused_at_ms = Some(now);
            c.renew_until_ms = renewal;
            c.pause_tag = c.stable_candidate_tag.clone();
            c.pause_sha256 = c.stable_manifest_sha256.clone();
            result["status"] = json!("in_progress");
        }
        "renew" if owner && !active => c.renew_until_ms = renewal,
        "set-stable" if release && !state.has_inflight() => {
            cmd.pointer()?;
            let i = inv()?;
            let initial = c.stable_candidate_tag.is_none();
            if !i.verified
                || i.inflight != 0
                || i.ready != i.instances
                || (initial
                    && (!active
                        || i.mode != "observe"
                        || i.instances != 0
                        || !state.plans.is_empty()))
                || (!initial && (!paused || i.instances == 0))
                || cmd.expected_revision != Some(c.revision)
                || cmd.expected_tag != c.stable_candidate_tag
                || cmd.expected_sha256 != c.stable_manifest_sha256
            {
                return Err("stable pointer precondition failed".into());
            }
            c.stable_candidate_tag = cmd.tag.clone();
            c.stable_manifest_sha256 = cmd.sha256.clone();
        }
        "resume" if paused && !state.has_inflight() => {
            cmd.pointer()?;
            let i = inv()?;
            let original = c.pause_tag == cmd.tag && c.pause_sha256 == cmd.sha256;
            if cmd.tag != c.stable_candidate_tag
                || cmd.sha256 != c.stable_manifest_sha256
                || !i.verified
                || i.ready != i.instances
                || i.inflight != 0
                || !match cmd.outcome.as_deref() {
                    Some("ABORTED") => original && cmd.no_dispatch == Some(true),
                    Some("SUCCESS") => !original,
                    Some("ROLLED_BACK") => original,
                    _ => false,
                }
            {
                return Err("unconfirmed release outcome".into());
            }
            c.pause_state = "active".into();
            c.release_id = None;
            c.pause_request_id = None;
            c.pause_reason = None;
            c.paused_at_ms = None;
            c.renew_until_ms = None;
            c.pause_tag = None;
            c.pause_sha256 = None;
        }
        _ => return Err("command denied by pool state or owner".into()),
    }
    Ok(Change {
        control: c,
        plan,
        replace,
        result,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admin::Role;

    #[test]
    fn manual_drain_records_its_own_empty_host_requirement() -> Result<()> {
        use cp_contracts::samples::{State, native_host};
        let host = native_host(0, State::Ready).0;
        let runner = host.runner_id.clone();
        let target = crate::drain::Target::new("create-plan", "vm", &host)?;
        let state = Snapshot {
            control: serde_json::from_value(json!({
                "revision": 1, "pause_state":"active", "stable_candidate_tag":"v1",
                "scale_in_suspended":false
            }))?,
            plans: vec![],
        };
        let mut inventory = Inventory {
            mode: "auto".into(),
            config_version: 1,
            min_instances: 1,
            max_instances: 2,
            instances: 2,
            ready: 2,
            inflight: 0,
            deficit: 0,
            verified: true,
            runners: [(runner.clone(), json!(target))].into(),
        };
        let cmd = Command {
            request_id: uuid::Uuid::new_v4().to_string(),
            runner: Some(runner.clone()),
            ..Default::default()
        };
        let plan = decide("drain", &cmd, &state, Some(&inventory), 0)?
            .plan
            .unwrap();
        assert_eq!(plan.plan_id, cmd.request_id);
        assert_eq!(plan.request_spec["empty_only"], true);
        assert!(plan.request_spec.get("automatic").is_none());
        for field in ["empty_only", "automatic"] {
            let mut changed = json!(target);
            changed[field] = json!(true);
            inventory.runners.insert(runner.clone(), changed);
            assert!(decide("drain", &cmd, &state, Some(&inventory), 0).is_err());
        }
        Ok(())
    }

    #[test]
    fn ownership_expiry_and_rollback_guard_the_switch() -> Result<()> {
        let mut state = Snapshot {
            control: Control {
                revision: 1,
                pause_state: "active".into(),
                scale_in_suspended: true,
                stable_candidate_tag: None,
                stable_manifest_sha256: None,
                suspend_until_ms: None,
                renew_until_ms: None,
                release_id: None,
                pause_reason: None,
                pause_request_id: None,
                paused_at_ms: None,
                pause_tag: None,
                pause_sha256: None,
                writer_term: None,
            },
            plans: vec![],
        };
        let mut i = Inventory {
            mode: "observe".into(),
            instances: 0,
            inflight: 0,
            ready: 0,
            deficit: 0,
            config_version: 1,
            min_instances: 4,
            max_instances: 100,
            verified: true,
            runners: Default::default(),
        };
        let mut cmd = Command {
            release_id: Some("upgrade".into()),
            tag: Some("v1".into()),
            sha256: Some("a".repeat(64)),
            expected_revision: Some(1),
            ttl_ms: Some(50),
            count: Some(120),
            ..Default::default()
        };
        assert!(
            !Role::Read.allows("pause")
                && !Role::Ops.allows("set-stable")
                && !Role::Release.allows("scale")
        );
        for (action, kind) in [("reserve", "floor"), ("scale", "takeover")] {
            let change = decide(action, &cmd, &state, Some(&i), 0)?;
            assert_eq!(change.result["target"], 100);
            let mut snapshot = state.clone();
            snapshot.plans.push(crate::plan_store::Plan {
                spec: change.plan.unwrap(),
                status: "active".into(),
                summary: change.result,
                revision: 1,
            });
            assert!(!snapshot.has_inflight());
            assert_eq!(snapshot.plans.len(), 1);
            // A manual target can expire while the open plan remains in the snapshot.
            for (now, target) in [(49, Some(100)), (50, None)] {
                assert_eq!(snapshot.manual(kind, now), target);
                assert!(decide("set-stable", &cmd, &snapshot, Some(&i), now).is_err());
                let empty = decide("set-stable", &cmd, &state, Some(&i), now)?;
                assert_eq!(empty.control.stable_candidate_tag, cmd.tag);
                assert_eq!(empty.control.stable_manifest_sha256, cmd.sha256);
            }
        }
        for (inflight, ready) in [(1, 0), (0, 1)] {
            let inventory = Inventory {
                inflight,
                ready,
                ..i.clone()
            };
            assert!(decide("set-stable", &cmd, &state, Some(&inventory), 0).is_err());
        }
        i.instances = 1;
        assert!(decide("set-stable", &cmd, &state, Some(&i), 0).is_err());
        i.instances = 0;
        state.control = decide("set-stable", &cmd, &state, Some(&i), 0)?.control;
        state.control = decide("pause", &cmd, &state, None, 1)?.control;
        assert!(decide("scale", &cmd, &state, Some(&i), 2).is_err());
        state.control.pause_state = "paused".into();
        cmd.expected_tag = cmd.tag.clone();
        cmd.expected_sha256 = cmd.sha256.clone();
        cmd.tag = Some("v2".into());
        cmd.sha256 = Some("b".repeat(64));
        assert!(decide("set-stable", &cmd, &state, Some(&i), 5).is_err());
        i.instances = 1;
        i.ready = 1;
        assert!(decide("set-stable", &cmd, &state, Some(&i), 51).is_err());
        cmd.release_id = Some("old".into());
        assert!(decide("renew", &cmd, &state, None, 52).is_err());
        cmd.release_id = Some("upgrade".into());
        state.control = decide("renew", &cmd, &state, None, 53)?.control;
        state.control = decide("set-stable", &cmd, &state, Some(&i), 54)?.control;
        assert!(decide("set-stable", &cmd, &state, Some(&i), 54).is_err());
        cmd.outcome = Some("ABORTED".into());
        assert!(decide("resume", &cmd, &state, Some(&i), 55).is_err());
        std::mem::swap(&mut cmd.expected_tag, &mut cmd.tag);
        std::mem::swap(&mut cmd.expected_sha256, &mut cmd.sha256);
        state.control = decide("set-stable", &cmd, &state, Some(&i), 56)?.control;
        cmd.outcome = Some("ROLLED_BACK".into());
        let control = decide("resume", &cmd, &state, Some(&i), 57)?.control;
        assert!(control.scale_in_suspended);
        assert_eq!(control.stable_candidate_tag.as_deref(), Some("v1"));
        assert_eq!(control.pause_state, "active");
        Ok(())
    }
}
