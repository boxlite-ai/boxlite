use super::*;
#[path = "handoff.rs"]
mod handoff;

fn original_vm(rig: &Rig, sample: &cp_autoscaler::Sample, wrong_runner: bool) -> Test<Target> {
    let mut original = Target::new(&Uuid::new_v4().to_string(), "next-p1-0001", &sample.0)?;
    original.vm_instance_id = "9007199254740993".into();
    let mut identity = rig.inventory.verified.clone();
    identity.vm_instance_id = original.vm_instance_id.clone();
    if wrong_runner {
        identity.vm_instance_id = "9007199254740992".into();
    }
    original.runner_id = identity.runner_id(&rig.cfg.environment);
    original.runner_process_id = Uuid::new_v4().to_string();
    original.data_disk_ref = "data".into();
    Ok(original)
}

fn observed_disks(credentials_revoked: bool) -> cp_api::RemovalChecks {
    use cp_api::{DiskCheck, DiskState};
    cp_api::RemovalChecks {
        boot: DiskCheck {
            original_id: 11,
            name: "boot".into(),
            device: "boot".into(),
            auto_delete: true,
            state: DiskState::Absent,
        },
        data: DiskCheck {
            original_id: 12,
            name: "data".into(),
            device: "data".into(),
            auto_delete: false,
            state: DiskState::Present {
                id: 12,
                detached: true,
                handed_over: true,
            },
        },
        credentials_revoked,
    }
}

// A separate synthetic plan models a previously committed deletion. The
// unrelated live fixture Runner must never be contacted for its evidence.
async fn deleting(rig: &Rig, wrong_runner: bool) -> Test<(Executor, Target)> {
    use cp_api::Deletion;
    let sample = native::observe(rig, |(i, s, l)| i.can_create(s, l, now())).await?;
    let original = original_vm(rig, &sample, wrong_runner)?;
    let mut caller = executor(&original, &sample);
    plan(rig, &original, &caller.authority).await?;
    let target = original.transition(Stage::Deleting, 3);
    let vm = json!({
        "project":target.project_id,"zone":target.zone,"name":target.name,"id":target.vm_instance_id,
        "plan_id":Uuid::new_v4().to_string(),
        "disks":[{"name":"boot","device":"boot","auto_delete":true},
                 {"name":"data","device":"data","auto_delete":false}]
    });
    let result = sqlx::query(
        "UPDATE scaling_plan SET status='deleting', revision=revision+1,
          summary=$1::text::jsonb, operation_id='operation-1',
          target_instances=jsonb_build_array(request_spec || ($1::text::jsonb->'target')
            || jsonb_build_object('operation_id','operation-1'))
         WHERE plan_id=$2 AND revision=$3",
    )
    .bind(json!({"target":target,"operation_id":"operation-1","vm":vm}).to_string())
    .bind(&target.plan_id)
    .bind(caller.authority.plan_revision)
    .execute(rig.db.pool())
    .await?;
    assert_eq!(result.rows_affected(), 1);
    caller.authority.plan_revision += 1;
    caller
        .requests
        .push(("drain/removed".into(), serde_json::to_vec(&target)?));
    caller.authority.deletion = Some(Deletion {
        target: target.clone(),
        operation_id: "operation-1".into(),
        original_gone: true,
        protection_continuous: true,
    });
    caller.removal = Some(observed_disks(true));
    Ok((caller, target))
}

async fn saved_plan(rig: &Rig, target: &Target) -> Test<String> {
    Ok(
        sqlx::query_scalar("SELECT to_jsonb(p)::text FROM scaling_plan p WHERE plan_id=$1")
            .bind(&target.plan_id)
            .fetch_one(rig.db.pool())
            .await?,
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn an_expired_drain_still_needs_revocation_after_deletion() -> Test {
    let rig = runner().await?;
    let (mut caller, target) = deleting(&rig, false).await?;
    expire_plan(&rig, &target).await?;
    let before = saved_plan(&rig, &target).await?;
    caller.removal = Some(observed_disks(false));
    let (boxes, api) = peer(&rig, caller.clone()).await?;
    let report = response(
        api.post("drain/removed")
            .bearer_auth(&caller.token)
            .json(&target),
        200,
    )
    .await?;
    assert_eq!(report["disks_reconciled"], true);
    assert_eq!(report["credentials_revoked"], false);
    assert_eq!(saved_plan(&rig, &target).await?, before);
    drop(api);
    boxes.shutdown().await;
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn removed_preserves_each_missing_outcome_without_touching_the_host() -> Test {
    use cp_api::DiskState;
    let rig = runner().await?;
    let (caller, target) = deleting(&rig, false).await?;
    let before = saved_plan(&rig, &target).await?;
    let live = &rig.inventory.runner.runner_id;
    let row = rig.fields(Key::Registration(live)).await?;
    assert!(
        rig.fields(Key::Registration(&target.runner_id))
            .await?
            .is_empty()
    );
    for (case, disks, revocation) in [
        ("complete", true, true),
        ("no_revocation", true, false),
        ("data_replaced", false, true),
        ("still_attached", false, true),
        ("no_handover", false, true),
        ("boot_present", false, true),
        ("unknown", false, false),
    ] {
        let mut grant = caller.clone();
        let checks = grant.removal.as_mut().unwrap();
        checks.credentials_revoked = revocation;
        match case {
            "data_replaced" => {
                checks.data.state = DiskState::Present {
                    id: 13,
                    detached: true,
                    handed_over: true,
                }
            }
            "still_attached" => {
                checks.data.state = DiskState::Present {
                    id: 12,
                    detached: false,
                    handed_over: true,
                }
            }
            "no_handover" => {
                checks.data.state = DiskState::Present {
                    id: 12,
                    detached: true,
                    handed_over: false,
                }
            }
            "boot_present" => {
                checks.boot.state = DiskState::Present {
                    id: 11,
                    detached: true,
                    handed_over: true,
                }
            }
            "unknown" => checks.data.state = DiskState::Unknown,
            _ => {}
        }
        let (boxes, api) = peer(&rig, grant).await?;
        let report = api
            .scaler(caller.token.clone())?
            .confirm_removed(&target, "operation-1")
            .await?;
        assert_eq!(
            (report.disks_reconciled, report.credentials_revoked),
            (disks, revocation),
            "{case}"
        );
        assert_eq!(
            target
                .settled(true, report.disks_reconciled, report.credentials_revoked)
                .is_ok(),
            case == "complete"
        );
        assert_eq!(saved_plan(&rig, &target).await?, before);
        drop(api);
        boxes.shutdown().await;
    }
    assert_eq!(
        caller
            .removal_reads
            .load(std::sync::atomic::Ordering::Relaxed),
        7
    );
    let after = rig.fields(Key::Registration(live)).await?;
    for key in ["control_rev", "drain_plan_id", "draining", "retiring"] {
        assert_eq!(row.get(key), after.get(key));
    }
    assert!(
        rig.fields(Key::Registration(&target.runner_id))
            .await?
            .is_empty()
    );
    assert_eq!(rig.runner.progress().event_seq, 0);
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn removed_checks_original_identity_before_reading_revocation() -> Test {
    use std::sync::atomic::Ordering;
    let rig = runner().await?;
    let (caller, target) = deleting(&rig, false).await?;
    let before = saved_plan(&rig, &target).await?;
    for (case, status) in [
        ("unverified", 503),
        ("same_name", 409),
        ("wrong_uuid", 409),
        ("other_op", 409),
        ("present", 503),
        ("protection_gap", 503),
        ("no_operation", 409),
    ] {
        let mut grant = caller.clone();
        let deletion = grant.authority.deletion.as_mut().unwrap();
        match case {
            "same_name" => deletion.target.vm_instance_id = "9007199254740992".into(),
            "wrong_uuid" => deletion.target.delete_request_id = Uuid::new_v4().to_string(),
            "other_op" => deletion.operation_id = "operation-2".into(),
            "present" => deletion.original_gone = false,
            "protection_gap" => deletion.protection_continuous = false,
            "no_operation" => deletion.operation_id.clear(),
            "unverified" => grant.authority.deletion = None,
            _ => unreachable!(),
        }
        let (boxes, api) = peer(&rig, grant).await?;
        response(
            api.post("drain/removed")
                .bearer_auth(&caller.token)
                .json(&target),
            status,
        )
        .await?;
        assert_eq!(caller.removal_reads.load(Ordering::Relaxed), 0, "{case}");
        assert_eq!(saved_plan(&rig, &target).await?, before);
        drop(api);
        boxes.shutdown().await;
    }
    let (boxes, api) = peer(&rig, caller.clone()).await?;
    let request = || {
        api.post("drain/removed")
            .bearer_auth(&caller.token)
            .json(&target)
    };
    for (update, consistent) in [
        (
            "UPDATE scaling_plan SET operation_id=NULL WHERE plan_id=$1",
            false,
        ),
        (
            "UPDATE scaling_plan SET summary=summary-'operation_id' WHERE plan_id=$1",
            false,
        ),
        (
            "UPDATE scaling_plan SET target_instances=jsonb_build_array(request_spec || (summary->'target')) WHERE plan_id=$1",
            true,
        ),
    ] {
        sqlx::query(update)
            .bind(&target.plan_id)
            .execute(rig.db.pool())
            .await?;
        let stored = saved_plan(&rig, &target).await?;
        if consistent {
            // A lost receipt may have left all three stored IDs absent.
            response(request(), 200).await?;
        } else {
            response(request(), 409).await?;
            assert_eq!(caller.removal_reads.load(Ordering::Relaxed), 0);
        }
        assert_eq!(saved_plan(&rig, &target).await?, stored);
    }
    assert_eq!(caller.removal_reads.load(Ordering::Relaxed), 1);
    drop(api);
    boxes.shutdown().await;
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn removed_rejects_a_different_attachment_before_reading_revocation() -> Test {
    let rig = runner().await?;
    let (mut caller, target) = deleting(&rig, false).await?;
    // Both current sources agree on the wrong attachment. The original
    // registration and plan still refer to the retained data disk.
    sqlx::query(
        "UPDATE scaling_plan SET summary=jsonb_set(summary,'{vm,disks,1,name}',to_jsonb($2::text))
         WHERE plan_id=$1",
    )
    .bind(&target.plan_id)
    .bind("other")
    .execute(rig.db.pool())
    .await?;
    caller.removal.as_mut().unwrap().data.name = "other".into();
    let before = saved_plan(&rig, &target).await?;
    let (boxes, api) = peer(&rig, caller.clone()).await?;
    let error = response(
        api.post("drain/removed")
            .bearer_auth(&caller.token)
            .json(&target),
        409,
    )
    .await?;
    assert_eq!(error["code"], "runner_control_changed");
    assert_eq!(caller.removal_reads.load(Ordering::Relaxed), 0);
    assert_eq!(saved_plan(&rig, &target).await?, before);
    drop(api);
    boxes.shutdown().await;
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn removed_rejects_a_consistent_plan_bound_to_another_runner_uuid() -> Test {
    let rig = runner().await?;
    let (caller, target) = deleting(&rig, true).await?;
    let before = saved_plan(&rig, &target).await?;
    let (boxes, api) = peer(&rig, caller.clone()).await?;
    let result = response(
        api.post("drain/removed")
            .bearer_auth(&caller.token)
            .json(&target),
        409,
    )
    .await?;
    assert_eq!(result["code"], "runner_control_changed");
    assert_eq!(caller.removal_reads.load(Ordering::Relaxed), 0);
    assert_eq!(saved_plan(&rig, &target).await?, before);
    drop(api);
    boxes.shutdown().await;
    rig.shutdown().await
}
