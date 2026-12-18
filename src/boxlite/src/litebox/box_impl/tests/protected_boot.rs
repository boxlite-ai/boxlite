use super::*;
use crate::litebox::protected_boot::{
    BootRecoveryGate, ProtectedBootAttempt, ProtectedBootKey, ProtectedBootOutcome,
    ProtectedBootReceipt, ProtectedBootRequest, ProtectedBootState, ProtectedGateRequest,
    ProtectedRemoveRequest,
};
use crate::litebox::protected_outbound::{
    ProtectedRoutePending, ProtectedRouteSnapshot, ProtectedRouteUpdate,
};
use crate::net::{OutboundReplacement, OutboundRevision, OutboundSnapshot};
use crate::runtime::options::{NetworkMode, NetworkSpec, OutboundNetworkConfig};

async fn reserved_proxy_box() -> (TempDir, crate::litebox::LiteBox, ProtectedBootKey) {
    let home = TempDir::new_in("/tmp").unwrap();
    let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: home.path().to_path_buf(),
        ..Default::default()
    })
    .unwrap();
    let mut options = BoxOptions {
        rootfs: RootfsSpec::RootfsPath(home.path().join("missing-rootfs").display().to_string()),
        network: NetworkSpec::Disabled,
        auto_delete: Some(0),
        ..Default::default()
    };
    let attempt = OutboundRevision::fresh();
    options.advanced.set_runner_allocation(attempt.clone());
    let bx = runtime.create(options, None).await.unwrap();
    let key = serde_json::from_value(serde_json::json!({
        "runner_id": OutboundRevision::fresh(), "attempt_id": attempt,
        "registration_id": OutboundRevision::fresh(), "registration_revision": "7",
        "policy": {"revision": OutboundRevision::fresh(), "policy":{"mode":"disabled","allow_net":[]}}
    })).unwrap();
    (home, bx, key)
}

#[tokio::test]
async fn protected_boot_requires_generation_before_reserving_a_fresh_epoch() {
    let (_home, bx, key) = reserved_proxy_box().await;
    let result = bx
        .bootstrap_protected(ProtectedBootRequest {
            key,
            scheme: Some("https".into()),
            host: Some("8.8.8.8".into()),
            port: Some(443),
            doh_url: "https://resolver.example.com/dns-query".into(),
            doh_address: "1.1.1.1:443".parse().unwrap(),
            credential: None,
            recovery_generation: None,
            restart: false,
        })
        .await;
    assert!(result.is_err());
    assert!(
        !bx.has_protected_boot().await.unwrap(),
        "missing generation persisted a fresh epoch"
    );
}

#[tokio::test]
async fn protected_boot_restart_cannot_claim_an_unused_reservation() {
    let (_home, bx, key) = reserved_proxy_box().await;
    let mut other = key.clone();
    other.attempt_id = OutboundRevision::fresh();
    let restart = || ProtectedBootRequest {
        key: other.clone(),
        scheme: Some("https".into()),
        host: Some("8.8.8.8".into()),
        port: Some(443),
        doh_url: "https://resolver.example.com/dns-query".into(),
        doh_address: "1.1.1.1:443".parse().unwrap(),
        credential: None,
        recovery_generation: Some(OutboundRevision::fresh()),
        restart: true,
    };
    assert!(bx.bootstrap_protected(restart()).await.is_err());
    assert!(
        bx.bootstrap_migrated(restart(), key.attempt_id.clone())
            .await
            .is_err(),
        "an allocation ID alone cannot attest an imported disk"
    );
    assert!(
        !bx.has_protected_boot().await.unwrap(),
        "restart claimed a fresh reservation"
    );
    assert_eq!(bx.stop_and_retire_protected(key).await.unwrap().epoch, None);
}

#[tokio::test]
async fn protected_boot_unstarted_retirement_requires_the_allocation_attempt() {
    let (_home, bx, key) = reserved_proxy_box().await;
    let mut wrong = key.clone();
    wrong.attempt_id = OutboundRevision::fresh();
    assert!(
        bx.stop_and_retire_protected(wrong).await.is_err(),
        "a different attempt retired a reserved Box"
    );
    let receipt = bx.stop_and_retire_protected(key.clone()).await.unwrap();
    assert_eq!(bx.stop_and_retire_protected(key).await.unwrap(), receipt);
}

#[tokio::test]
async fn ordinary_box_name_does_not_require_protected_launch() {
    let home = TempDir::new_in("/tmp").unwrap();
    let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: home.path().to_path_buf(),
        ..Default::default()
    })
    .unwrap();
    let name = "protected-allocation-0123456789abcdef0123456789abcdef";
    let options = BoxOptions {
        rootfs: RootfsSpec::RootfsPath(home.path().join("missing-rootfs").display().to_string()),
        ..Default::default()
    };
    let bx = runtime.create(options, Some(name.into())).await.unwrap();
    let error = bx.start().await.unwrap_err();
    assert!(
        error.to_string().contains("missing-rootfs"),
        "ordinary start should reach its local rootfs selection, got {error}"
    );
}

#[tokio::test]
#[allow(deprecated)]
async fn protected_boot_removal_keeps_exact_retry_proof_across_runtime_reopen() {
    let home = TempDir::new_in("/tmp").unwrap();
    let options = BoxliteOptions {
        home_dir: home.path().to_path_buf(),
        image_registries: vec![],
        ..Default::default()
    };
    let runtime = RuntimeImpl::new_for_test(options.clone()).unwrap();
    let name = crate::BoxID::parse("cloud-protected-fixture").unwrap();
    let box_options = BoxOptions {
        rootfs: RootfsSpec::Image("alpine:latest".into()),
        network: NetworkSpec::Disabled,
        auto_remove: false,
        ..Default::default()
    };
    let bx = runtime
        .create(box_options.clone(), Some(name.to_string()))
        .await
        .unwrap();
    let id = bx.id().clone();
    let key = ProtectedBootKey {
        runner_id: OutboundRevision::fresh(),
        attempt_id: OutboundRevision::fresh(),
        registration_id: None,
        registration_revision: None,
        policy: bx.network().outbound_snapshot().await.unwrap().into(),
    };
    let epoch = OutboundRevision::fresh();
    let retired = ProtectedBootReceipt {
        key: key.clone(),
        epoch: Some(epoch.clone()),
        generation: None,
        outcome: ProtectedBootOutcome::Retired,
    };
    runtime
        .box_manager
        .save_protected_boot(
            &id,
            &ProtectedBootState {
                retired: vec![retired.clone()],
                // A v10 record already contains exact retirement evidence
                // when Runner still owes native removal.
                ..Default::default()
            },
        )
        .unwrap();

    assert!(runtime.remove(id.as_str(), true).is_err());
    let wrong = ProtectedRemoveRequest {
        key: key.clone(),
        epoch: Some(OutboundRevision::fresh()),
        runner_box_name: None,
        exact_native_id: false,
    };
    assert!(runtime.remove_retired_protected(&id, &wrong).is_err());
    assert!(runtime.box_manager.box_by_id(&id).unwrap().is_some());
    let request = ProtectedRemoveRequest {
        key,
        epoch: Some(epoch),
        runner_box_name: None,
        exact_native_id: false,
    };
    assert_eq!(
        runtime.remove_retired_protected(&name, &request).unwrap(),
        retired
    );
    assert!(runtime.box_manager.box_by_id(&id).unwrap().is_none());
    drop(bx);
    runtime.shutdown_token.cancel();
    drop(runtime);
    let reopened = RuntimeImpl::new_for_test(options).unwrap();
    assert_eq!(
        reopened.remove_retired_protected(&name, &request).unwrap(),
        retired
    );
    assert!(reopened.remove_retired_protected(&name, &wrong).is_err());
    let new_box = reopened
        .create(box_options, Some(name.to_string()))
        .await
        .unwrap();
    assert_ne!(new_box.id(), &id);
    assert_eq!(
        reopened.remove_retired_protected(&name, &request).unwrap(),
        retired
    );
    assert!(
        reopened
            .box_manager
            .box_by_id(new_box.id())
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
#[allow(deprecated)]
async fn protected_boot_retirement_refuses_ineligible_boxes_without_changing_egress() {
    let home = TempDir::new_in("/tmp").unwrap();
    let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: home.path().to_path_buf(),
        image_registries: vec![],
        ..Default::default()
    })
    .unwrap();
    for (network, auto_remove) in [
        (NetworkSpec::default(), false),
        (NetworkSpec::Disabled, true),
    ] {
        let bx = runtime
            .create(
                BoxOptions {
                    rootfs: RootfsSpec::Image("alpine:latest".into()),
                    network,
                    auto_remove,
                    ..Default::default()
                },
                None,
            )
            .await
            .unwrap();
        let key = ProtectedBootKey {
            runner_id: OutboundRevision::fresh(),
            attempt_id: OutboundRevision::fresh(),
            registration_id: Some(OutboundRevision::fresh()),
            registration_revision: Some(OutboundRevision::fresh()),
            policy: bx.network().outbound_snapshot().await.unwrap().into(),
        };
        let before = key.policy.ordinary();
        let retirement = bx.retire_protected_boot(key).await;

        assert!(!bx.has_protected_boot().await.unwrap());
        assert_eq!(bx.network().outbound_snapshot().await.unwrap(), before);
        assert!(matches!(retirement, Err(BoxliteError::InvalidState(_))));
    }
}

#[tokio::test]
#[allow(deprecated)]
async fn protected_boot_gate_retirement_requires_durable_seal() {
    let home = TempDir::new_in("/tmp").unwrap();
    let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: home.path().to_path_buf(),
        image_registries: vec![],
        ..Default::default()
    })
    .unwrap();
    let bx = runtime
        .create(
            BoxOptions {
                rootfs: RootfsSpec::Image("alpine:latest".into()),
                network: NetworkSpec::Disabled,
                auto_remove: false,
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    let key = ProtectedBootKey {
        runner_id: OutboundRevision::fresh(),
        attempt_id: OutboundRevision::fresh(),
        registration_id: Some(OutboundRevision::fresh()),
        registration_revision: Some(OutboundRevision::parse("3").unwrap()),
        policy: bx.network().outbound_snapshot().await.unwrap().into(),
    };
    let epoch = OutboundRevision::fresh();
    let generation = OutboundRevision::fresh();
    let record = ProtectedBootState {
        minimum_updated_at_ms: 0,
        active: Some(ProtectedBootAttempt {
            key: key.clone(),
            epoch: epoch.clone(),
            spawning: false,
            owner: None,
            confirmed: true,
            recovery_gate: Some(BootRecoveryGate {
                generation: generation.clone(),
                seal_requested: true,
                seal_confirmed: false,
                released: false,
                evidence: None,
            }),
        }),
        retired: vec![],
        outbound: Default::default(),
        removable_attempt: None,
    };
    runtime
        .box_manager
        .save_protected_boot(bx.id(), &record)
        .unwrap();

    let release = bx
        .change_protected_boot_gate(
            ProtectedGateRequest {
                key: key.clone(),
                epoch: epoch.clone(),
                generation,
                outbound: None,
            },
            false,
        )
        .await
        .unwrap_err();
    assert!(release.to_string().contains("gate is retired"));
    let retirement = bx.retire_protected_boot(key.clone()).await.unwrap_err();
    assert!(retirement.to_string().contains("retirement is unconfirmed"));
    let mut saved = runtime
        .box_manager
        .protected_boot(bx.id())
        .unwrap()
        .unwrap();
    let active = saved.active.as_mut().unwrap();
    assert_eq!(active.epoch, epoch);
    assert!(saved.retired.is_empty());
    active.recovery_gate.as_mut().unwrap().seal_confirmed = true;
    let current = ProtectedRouteSnapshot {
        snapshot: key.policy.clone(),
        binding: active.binding(),
    };
    let mut candidate = current.clone();
    candidate.snapshot.revision = OutboundRevision::fresh();
    saved.outbound.pending = Some(ProtectedRoutePending {
        update: ProtectedRouteUpdate {
            reserved_at_ms: 42,
            attempt_id: OutboundRevision::fresh(),
            predecessor: current,
            candidate,
        },
        dispatched: true,
        restoration: None,
    });
    saved.outbound.unbind_settlement = Some(OutboundRevision::fresh());
    runtime
        .box_manager
        .save_protected_boot(bx.id(), &saved)
        .unwrap();
    let retired = bx.retire_protected_boot(key).await.unwrap();
    assert_eq!(retired.epoch, Some(epoch));
    let saved = runtime
        .box_manager
        .protected_boot(bx.id())
        .unwrap()
        .unwrap();
    assert!(saved.outbound.pending.is_none());
    assert!(saved.outbound.unbind_settlement.is_none());
    assert_eq!(saved.retired, vec![retired]);
}

#[tokio::test]
#[allow(deprecated)]
async fn protected_boot_gate_retirement_recovers_after_owner_exit_before_seal() {
    check_protected_owner_exit_before_seal(false, false).await;
}

#[tokio::test]
#[allow(deprecated)]
async fn protected_boot_authorized_retirement_recovers_when_cloud_missed_the_epoch() {
    check_protected_owner_exit_before_seal(true, false).await;
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn protected_boot_retirement_waits_for_the_last_group_member() {
    check_protected_owner_exit_before_seal(true, true).await;
}

#[allow(deprecated)]
async fn check_protected_owner_exit_before_seal(retire_directly: bool, delay_exit: bool) {
    use std::os::unix::process::CommandExt;

    let home = TempDir::new_in("/tmp").unwrap();
    let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: home.path().to_path_buf(),
        image_registries: vec![],
        ..Default::default()
    })
    .unwrap();
    let bx = runtime
        .create(
            BoxOptions {
                rootfs: RootfsSpec::Image("alpine:latest".into()),
                network: NetworkSpec::Disabled,
                auto_remove: false,
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    let key = ProtectedBootKey {
        runner_id: OutboundRevision::fresh(),
        attempt_id: OutboundRevision::fresh(),
        registration_id: None,
        registration_revision: None,
        policy: bx.network().outbound_snapshot().await.unwrap().into(),
    };
    let epoch = OutboundRevision::fresh();
    let generation = OutboundRevision::fresh();
    let mut owner = std::process::Command::new("sleep")
        .arg("60")
        .process_group(0)
        .spawn()
        .unwrap();
    let pid = owner.id();
    let start_time = crate::util::process_start_time(pid);
    // The PID file and owner may disappear before the last group member.
    let member = delay_exit.then(|| {
        std::process::Command::new("sleep")
            .arg("1")
            .process_group(pid as i32)
            .spawn()
            .unwrap()
    });
    owner.kill().unwrap();
    owner.wait().unwrap();
    let reaper = member.map(|mut child| std::thread::spawn(move || child.wait().unwrap()));
    let start_time = start_time.expect("identify the owner before termination");
    runtime
        .box_manager
        .save_protected_boot(
            bx.id(),
            &ProtectedBootState {
                active: Some(ProtectedBootAttempt {
                    key: key.clone(),
                    epoch: epoch.clone(),
                    spawning: false,
                    owner: Some(crate::util::PidRecord {
                        pid,
                        start_time: Some(start_time),
                    }),
                    confirmed: true,
                    recovery_gate: Some(BootRecoveryGate {
                        generation: generation.clone(),
                        seal_requested: delay_exit,
                        seal_confirmed: delay_exit,
                        released: !delay_exit,
                        evidence: None,
                    }),
                }),
                ..Default::default()
            },
        )
        .unwrap();
    let gate = || ProtectedGateRequest {
        key: key.clone(),
        epoch: epoch.clone(),
        generation: generation.clone(),
        outbound: None,
    };
    assert!(
        bx.stop_and_retire_protected_at_epoch(key.clone(), OutboundRevision::fresh())
            .await
            .is_err()
    );
    let unchanged = runtime
        .box_manager
        .protected_boot(bx.id())
        .unwrap()
        .unwrap();
    let active = unchanged.active.unwrap();
    assert_eq!(active.epoch, epoch);
    let gate_after_rejection = active.recovery_gate.unwrap();
    assert_eq!(gate_after_rejection.generation, generation);
    assert_eq!(gate_after_rejection.seal_requested, delay_exit);
    assert_eq!(gate_after_rejection.seal_confirmed, delay_exit);
    assert_eq!(gate_after_rejection.released, !delay_exit);
    assert!(gate_after_rejection.evidence.is_none());
    let retired = if retire_directly {
        let result = bx.stop_and_retire_protected(key.clone()).await;
        if let Some(reaper) = reaper {
            assert!(reaper.join().unwrap().success());
        }
        result.unwrap()
    } else {
        let fenced = bx.change_protected_boot_gate(gate(), true).await.unwrap();
        assert!(fenced.closed);
        assert!(
            bx.change_protected_boot_gate(gate(), false)
                .await
                .unwrap_err()
                .to_string()
                .contains("gate is retired")
        );
        bx.retire_protected_boot(key.clone()).await.unwrap()
    };
    assert_eq!(retired.epoch, Some(epoch));
    assert_eq!(retired.outcome, ProtectedBootOutcome::Retired);
    assert_eq!(
        bx.stop_and_retire_protected_at_epoch(key.clone(), retired.epoch.clone().unwrap())
            .await
            .unwrap(),
        retired
    );
    assert!(
        bx.stop_and_retire_protected_at_epoch(key.clone(), OutboundRevision::fresh())
            .await
            .is_err()
    );
    assert_eq!(bx.retire_protected_boot(key).await.unwrap(), retired);
}

#[tokio::test]
#[allow(deprecated)]
async fn protected_boot_retirement_survives_orphan_recovery_and_blocks_replay() {
    let home = TempDir::new_in("/tmp").unwrap();
    let options = BoxliteOptions {
        home_dir: home.path().to_path_buf(),
        image_registries: vec![],
        ..Default::default()
    };
    let runtime = RuntimeImpl::new_for_test(options.clone()).unwrap();
    let bx = runtime
        .create(
            BoxOptions {
                rootfs: RootfsSpec::Image("alpine:latest".into()),
                network: NetworkSpec::Disabled,
                auto_remove: false,
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    let id = bx.id().clone();
    let mut stale = runtime.box_manager.update_box(&id).unwrap();
    let key = ProtectedBootKey {
        runner_id: OutboundRevision::fresh(),
        attempt_id: OutboundRevision::fresh(),
        registration_id: Some(OutboundRevision::fresh()),
        registration_revision: Some(OutboundRevision::parse("7").unwrap()),
        policy: OutboundSnapshot {
            policy: OutboundNetworkConfig::default(),
            revision: OutboundRevision::fresh(),
        }
        .into(),
    };
    let receipt = bx.retire_protected_boot(key.clone()).await.unwrap();
    assert_eq!(receipt.outcome, ProtectedBootOutcome::Retired);
    assert_eq!(receipt.epoch, None);
    // Model a crash before the ordinary state caught up to the durable retirement.
    let (config, _) = runtime.box_manager.box_by_id(&id).unwrap().unwrap();
    assert!(!config.box_home.exists());
    stale.set_status(BoxStatus::Running);
    runtime.box_manager.save_box(&id, &stale).unwrap();
    drop(bx);
    runtime.shutdown_token.cancel();
    drop(runtime);
    let runtime = RuntimeImpl::new_for_test(options).unwrap();
    let bx = runtime
        .get(id.as_str())
        .await
        .unwrap()
        .expect("retain protected Box during orphan recovery");
    assert!(bx.has_protected_boot().await.unwrap());
    assert_eq!(bx.protected_boot_receipt(&key).await.unwrap(), receipt);
    let error = bx
        .bootstrap_protected(ProtectedBootRequest {
            key,
            scheme: Some("https".into()),
            host: Some("proxy.example.com".into()),
            port: Some(443),
            doh_url: "https://resolver.example.com/dns-query".into(),
            doh_address: "1.1.1.1:443".parse().unwrap(),
            credential: None,
            recovery_generation: None,
            restart: false,
        })
        .await
        .unwrap_err();
    assert!(error.to_string().contains("attempt is retired"));
    assert!(
        bx.start()
            .await
            .unwrap_err()
            .to_string()
            .contains("requires an exact protected launch")
    );
    let policy = OutboundNetworkConfig::default();
    let before = bx.network().outbound_snapshot().await.unwrap();
    assert_eq!(before.policy.mode, NetworkMode::Disabled);
    let replacement = OutboundReplacement::new(
        before.revision.clone(),
        OutboundSnapshot {
            policy: policy.clone(),
            revision: OutboundRevision::fresh(),
        },
    )
    .unwrap();
    assert!(
        bx.network()
            .update_outbound(policy)
            .await
            .unwrap_err()
            .to_string()
            .contains("complete authorized route")
    );
    assert!(
        bx.network()
            .replace_outbound_snapshot(replacement)
            .await
            .unwrap_err()
            .to_string()
            .contains("complete authorized route")
    );
    assert_eq!(bx.network().outbound_snapshot().await.unwrap(), before);
    assert_eq!(
        runtime.box_manager.update_box(&id).unwrap().status,
        BoxStatus::Stopped
    );
}
