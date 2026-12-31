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

// An unavailable quota service must not trap an already stopped Runner.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn expired_stop_cancels_before_quota_refresh() -> Result<()> {
    check_quota_outage(Origin::Manual).await
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn suspending_scale_in_cancels_an_automatic_stop_without_quota() -> Result<()> {
    check_quota_outage(Origin::Automatic).await
}

async fn check_quota_outage(origin: Origin) -> Result<()> {
    use crate::{gcp::Cloud, leader_election::held_term, plan_store::Store, service::Settings};
    use cp_common::telemetry::{Service, Telemetry};
    use std::sync::Arc;

    let database = std::env::var("CP_DATABASE_URL")?;
    let cache = std::env::var("CP_VALKEY_URL")?;
    for raw in [&database, &cache] {
        let url = url::Url::parse(raw)?;
        assert_eq!(url.host_str(), Some("127.0.0.1"));
        assert!(url.port().is_some() && url.query().is_none());
    }
    let db = cp_database::Database::connect(&database, &Default::default()).await?;
    let cache = cp_valkey::Valkey::connect(&cache, &Default::default()).await?;
    let env = format!("local-{}", Uuid::new_v4().simple());
    let at = now();
    let (mut info, mut snap, mut ledger) = native_host(at, State::Ready);
    info.runner_id = cp_gce::runner_id(&env, &info.project_id, &info.zone, &info.vm_instance_id);
    snap.runner_id.clone_from(&info.runner_id);
    ledger.runner_id.clone_from(&info.runner_id);
    let store = Store::new(db.clone(), &env, &info.region_id, &info.project_id)?;
    sqlx::query("INSERT INTO pool_control(env,pool_id,region_id,revision,stable_candidate_tag,stable_manifest_sha256)
                 VALUES($1,$2,$3,1,'v1',repeat('a',64))")
        .bind(&env)
        .bind(&store.pool_id)
        .bind(&info.region_id)
        .execute(db.pool())
        .await?;
    let (_term, grant) = held_term(&env)?;
    let snapshot = store.takeover(&grant).await?;
    let id = Uuid::new_v4().to_string();
    let original = Target::new(&id, "host", &info)?;
    let spec = NewPlan {
        plan_id: id.clone(),
        request_id: match origin {
            Origin::Automatic => Uuid::new_v4().to_string(),
            _ => id.clone(),
        },
        action: "drain".into(),
        target_count: 1,
        config_version: 1,
        request_spec: original.request_spec(origin)?,
        expires_at_ms: None,
    };
    let planned = store.create(&grant, &snapshot, &spec).await?;
    let stopped = original.transition(Stage::Draining, 2);
    store
        .advance(&grant, &planned, "draining", json!({"target":stopped}))
        .await?;
    info.control_rev = 2;
    info.draining = true;
    snap.applied_control_rev = Some(2);
    snap.accepting_create = false;
    snap.accepting_start = false;
    assert!(info.sample_matches(&snap, &ledger, at));
    let pool = cp_contracts::samples::pool();
    let machine = pool.regions[0].machine_types[0].clone();
    let vm: Vm = serde_json::from_value(json!({
        "project":info.project_id, "id":info.vm_instance_id, "zone":info.zone,
        "name":original.name, "plan_id":"batch", "machine":machine, "status":"RUNNING",
        "labels":{}, "disks":[], "fingerprint":"test"
    }))?;
    let frozen = Frozen {
        candidate: crate::gcp::Candidate {
            zone: vm.zone.clone(),
            machine,
            cost: 1,
            charges: Default::default(),
            physical: info.physical,
            capabilities: info.capabilities.clone(),
        },
        project: vm.project.clone(),
        image_digest: Some(info.image_digest.clone()),
        program: None,
        release_candidate: None,
        count: 1,
    };
    let observe = |vm: Vm| Observation {
        reading: Reading {
            config: pool.clone(),
            samples: vec![(info.clone(), snap.clone(), ledger.clone())],
            grants: vec![],
            waiting: vec![],
        },
        machines: vec![vm],
        at,
    };
    let mut controller = Controller {
        version: pool.config_version,
        frozen: [("batch".into(), frozen)].into(),
        ..Default::default()
    };
    let settings = Settings {
        pool: pool.clone(),
        gcp: serde_json::from_str(include_str!("../../../tests/fixtures/gcp.json"))?,
        mode: "auto".into(),
        reserve_ratio: 0.1,
        test_scale_in: false,
        slices: vec!["0".into()],
    };
    let offline = "http://127.0.0.1:1";
    let (telemetry, _exporter) = Telemetry::init(Service::Autoscaler, offline, 1000, 64)?;
    let rt = Runtime {
        cloud: Cloud::local(settings.gcp.clone(), offline)?,
        settings,
        store,
        pods: Arc::default(),
        cache: Arc::new(cache),
        api: cp_http::Client::local(offline, Default::default())?,
        telemetry,
    };
    // Quota is unavailable and neither cancellation condition applies yet.
    assert!(
        controller
            .step(&rt, Some(&grant), observe(vm.clone()))
            .await
            .is_err()
    );
    assert_eq!(rt.store.snapshot().await?.plans[0].status, "draining");
    sqlx::query(
        "UPDATE pool_control SET scale_in_suspended=true, revision=revision+1
         WHERE env=$1 AND pool_id=$2 AND pause_state='active'",
    )
    .bind(&env)
    .bind(&rt.store.pool_id)
    .execute(db.pool())
    .await?;
    let suspended = rt.store.snapshot().await?;
    assert!(suspended.control.scale_in_suspended);
    assert!(suspended.plans[0].spec.expires_at_ms.is_none());
    if origin == Origin::Manual {
        // Suspension alone cannot cancel an operator's drain.
        assert!(
            controller
                .step(&rt, Some(&grant), observe(vm.clone()))
                .await
                .is_err()
        );
        assert_eq!(rt.store.snapshot().await?.plans[0].status, "draining");
        sqlx::query(
            "UPDATE scaling_plan SET expires_at=to_timestamp($1::bigint/1000.0) WHERE plan_id=$2",
        )
        .bind(i64::try_from(at)?)
        .bind(&id)
        .execute(db.pool())
        .await?;
    }

    // Matching the instance ID alone cannot replace the creation history.
    let mut wrong = vm.clone();
    wrong.machine = "different-machine".into();
    assert!(
        controller
            .step(&rt, Some(&grant), observe(wrong))
            .await
            .is_err()
    );
    assert_eq!(rt.store.snapshot().await?.plans[0].status, "draining");

    let result = controller.step(&rt, Some(&grant), observe(vm)).await;
    let after = rt.store.snapshot().await?;
    assert_eq!(after.plans[0].status, "cancelling", "{result:?}");
    result?;
    assert!(controller.quota.is_none());
    Ok(())
}
