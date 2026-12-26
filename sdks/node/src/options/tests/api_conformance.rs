use super::*;
use boxlite_shared::errors::BoxliteError;

#[test]
fn port_protocol() {
    let convert = |protocol: Option<&str>| {
        let mut options = empty_js_box_options();
        options.ports = Some(vec![JsPortSpec {
            host_port: None,
            guest_port: 9000,
            protocol: protocol.map(str::to_owned),
            host_ip: None,
        }]);
        CreateBoxOptions::try_from(options).map(|core| {
            assert_eq!(core.ports.len(), 1);
            assert_eq!(core.ports[0].guest_port, 9000);
            core.ports[0].protocol
        })
    };
    assert_eq!(convert(None).unwrap(), PortProtocol::Tcp);
    assert_eq!(convert(Some("tcp")).unwrap(), PortProtocol::Tcp);
    assert_eq!(convert(Some("udp")).unwrap(), PortProtocol::Udp);
    match convert(Some("UDP")) {
        Ok(PortProtocol::Udp) => println!("CONFORMANCE udp.node pass"),
        Ok(PortProtocol::Tcp) => println!("CONFORMANCE udp.node tcp"),
        Err(BoxliteError::InvalidArgument(message)) => {
            assert!(message.to_lowercase().contains("protocol"), "{message}");
            println!("CONFORMANCE udp.node pass");
        }
        Err(error) => panic!("unexpected protocol error: {error}"),
    }
}

#[test]
fn conflicting_mount_origins_with_subpath() {
    let convert = |host_path| {
        let mut options = empty_js_box_options();
        options.volumes = Some(vec![js_volume(
            Some("workspace"),
            host_path,
            "/data",
            None,
            Some("subdir"),
        )]);
        CreateBoxOptions::try_from(options)
    };
    let managed = MountSpec {
        sub_path: Some("subdir".into()),
        ..MountSpec::volume_mount("workspace", "/data")
    };
    assert_eq!(
        convert(None).unwrap().mounts,
        std::slice::from_ref(&managed)
    );
    match convert(Some("/tmp/data")) {
        Err(BoxliteError::InvalidArgument(message)) => {
            assert!(message.contains("managedVolume") && message.contains("hostPath"));
            println!("CONFORMANCE mount.node pass");
        }
        Ok(core) => {
            assert!(core.volumes.is_empty());
            assert_eq!(core.mounts, [managed]);
            println!("CONFORMANCE mount.node managed");
        }
        Err(error) => panic!("unexpected mount error: {error}"),
    }
}

#[test]
fn fractional_disk_size() {
    let convert = |size| {
        let mut options = empty_js_box_options();
        options.disk_size_gb = size;
        CreateBoxOptions::try_from(options).map(|core| core.disk_size_gb)
    };
    assert_eq!(convert(None).unwrap(), None);
    assert_eq!(convert(Some(1.0)).unwrap(), Some(1));
    match convert(Some(1.5)) {
        Err(BoxliteError::InvalidArgument(message)) => {
            assert!(message.to_lowercase().contains("disk"), "{message}");
            println!("CONFORMANCE disk.node pass");
        }
        Ok(Some(1)) => println!("CONFORMANCE disk.node truncated"),
        other => panic!("unexpected conversion of 1.5 GB: {other:?}"),
    }
}
