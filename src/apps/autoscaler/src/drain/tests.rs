use super::*;
use cp_contracts::samples::{State, native_host as host};
use std::sync::Mutex;

#[path = "../../../crates/clients/http/tests/support/mod.rs"]
mod recorder;

// Read the actual client's result, including its checks on the returned target.
async fn removed(
    target: &Target,
    revision: u64,
    operation: Option<&str>,
    disk: bool,
    credentials: bool,
) -> Result<Removal> {
    let reply = serde_json::json!({
        "target": target, "action":"removed", "control_rev":revision, "fence_owner":target.plan_id,
        "reservations_closed":true, "prior_dispatches_checked":true, "other_stops_cleared":true,
        "migration_settled":true, "runner_accepting":false, "inventory":null,
        "operation_id":operation, "disks_reconciled":disk, "credentials_revoked":credentials
    });
    let mut server =
        recorder::Server::start(move |_| recorder::reply(200, reply.to_string())).await;
    let client = cp_http::Client::local(&server.url, Default::default())?;
    let result = Api::new(client)
        .confirm_removed(target, "operation-1")
        .await;
    let (_, request) = server.next().await;
    assert_eq!(request.uri().path(), "/internal/runner/drain/removed");
    assert_eq!(serde_json::from_slice::<Target>(request.body())?, *target);
    result
}

#[tokio::test]
async fn removed_requires_the_original_retirement_revision() -> Result<()> {
    let t = Target::new("plan", "vm", &host(0, State::Ready).0)?.transition(Stage::Deleting, 3);
    removed(&t, 3, Some("operation-1"), true, true).await?;
    assert!(
        removed(&t, 2, Some("operation-1"), true, true)
            .await
            .is_err(),
        "accepted the old stop revision"
    );
    assert!(
        removed(&t, 4, Some("operation-1"), true, true)
            .await
            .is_err(),
        "accepted a different decision"
    );
    Ok(())
}

#[tokio::test]
async fn removed_keeps_disk_and_credential_results_distinct() -> Result<()> {
    let t = Target::new("plan", "vm", &host(0, State::Ready).0)?.transition(Stage::Deleting, 3);
    let only_disk = removed(&t, 3, Some("operation-1"), true, false).await?;
    let only_credentials = removed(&t, 3, Some("operation-1"), false, true).await?;
    assert_ne!(only_disk, only_credentials);
    Ok(())
}

#[tokio::test]
async fn removed_needs_the_operation_found_by_compute() -> Result<()> {
    let t = Target::new("plan", "vm", &host(0, State::Ready).0)?.transition(Stage::Deleting, 3);
    for id in [None, Some(" "), Some("operation-2")] {
        assert!(
            removed(&t, 3, id, true, true).await.is_err(),
            "accepted {id:?}"
        );
    }
    Ok(())
}

#[derive(Default)]
struct Mock {
    calls: Mutex<Vec<String>>,
    fault: &'static str,
}

impl Control for Mock {
    async fn call(&self, action: &str, target: &Target) -> Result<Report> {
        self.calls.lock().unwrap().push(action.into());
        if self.fault == "timeout" {
            return Err("connection lost".into());
        }
        let resumed =
            action == "resume" || target.stage == Stage::Resuming || self.fault == "lost_reply";
        Ok(Report {
            target: target.clone(),
            action: action.into(),
            control_rev: if resumed || (action == "retire" && self.fault != "same_stop") {
                3
            } else {
                2
            },
            fence_owner: if self.fault == "owner" {
                "foreign".into()
            } else {
                target.plan_id.clone()
            },
            reservations_closed: !resumed,
            prior_dispatches_checked: self.fault != "late",
            other_stops_cleared: self.fault != "fault",
            migration_settled: self.fault != "migration",
            runner_accepting: resumed && self.fault != "probe",
            operation_id: None,
            disks_reconciled: false,
            credentials_revoked: false,
            inventory: Some(Inventory {
                reservations: u64::from(self.fault == "reserved"),
                authorized_attempts: 0,
                pg_owners: 0,
                local_boxes: 0,
                active_sessions: 0,
                retained_data: u64::from(self.fault == "disk"),
                pending_cleanup: 0,
                pending_results: 0,
                accepted_operations: u64::from(self.fault == "uncommitted"),
                usage_persisted: true,
                inventory_complete: true,
                runner_retired: true,
                ledger_epoch: 1,
                stream_epoch: 1,
                event_seq: 0,
                snapshot_seq: 1,
            }),
        })
    }
}

fn stopped() -> Sample {
    let mut s = host(0, State::Draining);
    s.0.control_rev = 2;
    s.1.applied_control_rev = Some(2);
    s
}

#[tokio::test]
async fn stop_revision_cannot_confirm_retirement() {
    let ready = host(0, State::Ready);
    let api = Mock {
        fault: "same_stop",
        ..Default::default()
    };
    let t = Target::new("plan", "vm", &ready.0).unwrap();
    let draining = advance(&api, &t, &ready, 1, Intent::Proceed).await.unwrap();
    let mut sample = stopped();
    sample.1.retiring = true;
    sample.1.retired = true;
    assert!(
        advance(&api, &draining, &sample, 1, Intent::Proceed)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn uncertain_evidence_never_authorizes_deletion_or_blind_retry() {
    let ready = host(0, State::Ready);
    let api = Mock::default();
    let t = Target::new("plan", "vm", &ready.0).unwrap();
    let draining = advance(&api, &t, &ready, 1, Intent::Proceed).await.unwrap();
    assert_eq!(draining.stage, Stage::Draining);
    let sample = stopped();
    let recovered = advance(&api, &t, &sample, 1, Intent::Proceed)
        .await
        .unwrap();
    assert_eq!(draining, recovered);
    assert!(
        advance(&api, &draining, &sample, 1, Intent::Proceed)
            .await
            .is_err()
    );
    let mut sample = sample;
    sample.0.control_rev = 3;
    sample.1.applied_control_rev = Some(3);
    sample.1.retiring = true;
    assert!(
        advance(&api, &draining, &sample, 1, Intent::Proceed)
            .await
            .is_err()
    );
    sample.1.retired = true;
    for fault in [
        "timeout",
        "owner",
        "late",
        "disk",
        "migration",
        "uncommitted",
        "reserved",
        "fault",
    ] {
        let bad = Mock {
            fault,
            ..Mock::default()
        };
        assert!(
            advance(&bad, &draining, &sample, 1, Intent::Proceed)
                .await
                .is_err(),
            "{fault}"
        );
    }
    for issue in 0..5 {
        let mut next = sample.clone();
        match issue {
            0 => next.0.runner_process_id = "other".into(),
            1 => next.0.vm_instance_id = "other".into(),
            2 => next.1.event_seq += 1,
            3 => next.1.heartbeat_valid_until_ms = 1,
            _ => next.1.pending_exec_events += 1,
        }
        assert!(
            advance(&api, &draining, &next, 1, Intent::Proceed)
                .await
                .is_err()
        );
    }
    assert_eq!(
        advance(&api, &draining, &sample, 1, Intent::Hold)
            .await
            .unwrap(),
        draining
    );
    let deleting = advance(&api, &draining, &sample, 1, Intent::Proceed)
        .await
        .unwrap();
    assert_eq!(deleting.stage, Stage::Deleting);
    assert_eq!(deleting.control_rev, 3);
    let before = api.calls.lock().unwrap().clone();
    let persisted: Target =
        serde_json::from_slice(&serde_json::to_vec(&deleting).unwrap()).unwrap();
    for intent in [Intent::Cancel, Intent::Proceed] {
        assert_eq!(
            advance(&api, &persisted, &sample, 1, intent).await.unwrap(),
            deleting
        );
    }
    assert_eq!(*api.calls.lock().unwrap(), before);
    assert!(deleting.settled(false, true, true).is_err());
    assert!(deleting.settled(true, false, true).is_err());
    assert!(deleting.settled(true, true, false).is_err());
    assert_eq!(
        deleting.settled(true, true, true).unwrap().stage,
        Stage::Deleted
    );
}

#[tokio::test]
async fn a_successor_reads_the_applied_resume_without_sending_it_again() {
    let mut ready = host(0, State::Ready);
    let cancel = Target::new("plan", "vm", &ready.0)
        .unwrap()
        .transition(Stage::Cancelling, 2);
    ready.0.control_rev = 3;
    ready.1.applied_control_rev = Some(3);
    for (create, start) in [(true, true), (true, false), (false, true), (false, false)] {
        ready.1.accepting_create = create;
        ready.1.accepting_start = start;
        let api = Mock {
            fault: "lost_reply",
            ..Mock::default()
        };
        let next = advance(&api, &cancel, &ready, 1, Intent::Cancel).await;
        if create && start {
            assert_eq!(next.unwrap(), cancel.transition(Stage::Resuming, 3));
        } else {
            assert!(next.is_err());
        }
        assert_eq!(*api.calls.lock().unwrap(), ["inspect"]);
    }
}

#[tokio::test]
async fn rebound_requires_ownership_and_a_new_runner_ack() {
    let mut ready = host(0, State::Ready);
    let api = Mock::default();
    let t = Target::new("plan", "vm", &ready.0).unwrap();
    let sample = stopped();
    let draining = advance(&api, &t, &ready, 1, Intent::Proceed).await.unwrap();
    let cancel = advance(&api, &draining, &sample, 1, Intent::Cancel)
        .await
        .unwrap();
    assert_eq!(cancel.stage, Stage::Cancelling);
    for fault in ["owner", "fault", "migration", "timeout"] {
        let bad = Mock {
            fault,
            ..Mock::default()
        };
        assert!(
            advance(&bad, &cancel, &sample, 1, Intent::Cancel)
                .await
                .is_err()
        );
        assert_eq!(*bad.calls.lock().unwrap(), ["inspect"]);
    }
    let pending = advance(&api, &cancel, &sample, 1, Intent::Cancel)
        .await
        .unwrap();
    assert_eq!(pending.stage, Stage::Resuming);
    assert!(
        advance(&api, &pending, &ready, 1, Intent::Proceed)
            .await
            .is_err()
    );
    ready.0.control_rev = 3;
    ready.1.applied_control_rev = Some(3);
    let bad = Mock {
        fault: "probe",
        ..Mock::default()
    };
    assert!(
        advance(&bad, &pending, &ready, 1, Intent::Proceed)
            .await
            .is_err()
    );
    assert_eq!(
        advance(&api, &pending, &ready, 1, Intent::Proceed)
            .await
            .unwrap()
            .stage,
        Stage::Cancelled
    );
}
