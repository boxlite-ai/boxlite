use super::{tests::v3_manifest, *};
use crate::litebox::archive::{
    MANIFEST_FILENAME, build_zstd_tar_archive, disk::MANAGED_MOUNTS_ARCHIVE_VERSION,
    full::build_full_archive,
};
use crate::runtime::options::BoxliteOptions;
use crate::vmm::VmmKind;
use tempfile::TempDir;

fn sample_full_manifest() -> FullCheckpointManifest {
    FullCheckpointManifest {
        format_version: FullCheckpointManifest::FORMAT_VERSION,
        box_name: None,
        image: "alpine:latest".into(),
        box_options: BoxOptions::default(),
        memory_checkpoint: MemoryCheckpointMetadata {
            memory_size_bytes: 10,
            engine: VmmKind::Libkrun.as_checkpoint_engine_id().into(),
            platform: VmmKind::Libkrun
                .memory_checkpoint_platform()
                .unwrap_or("linux-x86_64-kvm")
                .to_string(),
            container_id: "cont-123".into(),
            vmstate_checksum: "sparse-sha256:0000".into(),
            vmstate_size_bytes: 10,
            guest_rootfs_checksum: "0000".into(),
            outbound_disabled: false,
        },
        container_disk_checksum: "0000".into(),
        exported_at: "2026-07-26T00:00:00Z".into(),
    }
}

#[test]
fn checkpoint_manifest_is_checked_before_archive_members_are_extracted() {
    use crate::runtime::layout::FilesystemLayout;

    let dir = TempDir::new().unwrap();
    let layout = FilesystemLayout::new(dir.path().join("home"), Default::default());
    std::fs::create_dir_all(layout.temp_dir()).unwrap();

    let container_path = dir.path().join("disk.qcow2");
    std::fs::write(&container_path, b"disk").unwrap();
    let manifest_path = dir.path().join(MANIFEST_FILENAME);
    let archive_path = dir.path().join("ckpt.boxlite");

    let manifest = sample_full_manifest();
    for (policy, bad_engine, bad_platform) in [
        (ArchiveImportPolicy::UntrustedRemote, None, None),
        (ArchiveImportPolicy::Trusted, Some("native"), None),
        (ArchiveImportPolicy::Trusted, None, Some("other-arch-vmm")),
    ] {
        let mut case_manifest = serde_json::to_value(&manifest).unwrap();
        if let Some(engine) = bad_engine {
            case_manifest["memory_checkpoint"]["engine"] = serde_json::json!(engine);
        }
        if let Some(platform) = bad_platform {
            case_manifest["memory_checkpoint"]["platform"] = serde_json::json!(platform);
        }
        let mut archive = tar::Builder::new(std::fs::File::create(&archive_path).unwrap());
        std::fs::write(&manifest_path, serde_json::to_vec(&case_manifest).unwrap()).unwrap();
        archive
            .append_path_with_name(&manifest_path, MANIFEST_FILENAME)
            .unwrap();
        archive
            .append_path_with_name(&container_path, disk_filenames::CONTAINER_DISK)
            .unwrap();
        // This later member would fail extraction. The policy/platform error must win.
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Symlink);
        header.set_size(0);
        archive
            .append_link(&mut header, VMSTATE_FILENAME, "unused")
            .unwrap();
        archive.finish().unwrap();

        let err = extract_and_validate_with_policy(&archive_path, &layout, policy)
            .expect_err("manifest must be rejected before disk extraction");
        assert!(matches!(err, BoxliteError::Unsupported(_)), "{err:?}");
        assert!(
            std::fs::read_dir(layout.temp_dir())
                .unwrap()
                .next()
                .is_none()
        );
    }

    // Legacy v8 full draft manifests must be rejected fail-closed as Unsupported.
    for legacy_draft in [
        serde_json::json!({
            "version": 8,
            "image": "alpine:latest",
            "memory_checkpoint": manifest.memory_checkpoint,
            "guest_disk_checksum": "",
            "container_disk_checksum": "0000",
            "exported_at": "2026-07-26T00:00:00Z",
        }),
        serde_json::json!({
            "version": 8,
            "image": "alpine:latest",
            "guest_disk_checksum": "",
            "container_disk_checksum": "0000",
            "exported_at": "2026-07-26T00:00:00Z",
        }),
        serde_json::json!({
            "version": 7,
            "image": "alpine:latest",
            "memory_checkpoint": manifest.memory_checkpoint,
            "guest_disk_checksum": "",
            "container_disk_checksum": "0000",
            "exported_at": "2026-07-26T00:00:00Z",
        }),
    ] {
        build_zstd_tar_archive(
            &archive_path,
            &serde_json::to_vec(&legacy_draft).unwrap(),
            &[(container_path.as_path(), disk_filenames::CONTAINER_DISK)],
            1,
        )
        .unwrap();
        let err = extract_and_validate(&archive_path, &layout).unwrap_err();
        assert!(matches!(err, BoxliteError::Unsupported(_)), "{err:?}");
    }

    let mut empty_checksum = manifest.clone();
    empty_checksum.container_disk_checksum.clear();

    let mut zero_vmstate = manifest.clone();
    zero_vmstate.memory_checkpoint.vmstate_size_bytes = 0;
    zero_vmstate.memory_checkpoint.memory_size_bytes = 0;

    let mut mismatched_size = manifest.clone();
    mismatched_size.memory_checkpoint.memory_size_bytes =
        mismatched_size.memory_checkpoint.vmstate_size_bytes + 1;

    for (case_manifest, expected) in [
        (empty_checksum, "container disk checksum"),
        (zero_vmstate, "vmstate_size_bytes"),
        (mismatched_size, "memory_size_bytes"),
    ] {
        build_zstd_tar_archive(
            &archive_path,
            &case_manifest.to_json_bytes().unwrap(),
            &[(container_path.as_path(), disk_filenames::CONTAINER_DISK)],
            1,
        )
        .unwrap();
        let err = extract_and_validate(&archive_path, &layout).unwrap_err();
        assert!(
            matches!(err, BoxliteError::Storage(ref message) if message.contains(expected)),
            "{err:?}"
        );
    }

    // Missing memory_size_bytes or missing engine in full manifest must fail deserialization before extraction.
    for omitted_field in ["memory_size_bytes", "engine"] {
        let mut raw_manifest = serde_json::to_value(&manifest).unwrap();
        raw_manifest["memory_checkpoint"]
            .as_object_mut()
            .unwrap()
            .remove(omitted_field);
        build_zstd_tar_archive(
            &archive_path,
            &serde_json::to_vec(&raw_manifest).unwrap(),
            &[(container_path.as_path(), disk_filenames::CONTAINER_DISK)],
            1,
        )
        .unwrap();
        let err = extract_and_validate(&archive_path, &layout).unwrap_err();
        assert!(
            matches!(err, BoxliteError::Storage(ref message) if message.contains("Invalid full checkpoint manifest")),
            "expected Invalid full checkpoint manifest for omitted '{omitted_field}', got: {err:?}"
        );
    }
}

fn build_test_memory_checkpoint_archive_with_checksum(
    dir: &Path,
    engine: &str,
    platform: &str,
    container_id: &str,
    vmstate_checksum_override: Option<&str>,
) -> std::path::PathBuf {
    let disk = dir.join("disk.qcow2");
    let vmstate = dir.join(VMSTATE_FILENAME);
    let guest_rootfs = dir.join(GUEST_ROOTFS_FILENAME);
    crate::disk::qcow2::write_test_qcow2(&disk, None);
    std::fs::write(&vmstate, b"fake-vmstate-payload").unwrap();
    std::fs::write(&guest_rootfs, b"fake-guest-rootfs").unwrap();

    let vmstate_checksum = match vmstate_checksum_override {
        Some(checksum) => checksum.to_string(),
        None => crate::litebox::archive::sparse_sha256_file(&vmstate).unwrap(),
    };
    let vmstate_size_bytes = std::fs::metadata(&vmstate).unwrap().len();

    let manifest = FullCheckpointManifest {
        format_version: FullCheckpointManifest::FORMAT_VERSION,
        box_name: Some("ckpt-box".into()),
        image: "alpine:latest".into(),
        box_options: BoxOptions::default(),
        container_disk_checksum: sha256_file(&disk).unwrap(),
        memory_checkpoint: MemoryCheckpointMetadata {
            memory_size_bytes: vmstate_size_bytes,
            engine: engine.into(),
            platform: platform.into(),
            container_id: container_id.into(),
            vmstate_checksum,
            vmstate_size_bytes,
            guest_rootfs_checksum: sha256_file(&guest_rootfs).unwrap(),
            outbound_disabled: false,
        },
        exported_at: "2026-11-25T00:00:00Z".into(),
    };

    let archive_path = dir.join("memory-ckpt.boxlite");
    build_full_archive(&archive_path, &manifest, &disk, &vmstate, &guest_rootfs, 1).unwrap();
    archive_path
}

fn build_test_memory_checkpoint_archive(
    dir: &Path,
    engine: &str,
    platform: &str,
    container_id: &str,
    tamper_vmstate_checksum: bool,
) -> std::path::PathBuf {
    let override_checksum = tamper_vmstate_checksum.then_some(
        "sparse-sha256:0000000000000000000000000000000000000000000000000000000000000000",
    );
    build_test_memory_checkpoint_archive_with_checksum(
        dir,
        engine,
        platform,
        container_id,
        override_checksum,
    )
}

#[tokio::test]
async fn memory_checkpoint_import_rejects_untrusted_tampered_and_mismatched_platform() {
    let current_engine = VmmKind::Libkrun.as_checkpoint_engine_id();
    let current_platform = VmmKind::Libkrun
        .memory_checkpoint_platform()
        .unwrap_or("linux-x86_64-kvm");
    let wrong_platform = if current_platform == "macos-aarch64-hvf" {
        "linux-x86_64-kvm"
    } else {
        "macos-aarch64-hvf"
    };
    let valid_cid = ContainerID::new().as_str().to_string();

    // 1. Untrusted upload policy rejected with Unsupported.
    {
        let home = tempfile::tempdir().unwrap();
        let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
            home_dir: home.path().join("runtime"),
            ..Default::default()
        })
        .unwrap();
        let path = build_test_memory_checkpoint_archive(
            home.path(),
            current_engine,
            current_platform,
            &valid_cid,
            false,
        );
        let err = import_box(&runtime, BoxArchive::from_untrusted_upload(&path), None)
            .await
            .err()
            .expect("untrusted memory checkpoint import must fail");
        assert!(matches!(err, BoxliteError::Unsupported(_)), "{err:?}");
        assert!(runtime.list_info().await.unwrap().is_empty());
        assert_eq!(
            std::fs::read_dir(runtime.layout.temp_dir())
                .unwrap()
                .count(),
            0
        );
    }

    // 2. Tampered vmstate checksum rejected without leaking boxes or temp dirs.
    {
        let home = tempfile::tempdir().unwrap();
        let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
            home_dir: home.path().join("runtime"),
            ..Default::default()
        })
        .unwrap();
        let path = build_test_memory_checkpoint_archive(
            home.path(),
            current_engine,
            current_platform,
            &valid_cid,
            true,
        );
        let err = import_box(&runtime, BoxArchive::new(&path), None)
            .await
            .err()
            .expect("tampered vmstate checksum must fail");
        if VmmKind::Libkrun.memory_checkpoint_platform().is_some() {
            assert!(
                err.to_string().contains("VM state checksum mismatch"),
                "{err:?}"
            );
        } else {
            assert!(matches!(err, BoxliteError::Unsupported(_)), "{err:?}");
        }
        assert!(runtime.list_info().await.unwrap().is_empty());
        assert_eq!(
            std::fs::read_dir(runtime.layout.temp_dir())
                .unwrap()
                .count(),
            0
        );
    }

    // 3. Engine mismatch rejected with Unsupported (fail-closed).
    for bad_engine in ["native", "firecracker", "Libkrun", ""] {
        let home = tempfile::tempdir().unwrap();
        let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
            home_dir: home.path().join("runtime"),
            ..Default::default()
        })
        .unwrap();
        let path = build_test_memory_checkpoint_archive(
            home.path(),
            bad_engine,
            current_platform,
            &valid_cid,
            false,
        );
        let err = import_box(&runtime, BoxArchive::new(&path), None)
            .await
            .err()
            .expect("mismatched engine must fail");
        assert!(matches!(err, BoxliteError::Unsupported(_)), "{err:?}");
        assert!(runtime.list_info().await.unwrap().is_empty());
        assert_eq!(
            std::fs::read_dir(runtime.layout.temp_dir())
                .unwrap()
                .count(),
            0
        );
    }

    // 4. Platform mismatch rejected with Unsupported.
    {
        let home = tempfile::tempdir().unwrap();
        let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
            home_dir: home.path().join("runtime"),
            ..Default::default()
        })
        .unwrap();
        let path = build_test_memory_checkpoint_archive(
            home.path(),
            current_engine,
            wrong_platform,
            &valid_cid,
            false,
        );
        let err = import_box(&runtime, BoxArchive::new(&path), None)
            .await
            .err()
            .expect("mismatched platform must fail");
        assert!(matches!(err, BoxliteError::Unsupported(_)), "{err:?}");
        assert!(runtime.list_info().await.unwrap().is_empty());
    }

    // 5. Invalid container_id rejected.
    if VmmKind::Libkrun.memory_checkpoint_platform().is_some() {
        let home = tempfile::tempdir().unwrap();
        let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
            home_dir: home.path().join("runtime"),
            ..Default::default()
        })
        .unwrap();
        let path = build_test_memory_checkpoint_archive(
            home.path(),
            current_engine,
            current_platform,
            "not-a-valid-container-id",
            false,
        );
        let err = import_box(&runtime, BoxArchive::new(&path), None)
            .await
            .err()
            .expect("invalid container_id must fail");
        assert!(matches!(err, BoxliteError::Storage(_)), "{err:?}");
        assert!(runtime.list_info().await.unwrap().is_empty());
    }

    // 6. Valid trusted full archive provisions Configured box with staged checkpoint/.
    if VmmKind::Libkrun.memory_checkpoint_platform().is_some() {
        let home = tempfile::tempdir().unwrap();
        let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
            home_dir: home.path().join("runtime"),
            ..Default::default()
        })
        .unwrap();
        let path = build_test_memory_checkpoint_archive(
            home.path(),
            current_engine,
            current_platform,
            &valid_cid,
            false,
        );
        let imported = import_box(&runtime, BoxArchive::new(&path), Some("restored".into()))
            .await
            .expect("valid full memory checkpoint archive must import");
        let info = imported.info().await.unwrap();
        assert_eq!(info.status, BoxStatus::Configured);
        let (config, state) = runtime
            .box_manager
            .box_by_id(imported.id())
            .unwrap()
            .unwrap();
        assert_eq!(config.container.id.as_str(), valid_cid);
        assert!(state.pending_memory_restore);
        let box_home = runtime.layout.boxes_dir().join(imported.id().as_str());
        assert!(box_home.join("disks/disk.qcow2").is_file());
        assert!(box_home.join("checkpoint/vmstate.krun").is_file());
        assert!(box_home.join("checkpoint/guest-rootfs.ext4").is_file());
        assert!(
            box_home
                .join("checkpoint")
                .join(crate::litebox::checkpoint::READY)
                .is_file()
        );
    }
}

#[tokio::test]
async fn memory_checkpoint_import_rejects_legacy_sha256_and_invalid_prefixes() {
    let Some(current_platform) = VmmKind::Libkrun.memory_checkpoint_platform() else {
        return;
    };
    let current_engine = VmmKind::Libkrun.as_checkpoint_engine_id();
    let valid_cid = ContainerID::new().as_str().to_string();

    let tmp_dir = tempfile::tempdir().unwrap();
    let tmp_vmstate = tmp_dir.path().join("tmp-vmstate");
    std::fs::write(&tmp_vmstate, b"fake-vmstate-payload").unwrap();
    let legacy_checksum = sha256_file(&tmp_vmstate).unwrap();

    // Legacy `sha256:` (even with matching digest), empty, or unsupported prefixes must be rejected.
    for bad_prefix in [legacy_checksum.as_str(), "", "md5:0000"] {
        let home = tempfile::tempdir().unwrap();
        let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
            home_dir: home.path().join("runtime"),
            ..Default::default()
        })
        .unwrap();
        let path = build_test_memory_checkpoint_archive_with_checksum(
            home.path(),
            current_engine,
            current_platform,
            &valid_cid,
            Some(bad_prefix),
        );
        let err = import_box(&runtime, BoxArchive::new(&path), None)
            .await
            .err()
            .expect("non-sparse vmstate checksum prefix must fail");
        assert!(matches!(err, BoxliteError::Storage(_)), "{err:?}");
        assert!(
            err.to_string().contains("sparse-sha256:"),
            "unexpected error for prefix '{bad_prefix}': {err:?}"
        );
    }
}

#[tokio::test]
async fn install_checkpoint_artifacts_and_provision_box_with_restore_stage_box() {
    let home = tempfile::tempdir().unwrap();
    let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: home.path().join("runtime"),
        ..Default::default()
    })
    .unwrap();

    let extract_dir = tempfile::tempdir().unwrap();
    let disk = extract_dir.path().join(disk_filenames::CONTAINER_DISK);
    crate::disk::qcow2::write_test_qcow2(&disk, None);
    std::fs::write(extract_dir.path().join(VMSTATE_FILENAME), b"vmstate").unwrap();
    std::fs::write(extract_dir.path().join(GUEST_ROOTFS_FILENAME), b"rootfs").unwrap();

    let staging_temp = tempfile::Builder::new()
        .prefix("import-staging-")
        .tempdir_in(runtime.layout.temp_dir())
        .unwrap();
    install_disks(extract_dir.path(), staging_temp.path()).unwrap();
    install_checkpoint_artifacts(extract_dir.path(), staging_temp.path()).unwrap();

    let cid = ContainerID::new();
    let outbound = OutboundNetworkConfig {
        mode: NetworkMode::Disabled,
        allow_net: Vec::new(),
    };
    let litebox = runtime
        .provision_box_with_restore(
            staging_temp.path().to_path_buf(),
            Some("restored-box".into()),
            BoxOptions::default(),
            BoxStatus::Configured,
            None,
            None,
            Some(cid.clone()),
            Some(outbound.clone()),
        )
        .await
        .unwrap();

    let (config, state) = runtime
        .box_manager
        .box_by_id(litebox.id())
        .unwrap()
        .unwrap();
    assert_eq!(state.status, BoxStatus::Configured);
    assert!(state.pending_memory_restore);
    assert_eq!(config.container.id, cid);
    assert_eq!(state.outbound_policy, Some(outbound));

    let box_home = runtime.layout.boxes_dir().join(litebox.id().as_str());
    let disk = box_home.join("disks/disk.qcow2");
    let before = std::fs::read(&disk).unwrap();
    let snapshot = litebox
        .snapshots()
        .create(Default::default(), "pending")
        .await;
    assert!(
        matches!(snapshot, Err(BoxliteError::InvalidState(ref e)) if e.contains("pending")),
        "pending restore must not fork its validated disk: {snapshot:?}"
    );
    assert_eq!(std::fs::read(&disk).unwrap(), before);
    assert!(box_home.join("disks/disk.qcow2").is_file());
    assert!(box_home.join("checkpoint").join(VMSTATE_FILENAME).is_file());
    assert!(
        box_home
            .join("checkpoint")
            .join(GUEST_ROOTFS_FILENAME)
            .is_file()
    );
}

#[tokio::test]
async fn import_ignores_extra_staging_files_in_archive() {
    let home = tempfile::tempdir().unwrap();
    let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: home.path().join("runtime"),
        ..Default::default()
    })
    .unwrap();
    let disk = home.path().join("disk.qcow2");
    crate::disk::qcow2::write_test_qcow2(&disk, None);
    let mut manifest = v3_manifest(BoxOptions::default());
    manifest.version = MANAGED_MOUNTS_ARCHIVE_VERSION;
    manifest.container_disk_checksum = sha256_file(&disk).unwrap();
    let manifest_bytes = serde_json::to_vec(&manifest).unwrap();
    let archive_path = home.path().join("extra-staging.boxlite");
    {
        let file = std::fs::File::create(&archive_path).unwrap();
        let encoder = zstd::Encoder::new(file, 1).unwrap();
        let mut tar = tar::Builder::new(encoder);

        let mut header = tar::Header::new_gnu();
        header.set_size(manifest_bytes.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        tar.append_data(&mut header, MANIFEST_FILENAME, manifest_bytes.as_slice())
            .unwrap();

        tar.append_path_with_name(&disk, disk_filenames::CONTAINER_DISK)
            .unwrap();

        let evil_bytes = b"should-not-enter-box-home";
        let mut evil_header = tar::Header::new_gnu();
        evil_header.set_size(evil_bytes.len() as u64);
        evil_header.set_mode(0o644);
        evil_header.set_cksum();
        tar.append_data(&mut evil_header, "staging/evil.txt", evil_bytes.as_slice())
            .unwrap();

        tar.into_inner().unwrap().finish().unwrap();
    }

    let litebox = import_box(&runtime, BoxArchive::new(&archive_path), None)
        .await
        .expect("valid archive with extra regular file must import cleanly");
    let box_home = runtime.layout.boxes_dir().join(litebox.id().as_str());
    assert!(
        box_home
            .join("disks")
            .join(disk_filenames::CONTAINER_DISK)
            .is_file()
    );
    assert!(
        !box_home.join("evil.txt").exists(),
        "extra staging/evil.txt member must not persist in box home"
    );
    assert!(
        !box_home.join("staging").join("evil.txt").exists(),
        "extra staging/evil.txt member must not persist under staging/ in box home"
    );
    assert_eq!(
        std::fs::read_dir(runtime.layout.temp_dir())
            .unwrap()
            .count(),
        0
    );
}
