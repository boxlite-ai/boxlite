use super::*;
use crate::net::{NetworkBackend, NetworkBackendConfig, gvproxy::GvproxyInstance};

fn launch(launch: &ManagedLaunch) -> (tempfile::TempDir, GvproxyInstance, GvproxyBackend) {
    let dir = tempfile::Builder::new()
        .prefix("bl-route-")
        .tempdir_in("/tmp")
        .unwrap();
    let backend = GvproxyBackend::from_config(&NetworkBackendConfig {
        outbound_disabled: false,
        socket_path: dir.path().join("net.sock"),
        allow_net: vec![].into(),
        secrets: vec![],
        ca_dir: dir.path().to_path_buf(),
        rate_limit: Default::default(),
    });
    let (instance, _) = GvproxyInstance::from_launch(&backend.spec(), Some(launch)).unwrap();
    (dir, instance, backend)
}

fn proxy(epoch: &str, id: &str) -> ManagedProxyRoute {
    ManagedProxyRoute {
        binding: ManagedProxyIdentity {
            epoch: epoch.into(),
            registration_id: id.into(),
        },
        scheme: "https".into(),
        host: "proxy.example.org".into(),
        port: 443,
        doh_url: "https://dns.google/dns-query".into(),
        doh_address: "8.8.8.8:443".parse().unwrap(),
        credential: None,
    }
}

#[tokio::test]
async fn managed_bridge_switch_rejects_stale_udp_and_holds_unbind() {
    let (_dir, _instance, backend) = launch(&ManagedLaunch {
        recovery_gate: None,
        route: None,
        udp: None,
    });
    let direct = backend.proxy_receipt().await.unwrap();
    assert!(direct.binding.is_none());
    assert!(!direct.recovery_gate.closed);
    let epoch = &direct.recovery_gate.id.epoch;
    let policy = RoutePolicy {
        mode: NetworkMode::Enabled,
        allow_net: vec![],
        deny_net: None,
        udp: Some(ProxyUdp::Proxy),
    };
    let a = RouteChange::Replace(Box::new(proxy(epoch, "a")));
    let b = RouteChange::Replace(Box::new(proxy(epoch, "b")));
    assert!(
        backend
            .install_route(&direct, "bad", &policy, &RouteChange::Keep)
            .await
            .is_err()
    );
    let first = backend
        .install_route(&direct, "first", &policy, &a)
        .await
        .unwrap();
    assert_eq!(
        first.proxy_udp.as_ref().unwrap().phase,
        UdpPhase::InstalledClosed
    );
    let open = backend
        .change_gate(&first, GateAction::ReleaseUdp)
        .await
        .unwrap();
    assert_eq!(open.proxy_udp.as_ref().unwrap().phase, UdpPhase::Open);
    let restricted = RoutePolicy {
        allow_net: vec!["example.org".into()],
        ..policy.clone()
    };
    let retained = backend
        .install_route(&open, "rules", &restricted, &RouteChange::Keep)
        .await
        .unwrap();
    assert_eq!(retained.binding, open.binding);
    assert_eq!(retained.policy, restricted);
    assert_ne!(retained.proxy_udp, open.proxy_udp);
    let retained = backend
        .change_gate(&retained, GateAction::ReleaseUdp)
        .await
        .unwrap();
    let second = backend
        .install_route(&retained, "switch", &policy, &b)
        .await
        .unwrap();
    let third = backend
        .install_route(&second, "back", &policy, &a)
        .await
        .unwrap();
    assert!(
        backend
            .change_gate(&first, GateAction::ReleaseUdp)
            .await
            .is_err()
    );
    assert_eq!(backend.proxy_receipt().await.unwrap(), third);
    let rules = RoutePolicy {
        udp: None,
        ..policy
    };
    let waiting = backend
        .install_route(&third, "unbind", &rules, &RouteChange::Direct)
        .await
        .unwrap();
    assert!(waiting.recovery_gate.unbind_pending);
    assert!(backend.set_outbound(&rules.ordinary()).await.is_err());
    assert!(
        backend
            .change_gate(&second, GateAction::SettleUnbind)
            .await
            .is_err()
    );
    let settled = backend
        .change_gate(&waiting, GateAction::SettleUnbind)
        .await
        .unwrap();
    assert!(!settled.recovery_gate.unbind_pending);
    backend.set_outbound(&rules.ordinary()).await.unwrap();
}

#[tokio::test]
async fn managed_bridge_boot_requires_exact_release_and_seal_is_final() {
    let (_dir, _instance, backend) = launch(&ManagedLaunch {
        recovery_gate: Some(ManagedRecoveryGateId {
            epoch: "boot".into(),
            generation: "start".into(),
        }),
        route: Some(proxy("boot", "a")),
        udp: Some(ProxyUdp::Blocked),
    });
    let start = backend.proxy_receipt().await.unwrap();
    assert!(start.recovery_gate.closed);
    let mut stale = start.clone();
    stale.recovery_gate.id.epoch = "stale".into();
    assert!(
        backend
            .change_gate(&stale, GateAction::Release)
            .await
            .is_err()
    );
    assert_eq!(backend.proxy_receipt().await.unwrap(), start);
    let open = backend
        .change_gate(&start, GateAction::Release)
        .await
        .unwrap();
    assert!(!open.recovery_gate.closed);
    let sealed = backend.change_gate(&open, GateAction::Seal).await.unwrap();
    assert!(sealed.recovery_gate.sealed);
    assert!(
        backend
            .change_gate(&open, GateAction::Release)
            .await
            .is_err()
    );
}
