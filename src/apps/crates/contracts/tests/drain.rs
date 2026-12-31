use cp_contracts::{
    runner::drain::{Origin, Stage, Target},
    samples::{State, native_host},
    types::MAX_LUA,
};
use serde_json::json;
use uuid::Uuid;

#[test]
fn an_unconfirmed_control_can_retry_after_disk_growth_without_adopting_capacity() {
    let now = 100;
    let (mut info, mut sample, mut ledger) = native_host(now, State::Draining);
    info.draining = false;
    info.control_rev = 3;
    sample.applied_control_rev = Some(2);
    sample.heartbeat_seq += 1;
    sample.snapshot_seq = sample.heartbeat_seq;
    sample.physical.disk_bytes *= 2;
    let original = info.physical;
    let mut outstanding = Default::default();

    assert!(info.pending_control(&sample, &ledger, now));
    assert!(!info.sample_matches(&sample, &ledger, now));
    assert!(!info.adopt(&sample, &mut ledger, now, &mut outstanding));
    assert_eq!(info.physical, original);
    for invalid in 0..3 {
        let mut other = sample.clone();
        match invalid {
            0 => other.physical.cpu_milli += 1,
            1 => other.physical.memory_mib += 1,
            _ => other.physical.disk_bytes = 0,
        }
        assert!(!info.pending_control(&other, &ledger, now));
    }

    sample.heartbeat_seq += 1;
    sample.snapshot_seq = sample.heartbeat_seq;
    sample.applied_control_rev = Some(3);
    sample.accepting_create = true;
    sample.accepting_start = true;
    assert!(info.adopt(&sample, &mut ledger, now, &mut outstanding));
    assert_eq!(info.physical, sample.physical);
    assert!(info.can_create(&sample, &ledger, now));
}

#[test]
fn original_policy_is_separate_from_the_wire_target() {
    let plan = Uuid::new_v4().to_string();
    let request = Uuid::new_v4().to_string();
    let target = Target::new(&plan, "original", &native_host(0, State::Ready).0).unwrap();
    let manual = target.request_spec(Origin::Manual).unwrap();
    let automatic = target.request_spec(Origin::Automatic).unwrap();
    let load = |id: &str, spec| Target::original(&plan, id, spec);
    assert_eq!(
        load(&plan, manual.clone()),
        Some((target.clone(), Origin::Manual))
    );
    assert_eq!(
        load(&request, automatic.clone()),
        Some((target.clone(), Origin::Automatic))
    );
    assert!(load(&request, manual.clone()).is_none());
    assert!(load(&plan, automatic.clone()).is_none());
    assert!(load(&target.delete_request_id, automatic.clone()).is_none());
    assert!(load(&Uuid::nil().to_string(), automatic.clone()).is_none());
    assert!(load("00000000-0000-4000-0000-000000000001", automatic.clone()).is_none());
    assert!(serde_json::from_value::<Target>(automatic.clone()).is_err());
    for (id, spec) in [(&plan, manual), (&request, automatic)] {
        for policy in [json!(false), json!(1), json!("true"), json!(null)] {
            let mut changed = spec.clone();
            changed["empty_only"] = policy;
            assert!(load(id, changed).is_none());
        }
        let mut missing = spec.clone();
        missing.as_object_mut().unwrap().remove("empty_only");
        assert!(load(id, missing).is_none());
        for (field, value) in [
            ("automatic", json!(false)),
            ("unrecognized", json!(true)),
            ("delete_request_id", json!(plan)),
            ("control_rev", json!(0)),
            ("control_rev", json!(MAX_LUA - 1)),
            ("stage", json!("deleting")),
            ("operation_id", json!("injected")),
            ("vm_instance_id", json!("07")),
            ("vm_instance_id", json!(7)),
        ] {
            let mut changed = spec.clone();
            changed[field] = value;
            assert!(load(id, changed).is_none(), "{field}");
        }
    }
}

#[test]
fn a_release_drain_keeps_both_request_ids_out_of_the_wire_target() {
    let plan = Uuid::new_v4().to_string();
    let target = Target::new(&plan, "original", &native_host(0, State::Ready).0).unwrap();
    let origin = Origin::Release {
        release_id: Uuid::new_v4(),
        candidate_request_id: Uuid::new_v4(),
    };
    let spec = target.request_spec(origin).unwrap();
    let load = |spec| Target::original(&plan, &plan, spec);
    assert_eq!(load(spec.clone()), Some((target, origin)));
    assert!(serde_json::from_value::<Target>(spec.clone()).is_err());
    assert!(Target::original(&plan, &Uuid::new_v4().to_string(), spec.clone()).is_none());
    for field in ["release_id", "candidate_request_id"] {
        let mut missing = spec.clone();
        missing.as_object_mut().unwrap().remove(field);
        assert!(load(missing).is_none());
        for value in [json!(Uuid::nil().to_string()), json!(""), json!(1)] {
            let mut invalid = spec.clone();
            invalid[field] = value;
            assert!(load(invalid).is_none());
        }
    }
    for (field, value) in [
        ("candidate_request_id", json!(plan)),
        ("automatic", json!(true)),
        ("empty_only", json!(true)),
    ] {
        let mut mixed = spec.clone();
        mixed[field] = value;
        assert!(load(mixed).is_none());
    }
}

#[test]
fn only_phase_and_revision_can_advance_from_the_original_request() {
    let plan = Uuid::new_v4().to_string();
    let mut target = Target::new(&plan, "original", &native_host(0, State::Ready).0).unwrap();
    target.control_rev = MAX_LUA - 2;
    let request = target.request_spec(Origin::Manual).unwrap();
    let (original, _) = Target::original(&plan, &plan, request).unwrap();
    for (stage, delta) in [
        (Stage::Planned, 0),
        (Stage::Draining, 1),
        (Stage::Cancelling, 0),
        (Stage::Cancelling, 1),
        (Stage::Resuming, 1),
        (Stage::Resuming, 2),
        (Stage::Deleting, 2),
    ] {
        let projected = target.transition(stage, target.control_rev + delta);
        assert!(projected.valid_request());
        assert!(original.allows_projection(&projected));
        let mut changed = projected;
        changed.vm_instance_id = "8".into();
        assert!(!original.allows_projection(&changed));
    }
    for (stage, delta) in [
        (Stage::Planned, 1),
        (Stage::Draining, 2),
        (Stage::Resuming, 0),
        (Stage::Resuming, 3),
        (Stage::Deleting, 1),
        (Stage::Cancelled, 2),
        (Stage::Deleted, 2),
    ] {
        assert!(!original.allows_projection(&target.transition(stage, target.control_rev + delta)));
    }
    assert!(
        !target
            .transition(Stage::Deleting, MAX_LUA + 1)
            .valid_request()
    );
    let mut malformed = json!(target);
    malformed.as_object_mut().unwrap().remove("operation_id");
    assert!(serde_json::from_value::<Target>(malformed).is_err());
}
