use super::*;
use cp_contracts::samples::{State, native_host};

#[test]
fn reentry_checks_the_original_instance_and_policy_before_progress() -> Result<()> {
    let env = "local";
    let mut host = native_host(0, State::Ready).0;
    host.runner_id = cp_gce::runner_id(env, &host.project_id, &host.zone, &host.vm_instance_id);
    for origin in [
        Origin::Manual,
        Origin::Automatic,
        Origin::Release {
            release_id: Uuid::new_v4(),
            candidate_request_id: Uuid::new_v4(),
        },
    ] {
        let id = Uuid::new_v4().to_string();
        let original = Target::new(&id, "vm", &host)?;
        let deleting = original.transition(Stage::Deleting, original.control_rev + 2);
        let mut plan = Plan {
            spec: NewPlan {
                plan_id: id.clone(),
                request_id: match origin {
                    Origin::Manual | Origin::Release { .. } => id,
                    Origin::Automatic => Uuid::new_v4().to_string(),
                },
                action: "drain".into(),
                target_count: 1,
                config_version: 1,
                request_spec: original.request_spec(origin)?,
                expires_at_ms: None,
            },
            status: "planned".into(),
            summary: json!({}),
            revision: 0,
        };
        assert_eq!(verified_target(env, &plan)?, (original.clone(), origin));
        plan.status = "deleting".into();
        plan.summary = json!({"target": deleting});
        assert_eq!(verified_target(env, &plan)?, (deleting.clone(), origin));
        assert!(verified_target("another", &plan).is_err());

        let mut changed = plan.clone();
        changed.spec.request_spec["empty_only"] = json!(false);
        assert!(verified_target(env, &changed).is_err());
        changed = plan.clone();
        changed.status = "draining".into();
        assert!(verified_target(env, &changed).is_err());
        changed = plan.clone();
        changed.summary["target"]["delete_request_id"] = json!(Uuid::new_v4().to_string());
        assert!(verified_target(env, &changed).is_err());

        // A replacement can reuse the VM name. Even matching projections must
        // carry the Runner UUID derived from that exact numeric instance ID.
        let replacement = (original.vm_instance_id.parse::<u64>()? + 1).to_string();
        plan.spec.request_spec["vm_instance_id"] = json!(replacement);
        plan.summary["target"]["vm_instance_id"] = json!(replacement);
        assert!(verified_target(env, &plan).is_err());
    }
    Ok(())
}
