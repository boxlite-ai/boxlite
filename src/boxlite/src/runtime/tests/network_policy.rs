use super::*;
use crate::runtime::advanced_options::{NetworkPolicy, NetworkRateLimit};
use crate::runtime::backend::RuntimeBackend;

fn capped(tx_kbps: u64) -> BoxOptions {
    let mut options = BoxOptions::default();
    options.advanced.network_rate_limit.tx_kbps = Some(tx_kbps);
    options
}

fn org_policy() -> NetworkPolicy {
    NetworkPolicy {
        tx_kbps: 100_000,
        rx_kbps: 200_000,
        tx_burst_bytes: 5_242_880,
        rx_burst_bytes: 5_242_880,
        tx_pps: 15_000,
        rx_pps: 25_000,
        max_active_connections: 1_024,
        max_new_cps: 100,
        cps_burst: 64,
    }
}

#[test]
fn network_policy_validates_caps_and_burst_dependencies() {
    org_policy().validate().unwrap();
    assert!(NetworkPolicy::default().is_unlimited());

    let over_pps = NetworkPolicy {
        tx_pps: NetworkPolicy::MAX_PPS + 1,
        ..Default::default()
    };
    let error = over_pps.validate().unwrap_err().to_string();
    assert!(error.contains("tx_pps"), "{error}");

    let over_burst = NetworkPolicy {
        rx_kbps: 1,
        rx_burst_bytes: NetworkPolicy::MAX_BURST_BYTES + 1,
        ..Default::default()
    };
    let error = over_burst.validate().unwrap_err().to_string();
    assert!(error.contains("rx_burst_bytes"), "{error}");

    // The platform only issues a burst for a shaped direction and a CPS burst
    // for a CPS rate; anything else is a mis-computed policy, not a silent no-op.
    let orphan_burst = NetworkPolicy {
        rx_burst_bytes: 4096,
        ..Default::default()
    };
    let error = orphan_burst.validate().unwrap_err().to_string();
    assert!(
        error.contains("rx_burst_bytes requires a positive rx_kbps"),
        "{error}"
    );

    let orphan_cps = NetworkPolicy {
        cps_burst: 64,
        ..Default::default()
    };
    let error = orphan_cps.validate().unwrap_err().to_string();
    assert!(
        error.contains("cps_burst requires a positive max_new_cps"),
        "{error}"
    );
}

#[test]
fn network_policy_projects_bandwidth_and_rejects_a_box_without_network() {
    let mut options = capped(10_000);
    options.advanced.network_rate_limit.rx_kbps = Some(999_999);
    org_policy().apply_to(&mut options).unwrap();
    // The effective bandwidth replaces whatever the caller asked for, and the
    // public projection never grows platform knobs.
    assert_eq!(
        options.advanced.network_rate_limit,
        NetworkRateLimit {
            tx_kbps: Some(100_000),
            rx_kbps: Some(200_000),
        }
    );
    assert_eq!(
        org_policy().bandwidth(),
        options.advanced.network_rate_limit
    );
    assert_eq!(
        NetworkPolicy::from(options.advanced.network_rate_limit),
        NetworkPolicy {
            tx_kbps: 100_000,
            rx_kbps: 200_000,
            ..Default::default()
        }
    );

    let mut disabled = BoxOptions {
        network: crate::runtime::options::NetworkSpec::Disabled,
        ..Default::default()
    };
    let error = org_policy()
        .apply_to(&mut disabled)
        .expect_err("a box without a NIC has nothing to shape")
        .to_string();
    assert!(error.contains("enabled network interface"), "{error}");
    // An all-zero policy is what the platform hands a box without network.
    NetworkPolicy::default().apply_to(&mut disabled).unwrap();
    assert!(disabled.advanced.network_rate_limit.is_unlimited());
}

#[tokio::test]
async fn box_config_persists_the_policy_and_defaults_older_rows_to_none() {
    let home = tempfile::TempDir::new_in("/tmp").unwrap();
    let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: home.path().to_owned(),
        ..Default::default()
    })
    .unwrap();
    let mut config = super::tests::test_box_config_in_layout(false, &runtime);
    config.options = capped(7_000);
    config.network_policy = Some(org_policy());

    let json = serde_json::to_value(&config).unwrap();
    assert_eq!(json["network_policy"]["cps_burst"], 64);
    let back: BoxConfig = serde_json::from_value(json.clone()).unwrap();
    assert_eq!(back.network_policy, Some(org_policy()));
    assert_eq!(back.effective_network_policy(), org_policy());

    // A row written before the policy existed carries user bandwidth only.
    let mut legacy = json;
    legacy.as_object_mut().unwrap().remove("network_policy");
    let legacy: BoxConfig = serde_json::from_value(legacy).unwrap();
    assert_eq!(legacy.network_policy, None);
    assert_eq!(
        legacy.effective_network_policy(),
        NetworkPolicy {
            tx_kbps: 7_000,
            ..Default::default()
        }
    );

    // Archives and public responses are built from `options`, which never
    // carries the platform knobs.
    let exported = serde_json::to_string(&config.options).unwrap();
    for knob in ["cps_burst", "max_new_cps", "tx_pps", "burst_bytes"] {
        assert!(
            !exported.contains(knob),
            "{knob} leaked into options: {exported}"
        );
    }
}

#[cfg(feature = "runner-internal")]
#[tokio::test]
async fn trusted_create_persists_the_policy_beside_user_bandwidth() {
    let home = tempfile::TempDir::new_in("/tmp").unwrap();
    let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: home.path().to_owned(),
        ..Default::default()
    })
    .unwrap();

    let local = LocalRuntime(Arc::clone(&runtime));
    let (bx, created) = local
        .get_or_create_for_runner(capped(10_000).into(), None, org_policy())
        .await
        .unwrap();
    assert!(created);
    let (stored, _) = runtime.box_manager.box_by_id(bx.id()).unwrap().unwrap();
    assert_eq!(stored.network_policy, Some(org_policy()));
    assert_eq!(stored.effective_network_policy(), org_policy());
    assert_eq!(
        stored.options.advanced.network_rate_limit,
        org_policy().bandwidth()
    );

    // A plain create persists no policy and keeps the user's bandwidth.
    let plain = runtime.create(capped(10_000), None).await.unwrap();
    let (stored, _) = runtime.box_manager.box_by_id(plain.id()).unwrap().unwrap();
    assert_eq!(stored.network_policy, None);
    assert_eq!(
        stored.effective_network_policy(),
        NetworkPolicy::from(NetworkRateLimit {
            tx_kbps: Some(10_000),
            rx_kbps: None
        })
    );
}

#[tokio::test]
async fn get_or_create_reuses_only_matching_bandwidth() {
    let home = tempfile::TempDir::new_in("/tmp").unwrap();
    let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: home.path().to_owned(),
        ..Default::default()
    })
    .unwrap();
    let local = LocalRuntime(Arc::clone(&runtime));
    let name = Some("capped-box".to_string());

    let (_, created) = runtime
        .get_or_create(capped(100_000), name.clone())
        .await
        .unwrap();
    assert!(created);

    // Same effective bandwidth, different user options: reuse.
    let (_, reused) =
        RuntimeBackend::get_or_create(&local, capped(100_000).into_entries(), name.clone())
            .await
            .unwrap();
    assert!(!reused);

    // A stricter request must not silently run at the stored cap.
    let error = RuntimeBackend::get_or_create(&local, capped(20_000).into_entries(), name.clone())
        .await
        .err()
        .expect("a different bandwidth must not reuse the box")
        .to_string();
    assert!(error.contains("network_rate_limit"), "{error}");

    // Omitting bandwidth is a request for an unlimited box, not for the cap.
    let error = RuntimeBackend::get_or_create(&local, BoxOptions::default().into_entries(), name)
        .await
        .err()
        .expect("an unlimited request must not reuse a capped box")
        .to_string();
    assert!(error.contains("network_rate_limit"), "{error}");
}
