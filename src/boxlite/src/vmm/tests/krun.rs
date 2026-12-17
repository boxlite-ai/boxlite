use crate::vmm::{InstanceSpec, VmmConfig, VmmKind, create_engine};
use boxlite_shared::BoxliteError;
use std::{sync::Barrier, thread};

fn input() -> InstanceSpec {
    let mut spec: InstanceSpec = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/fixtures/outbound/bootstrap-v1.json"
    )))
    .unwrap();
    spec.network_backend_spec = None;
    spec.disable_network = true;
    spec.box_id = crate::BoxIDMint::mint().to_string();
    spec
}

fn failure(spec: InstanceSpec) -> BoxliteError {
    create_engine(VmmKind::Libkrun, VmmConfig::default())
        .unwrap()
        .create(spec)
        .err()
        .expect("invalid spec accepted")
}

#[test]
fn shim_validates_before_preparing_libkrun() {
    let dir = tempfile::tempdir().unwrap();
    let invalid = || {
        let mut spec = input();
        spec.fs_shares
            .add("missing", dir.path().join("absent"), true);
        spec
    };
    let mut spec = invalid();
    spec.cpus = Some(0);
    assert!(matches!(failure(spec), BoxliteError::InvalidArgument(_)));
    let mut spec = invalid();
    spec.hotplug_mib = 1;
    assert!(
        matches!(failure(spec), BoxliteError::Unsupported(reason) if reason == "memory hotplug reserve")
    );
    let mut spec = invalid();
    spec.checkpoint_restore = Some("checkpoint".into());
    assert!(
        matches!(failure(spec), BoxliteError::Unsupported(reason) if reason == "checkpoint restore")
    );
    let mut spec = invalid();
    spec.engine = VmmKind::Native;
    assert!(matches!(failure(spec), BoxliteError::InvalidArgument(_)));
}

#[test]
fn concurrent_krun_factories_preserve_share_errors() {
    let barrier = Barrier::new(8);
    let dir = tempfile::tempdir().unwrap();
    thread::scope(|scope| {
        for i in 0..8 {
            let barrier = &barrier;
            let path = dir.path().join(i.to_string());
            scope.spawn(move || {
                barrier.wait();
                let mut spec = input();
                spec.fs_shares.add("missing", path.clone(), true);
                let expected = format!(
                    "Filesystem share directory 'missing' not found: {}",
                    path.display()
                );
                assert!(
                    matches!(failure(spec), BoxliteError::Engine(message) if message == expected)
                );
            });
        }
    });
}

#[test]
fn registered_krun_preserves_disk_error() {
    use crate::vmm::{BlockDevice, DiskFormat, VmmError, lifecycle::VmRun};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("missing.raw");
    let mut spec = input();
    spec.block_devices.add(BlockDevice {
        block_id: "vda".into(),
        disk_path: path.clone(),
        read_only: true,
        format: DiskFormat::Raw,
    });
    let expected = format!("Disk image not found: {}", path.display());
    assert!(
        matches!(VmRun::create(spec), Err(VmmError::Runtime(BoxliteError::Engine(message))) if message == expected)
    );
}
