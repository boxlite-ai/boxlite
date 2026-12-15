use super::*;

#[test]
fn nested_device_requires_one_uncovered_kvm_mapping() {
    let kvm = ProtoContainerDevice {
        source: "/dev/kvm".into(),
        destination: "/dev/kvm".into(),
        ..Default::default()
    };
    for devices in [
        vec![],
        vec![kvm.clone(), kvm.clone()],
        vec![ProtoContainerDevice {
            source: "/dev/null".into(),
            ..kvm.clone()
        }],
    ] {
        assert!(matches!(
            ContainerDevices::for_init(devices, true, &[]),
            Err(BoxliteError::Unsupported(_))
        ));
    }
    for destination in ["/", "/dev", "/dev/kvm"] {
        let mount = boxlite_shared::BindMount {
            destination: destination.into(),
            ..Default::default()
        };
        let err = ContainerDevices::for_init(vec![kvm.clone()], true, &[mount]).unwrap_err();
        assert!(
            matches!(err,BoxliteError::Unsupported(ref message) if message.contains("unobstructed"))
        );
    }
}

#[test]
fn nested_device_rejects_a_non_kvm_character_node_and_symlink() {
    assert!(probe_kvm(Path::new("/dev/null")).is_err());
    assert_eq!(
        probe_kvm(Path::new("/dev/fd/0"))
            .unwrap_err()
            .raw_os_error(),
        Some(nix::libc::ELOOP)
    );
}
