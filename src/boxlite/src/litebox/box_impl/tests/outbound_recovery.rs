//! Coordinator cancellation at the real gvproxy ACK / SQLite commit boundary.
//! The VM and guest session are fixtures; the backend, IPC and store are real.
use super::*;
use crate::net::gvproxy::{GvproxyBackend, GvproxyInstance, control_socket_path};
use crate::net::{
    OutboundApplicationState, OutboundReplaceOutcome, OutboundReplacement, OutboundRevision,
    OutboundSnapshot,
};
use crate::runtime::backend::BoxNetworkBackend;
use crate::runtime::options::{NetworkMode, OutboundNetworkConfig};

fn candidate(revision: &str, mode: NetworkMode) -> OutboundSnapshot {
    OutboundSnapshot {
        policy: OutboundNetworkConfig {
            mode,
            ..Default::default()
        },
        revision: OutboundRevision::parse(revision).unwrap(),
    }
}

fn reacquire(original: &BoxImpl) -> BoxImpl {
    BoxImpl::new(
        original.config.clone(),
        original
            .runtime
            .box_manager
            .update_box(original.id())
            .unwrap(),
        original.runtime.clone(),
        original.runtime.shutdown_token.child_token(),
    )
}

fn attach_test_vm(bx: &BoxImpl, original: &BoxImpl, backend: &GvproxyBackend) {
    let live = LiveState::new(
        std::sync::Arc::new(std::sync::Mutex::new(Box::new(InfoTestHandler(0)))),
        original.live.get().unwrap().guest_session.clone(),
        Some(Box::new(backend.clone())),
        None,
        BoxMetricsStorage::new(),
        Disk::new(
            bx.layout.disks_dir().join("recovered.qcow2"),
            DiskFormat::Qcow2,
            true,
        ),
        None,
        #[cfg(target_os = "linux")]
        None,
    );
    assert!(bx.live.set(live).is_ok());
}

async fn wait_for_cleanup(config: &NetworkBackendConfig) {
    let control = control_socket_path(&config.socket_path);
    tokio::time::timeout(Duration::from_secs(5), async {
        while config.socket_path.exists() || control.exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("backend sockets must be removed before restart");
}

#[tokio::test]
async fn outbound_recovery_unbound_boot_keeps_a_live_binding_identity_across_rule_edits() {
    let fixture = running_box_for_start_test(Arc::new(StartGate::default())).await;
    let original = &fixture.box_impl;
    original.layout.prepare().unwrap();
    let config = NetworkBackendConfig {
        outbound_disabled: false,
        socket_path: original.layout.net_backend_socket_path(),
        allow_net: vec![],
        secrets: vec![],
        ca_dir: original.layout.ca_dir(),
        rate_limit: Default::default(),
    };
    let backend = GvproxyBackend::from_config(&config);
    let initial = original.outbound_snapshot().await.unwrap();
    let child = ChildGuard(
        std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap(),
    );
    let pid = child.0.id();
    let mut state = original
        .runtime
        .box_manager
        .update_box(original.id())
        .unwrap();
    state.set_pid(Some(pid));
    original
        .runtime
        .box_manager
        .save_box(original.id(), &state)
        .unwrap();
    *original.state.write() = state;
    let start_time = crate::util::process_start_time(pid).unwrap();
    let write_owner =
        |time| std::fs::write(original.layout.pid_file_path(), format!("{pid}\n{time}\n")).unwrap();
    write_owner(start_time);
    let inspect = || crate::litebox::protected_outbound::ProtectedRouteRequest {
        runner_id: OutboundRevision::fresh(),
        epoch: None,
        command: crate::litebox::protected_outbound::ProtectedRouteOperation::Inspect,
        doh_url: "https://resolver.example.com/dns-query".into(),
        doh_address: "1.1.1.1:443".parse().unwrap(),
    };
    let (old, _) = GvproxyInstance::from_config(&backend.spec()).unwrap();
    let error = original.protected_outbound(inspect()).await.unwrap_err();
    assert!(error.to_string().contains("Restart this Box"), "{error}");
    assert!(!original.has_protected_boot().await.unwrap());
    drop(old);
    wait_for_cleanup(&config).await;
    let (instance, _) =
        GvproxyInstance::from_config_with_revision(&backend.spec(), &initial.revision).unwrap();
    let before = backend.managed_proxy_status().await.unwrap();
    let boot = before.recovery_gate.expect("missing live binding identity");
    assert!(!boot.closed && !boot.sealed && before.binding.is_none());
    let coordinator = reacquire(original);
    attach_test_vm(&coordinator, original, &backend);
    let mut changed = initial.policy.clone();
    changed.allow_net = vec!["example.org".into()];
    coordinator.update_outbound(changed.clone()).await.unwrap();
    let after = backend.managed_proxy_status().await.unwrap();
    let live = after.recovery_gate.unwrap();
    assert_eq!(live.epoch, boot.epoch);
    assert_eq!(live.generation, boot.generation);
    assert!(!live.closed && !live.sealed && after.binding.is_none());
    assert_eq!(after.status.snapshot.policy.ordinary(), changed);
    assert!(after.status.snapshot.policy.udp.is_none());
    write_owner(start_time + 1);
    assert!(coordinator.protected_outbound(inspect()).await.is_err());
    assert!(!coordinator.has_protected_boot().await.unwrap());
    write_owner(start_time);
    verify_first_binding(&coordinator, &live.epoch, after.status.snapshot.ordinary()).await;
    drop(instance);
    wait_for_cleanup(&config).await;
    let (_replacement, _) =
        GvproxyInstance::from_config_with_revision(&backend.spec(), &initial.revision).unwrap();
    let new_boot = backend
        .managed_proxy_status()
        .await
        .unwrap()
        .recovery_gate
        .unwrap();
    assert_ne!(new_boot.epoch, boot.epoch);
    assert_ne!(new_boot.generation, boot.generation);
}

async fn verify_first_binding(bx: &BoxImpl, epoch: &OutboundRevision, snapshot: OutboundSnapshot) {
    use crate::litebox::protected_outbound::{
        ProtectedRouteMaterial, ProtectedRouteOperation, ProtectedRouteRequest,
        ProtectedRouteSnapshot, ProtectedRouteUpdate,
    };
    use crate::net::gvproxy::ManagedProxyIdentity;

    let runner = OutboundRevision::fresh();
    let request = |command| ProtectedRouteRequest {
        runner_id: runner.clone(),
        epoch: Some(epoch.clone()),
        command,
        doh_url: "https://resolver.example.com/dns-query".into(),
        doh_address: "1.1.1.1:443".parse().unwrap(),
    };
    let mut probe = request(ProtectedRouteOperation::Inspect);
    probe.epoch = None;
    let observed = bx.protected_outbound(probe).await.unwrap();
    assert_eq!(observed.epoch, *epoch);
    let owner = observed.boot;
    assert_eq!(owner.epoch.as_ref(), Some(epoch));
    assert_eq!(owner.key.runner_id, runner);
    assert!(owner.key.registration_id.is_none());
    let attempt = uuid::Uuid::parse_str(owner.key.attempt_id.as_str()).unwrap();
    assert_eq!(attempt.to_string(), owner.key.attempt_id.as_str());
    assert_eq!(observed.durable.snapshot, snapshot.clone().into());
    assert_eq!(observed.installed.as_ref(), Some(&observed.durable));
    assert!(!bx.has_protected_boot().await.unwrap());
    let binding = ManagedProxyIdentity {
        registration_id: OutboundRevision::fresh(),
        registration_revision: OutboundRevision::parse("1").unwrap(),
        epoch: epoch.clone(),
    };
    let update = ProtectedRouteUpdate {
        reserved_at_ms: 42,
        attempt_id: OutboundRevision::fresh(),
        predecessor: observed.durable,
        candidate: ProtectedRouteSnapshot {
            snapshot: OutboundSnapshot {
                revision: OutboundRevision::fresh(),
                policy: snapshot.policy,
            }
            .into(),
            binding: Some(binding.clone()),
        },
    };
    let prepare = || {
        request(ProtectedRouteOperation::Prepare {
            update: update.clone(),
        })
    };
    let mut stale = prepare();
    stale.epoch = None;
    assert!(bx.protected_outbound(stale).await.is_err());
    // A controller can die between committing its reservation and dispatch.
    // Retirement must fence that late prepare without ever opening a route.
    let mut lost = update.clone();
    lost.attempt_id = OutboundRevision::fresh();
    lost.reserved_at_ms = 41;
    let retire = || {
        request(ProtectedRouteOperation::RetirePrepared {
            attempt_id: lost.attempt_id.clone(),
            reserved_at_ms: lost.reserved_at_ms,
            predecessor: lost.predecessor.clone(),
        })
    };
    for _ in 0..2 {
        let retired = bx.protected_outbound(retire()).await.unwrap();
        assert_eq!(retired.retired_attempt.as_ref(), Some(&lost.attempt_id));
        assert!(retired.settled_direct);
    }
    assert!(!bx.has_protected_boot().await.unwrap());
    assert!(
        bx.protected_outbound(request(ProtectedRouteOperation::Prepare { update: lost }))
            .await
            .is_err()
    );
    let mut stale = prepare();
    stale.epoch = Some(OutboundRevision::fresh());
    assert!(bx.protected_outbound(stale).await.is_err());
    assert!(!bx.has_protected_boot().await.unwrap());
    let pending = bx.protected_outbound(prepare()).await.unwrap();
    assert_eq!(pending.pending_attempt.as_ref(), Some(&update.attempt_id));
    let reopened = reacquire(bx);
    let result = reopened
        .protected_outbound(request(ProtectedRouteOperation::Apply {
            attempt_id: update.attempt_id.clone(),
            route: Some(ProtectedRouteMaterial {
                binding,
                scheme: "https".into(),
                host: "8.8.8.8".into(),
                port: 443,
                credential: None,
            }),
            predecessor_route: None,
        }))
        .await
        .unwrap();
    assert_eq!(result.last_applied.as_ref(), Some(&update));
    assert_eq!(result.boot, owner);
    assert_eq!(result.installed.as_ref(), Some(&update.candidate));
    assert_eq!(result.durable, update.candidate);
}

#[tokio::test]
async fn outbound_recovery_replaces_legacy_rules_installed_at_boot() {
    let rules = [
        "api.example.com.:443",
        "*.example.net:https",
        "[api.example.org]:443",
    ];
    replace_installed_rules(rules.map(str::to_string).to_vec(), false).await;
}

#[tokio::test]
async fn outbound_recovery_replaces_unrepresentable_rules_installed_at_boot() {
    replace_installed_rules(vec!["*.".to_string()], false).await;
}

#[tokio::test]
async fn outbound_recovery_replaces_large_rules_installed_at_boot() {
    let rules = vec!["api.example.com".to_string(); 18_000];
    assert!(serde_json::to_vec(&rules).unwrap().len() > 256 * 1024);
    replace_installed_rules(rules, true).await;
}

async fn replace_installed_rules(rules: Vec<String>, valid_new_rules: bool) {
    let fixture = running_box_for_start_test(Arc::new(StartGate::default())).await;
    let original = &fixture.box_impl;
    original.layout.prepare().unwrap();
    let config = NetworkBackendConfig {
        outbound_disabled: false,
        socket_path: original.layout.net_backend_socket_path(),
        allow_net: rules.clone(),
        secrets: vec![],
        ca_dir: original.layout.ca_dir(),
        rate_limit: Default::default(),
    };
    let backend = GvproxyBackend::from_config(&config);
    let initial = original.outbound_snapshot().await.unwrap();
    let (_instance, _) =
        GvproxyInstance::from_config_with_revision(&backend.spec(), &initial.revision).unwrap();
    let coordinator = reacquire(original);
    attach_test_vm(&coordinator, original, &backend);

    let status = coordinator.outbound_status().await.unwrap();
    let observed = status.observed.unwrap_or_else(|| {
        panic!(
            "reading an installed policy failed: {:?}",
            status.observation_error
        )
    });
    assert_eq!(observed.snapshot.policy.allow_net, rules);
    assert_eq!(observed.snapshot.policy.validate().is_ok(), valid_new_rules);

    let disabled = candidate("replacement", NetworkMode::Disabled);
    coordinator
        .update_outbound(disabled.policy.clone())
        .await
        .unwrap();
    let status = coordinator.outbound_status().await.unwrap();
    assert_eq!(
        status.application_state,
        OutboundApplicationState::Confirmed
    );
    assert_eq!(status.persisted.policy, disabled.policy);
    assert_eq!(status.observed.unwrap().snapshot, status.persisted);
}

async fn recovery_after_ack(restart_backend: bool) {
    let fixture = running_box_for_start_test(Arc::new(StartGate::default())).await;
    let original = &fixture.box_impl;
    original.layout.prepare().unwrap();
    let config = NetworkBackendConfig {
        outbound_disabled: false,
        socket_path: original.layout.net_backend_socket_path(),
        allow_net: vec![],
        secrets: vec![],
        ca_dir: original.layout.ca_dir(),
        rate_limit: Default::default(),
    };
    let backend = GvproxyBackend::from_config(&config);
    let initial = original.outbound_snapshot().await.unwrap();
    let (instance, _) =
        GvproxyInstance::from_config_with_revision(&backend.spec(), &initial.revision).unwrap();
    let entered = Arc::new(Notify::new());
    let mut coordinator = reacquire(original);
    coordinator.outbound_before_persist = Some(entered.clone());
    attach_test_vm(&coordinator, original, &backend);
    let applied = candidate("acknowledged-b", NetworkMode::Disabled);
    let mut update = Box::pin(coordinator.replace_outbound_snapshot(
        OutboundReplacement::new(initial.revision.clone(), applied.clone()).unwrap(),
    ));
    tokio::select! {
        _ = entered.notified() => {}
        result = &mut update => panic!("update passed the crash point: {result:?}"),
        _ = tokio::time::sleep(Duration::from_secs(5)) => panic!("backend ACK was not observed"),
    }
    let observed = backend.outbound_snapshot().await.unwrap();
    assert_eq!(
        observed.application_state,
        OutboundApplicationState::Confirmed
    );
    assert_eq!(observed.snapshot, applied);
    assert_eq!(coordinator.outbound_snapshot().await.unwrap(), initial);
    drop(update); // Lose the coordinator before confirm_outbound; releases the Box lock.
    drop(coordinator);

    let instance = if restart_backend {
        drop(instance);
        wait_for_cleanup(&config).await;
        GvproxyInstance::from_config_with_revision(&backend.spec(), &initial.revision)
            .unwrap()
            .0
    } else {
        instance
    };
    let recovered = reacquire(original);
    assert!(!recovered.live.initialized());
    let status = recovered.outbound_status().await.unwrap();
    assert!(
        !recovered.live.initialized(),
        "status must not boot or attach a VM"
    );
    assert_eq!(status.persisted, initial);
    assert_eq!(status.pending_revision, Some(applied.revision.clone()));
    assert_eq!(
        status.application_state,
        OutboundApplicationState::Uncertain
    );
    let observed = status.observed.unwrap();
    assert_eq!(
        observed.application_state,
        OutboundApplicationState::Confirmed
    );
    assert_eq!(
        observed.snapshot,
        if restart_backend {
            initial.clone()
        } else {
            applied.clone()
        }
    );
    let pending = recovered
        .runtime
        .box_manager
        .outbound_control(recovered.id())
        .unwrap()
        .unwrap();
    assert_eq!(
        pending.pending.unwrap().candidate,
        applied,
        "GET must retain recovery evidence"
    );

    attach_test_vm(&recovered, original, &backend);
    let next = candidate("new-intent-c", NetworkMode::Enabled);
    let conditional = recovered
        .replace_outbound_snapshot(
            OutboundReplacement::new(initial.revision.clone(), next.clone()).unwrap(),
        )
        .await;
    if restart_backend {
        assert!(
            conditional.is_err(),
            "old live revision does not prove the pending attempt completed"
        );
        assert_eq!(
            recovered
                .replace_outbound_control(next.clone(), None)
                .await
                .unwrap(),
            OutboundReplaceOutcome::Applied
        );
    } else {
        assert_eq!(
            conditional.unwrap(),
            OutboundReplaceOutcome::PreconditionFailed
        );
        assert_eq!(recovered.outbound_snapshot().await.unwrap(), applied);
    }
    let status = recovered.outbound_status().await.unwrap();
    assert_eq!(
        status.application_state,
        OutboundApplicationState::Confirmed
    );
    assert!(status.pending_revision.is_none());
    assert_eq!(
        status.persisted,
        if restart_backend { next } else { applied }
    );
    assert_eq!(status.observed.unwrap().snapshot, status.persisted);
    drop(instance);
    wait_for_cleanup(&config).await;
}

#[tokio::test]
async fn outbound_recovery_after_ack_with_surviving_backend() {
    recovery_after_ack(false).await;
}

#[tokio::test]
async fn outbound_recovery_after_ack_with_restarted_backend() {
    recovery_after_ack(true).await;
}
