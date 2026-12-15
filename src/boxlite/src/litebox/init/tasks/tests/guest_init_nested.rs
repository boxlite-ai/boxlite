use super::tests::{bootstrap_for_version_gate, guest_with_bootstrap, run_with_served_guest};
use boxlite_shared::BoxliteError;

#[tokio::test]
async fn nested_virtualization_checks_agent_before_init() {
    for auto in [true, false] {
        for (version, probe) in [("0.9.7", true), ("bad", true), ("1.0.0", false)] {
            let mut guest = guest_with_bootstrap(version, true, tonic::Code::Ok);
            guest.supports_kvm_probe = probe;
            let mut config = bootstrap_for_version_gate();
            config.require_kvm = true;
            let (result, served) = run_with_served_guest(guest, config, auto).await;
            assert!(matches!(result, Err(BoxliteError::Unsupported(_))));
            assert_eq!(
                served.ping_calls.load(std::sync::atomic::Ordering::SeqCst),
                1
            );
            assert_eq!(*served.bootstrap_calls.lock().unwrap(), 0);
            assert_eq!(*served.guest_init_calls.lock().unwrap(), 0);
            assert_eq!(*served.container_init_calls.lock().unwrap(), 0);
        }
    }
}

#[tokio::test]
async fn nested_virtualization_both_rpc_paths_require_kvm() {
    for status in [tonic::Code::Ok, tonic::Code::Unimplemented] {
        let mut guest = guest_with_bootstrap("1.0.0", true, status);
        guest.supports_kvm_probe = true;
        let mut config = bootstrap_for_version_gate();
        config.require_kvm = true;
        let (result, served) = run_with_served_guest(guest, config, false).await;
        result.unwrap();
        assert_eq!(
            *served.container_init_calls.lock().unwrap(),
            usize::from(status == tonic::Code::Unimplemented)
        );
    }
}
