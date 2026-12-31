use std::path::Path;

use tempfile::TempDir;

use super::*;
use crate::litebox::archive::{
    FullCheckpointManifest, GUEST_ROOTFS_FILENAME, MANIFEST_FILENAME, MEMORY_FILENAME,
    MemoryCheckpointMetadata, STATE_FILENAME, build_full_archive, build_zstd_tar_archive,
    sha256_file, sparse_sha256_file,
};
use crate::runtime::layout::FilesystemLayout;
use crate::runtime::options::{BoxliteOptions, NetworkMode};
use crate::runtime::types::BoxStatus;
use crate::vmm::VmmKind;

const TEST_PLATFORM: &str = "linux-x86_64-kvm";

fn native_options() -> BoxOptions {
    let mut options = BoxOptions::default();
    options.advanced.vmm = Some(VmmKind::Native);
    options
}

fn sample_full_manifest(
    state_checksum: String,
    state_size_bytes: u64,
    memory_checksum: String,
    memory_size_bytes: u64,
    guest_rootfs_checksum: Option<String>,
    container_disk_checksum: String,
) -> FullCheckpointManifest {
    FullCheckpointManifest {
        format_version: FullCheckpointManifest::FORMAT_VERSION,
        box_name: Some("imported-ckpt".into()),
        image: "alpine:latest".into(),
        box_options: native_options(),
        memory_checkpoint: MemoryCheckpointMetadata {
            memory_size_bytes,
            engine: "native".into(),
            platform: TEST_PLATFORM.into(),
            container_id: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".into(),
            state_checksum,
            state_size_bytes,
            memory_checksum,
            guest_rootfs_checksum,
            outbound_disabled: false,
            cpu_model: None,
            cpu_fingerprint: None,
        },
        container_disk_checksum,
        exported_at: "2026-12-21T00:00:00Z".into(),
    }
}

fn build_fixture_files(
    dir: &Path,
) -> (
    std::path::PathBuf,
    std::path::PathBuf,
    std::path::PathBuf,
    std::path::PathBuf,
) {
    let disk = dir.join("disk.qcow2");
    crate::disk::qcow2::write_test_qcow2(&disk, None);
    let state = dir.join(STATE_FILENAME);
    std::fs::write(&state, b"BXLVMST1-synthetic-state-payload").unwrap();
    let memory = dir.join(MEMORY_FILENAME);
    let mut mem_bytes = vec![0u8; 128 * 1024];
    mem_bytes[4096] = 0x5a;
    mem_bytes[96 * 1024] = 0xa5;
    std::fs::write(&memory, &mem_bytes).unwrap();
    let guest_rootfs = dir.join(GUEST_ROOTFS_FILENAME);
    std::fs::write(&guest_rootfs, b"synthetic-guest-rootfs-ext4").unwrap();
    (disk, state, memory, guest_rootfs)
}

fn manifest_for_files(
    disk: &Path,
    state: &Path,
    memory: &Path,
    guest_rootfs: &Path,
) -> FullCheckpointManifest {
    sample_full_manifest(
        sha256_file(state).unwrap(),
        std::fs::metadata(state).unwrap().len(),
        sparse_sha256_file(memory).unwrap(),
        std::fs::metadata(memory).unwrap().len(),
        Some(sha256_file(guest_rootfs).unwrap()),
        sha256_file(disk).unwrap(),
    )
}

fn write_corrupt_tail_archive(archive_path: &Path, manifest: &[u8]) {
    let mut builder = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_gnu();
    header.set_mode(0o644);
    header.set_size(manifest.len() as u64);
    header.set_cksum();
    builder
        .append_data(&mut header, MANIFEST_FILENAME, manifest)
        .unwrap();
    builder.get_mut().extend([0xff; 512]);
    let tar = builder.into_inner().unwrap();
    std::fs::write(archive_path, tar).unwrap();
}

fn new_test_runtime() -> (Arc<RuntimeImpl>, TempDir) {
    let dir = TempDir::new_in("/tmp").unwrap();
    let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: dir.path().join("runtime"),
        ..Default::default()
    })
    .unwrap();
    (runtime, dir)
}

#[test]
fn checkpoint_manifest_is_checked_before_archive_members_are_extracted() {
    let dir = TempDir::new_in("/tmp").unwrap();
    let layout = FilesystemLayout::new(dir.path().join("home"), Default::default());
    std::fs::create_dir_all(layout.temp_dir()).unwrap();
    let archive_path = dir.path().join("checkpoint.boxlite");

    let valid = sample_full_manifest(
        "sha256:state".into(),
        64,
        "sparse-sha256:memory".into(),
        128 * 1024,
        Some("sha256:guest".into()),
        "sha256:disk".into(),
    );

    let mut empty_disk_checksum = valid.clone();
    empty_disk_checksum.container_disk_checksum.clear();

    let mut zero_state_size = valid.clone();
    zero_state_size.memory_checkpoint.state_size_bytes = 0;

    let mut zero_memory_size = valid.clone();
    zero_memory_size.memory_checkpoint.memory_size_bytes = 0;

    let mut bad_state_prefix = valid.clone();
    bad_state_prefix.memory_checkpoint.state_checksum = "sparse-sha256:state".into();

    let mut bad_memory_prefix = valid.clone();
    bad_memory_prefix.memory_checkpoint.memory_checksum = "sha256:memory".into();

    let mut wrong_engine = valid.clone();
    wrong_engine.memory_checkpoint.engine = "libkrun".into();

    let mut wrong_platform = valid.clone();
    wrong_platform.memory_checkpoint.platform = "darwin-arm64-hvf".into();

    let mut non_native_target = valid.clone();
    non_native_target.box_options.advanced.vmm = Some(VmmKind::Libkrun);

    let mut nested = valid.clone();
    nested.box_options.advanced.nested_virtualization = true;

    let mut nested_non_native = nested.clone();
    nested_non_native.box_options.advanced.vmm = Some(VmmKind::Libkrun);

    let mut nested_wrong_platform = nested.clone();
    nested_wrong_platform.memory_checkpoint.platform = "darwin-arm64-hvf".into();

    for (manifest, policy, expected_kind) in [
        (
            &empty_disk_checksum,
            ArchiveImportPolicy::Trusted,
            "storage",
        ),
        (&zero_state_size, ArchiveImportPolicy::Trusted, "storage"),
        (&zero_memory_size, ArchiveImportPolicy::Trusted, "storage"),
        (&bad_state_prefix, ArchiveImportPolicy::Trusted, "storage"),
        (&bad_memory_prefix, ArchiveImportPolicy::Trusted, "storage"),
        (&valid, ArchiveImportPolicy::UntrustedRemote, "unsupported"),
        (&nested, ArchiveImportPolicy::UntrustedRemote, "unsupported"),
        (&wrong_engine, ArchiveImportPolicy::Trusted, "unsupported"),
        (&wrong_platform, ArchiveImportPolicy::Trusted, "unsupported"),
        (
            &non_native_target,
            ArchiveImportPolicy::Trusted,
            "unsupported",
        ),
        (
            &nested_non_native,
            ArchiveImportPolicy::Trusted,
            "unsupported",
        ),
        (
            &nested_wrong_platform,
            ArchiveImportPolicy::Trusted,
            "unsupported",
        ),
    ] {
        write_corrupt_tail_archive(&archive_path, &manifest.to_json_bytes().unwrap());
        let err = extract_and_validate_with_platform(&archive_path, &layout, policy, TEST_PLATFORM)
            .unwrap_err();
        match expected_kind {
            "storage" => assert!(matches!(err, BoxliteError::Storage(_)), "{err:?}"),
            "unsupported" => assert!(matches!(err, BoxliteError::Unsupported(_)), "{err:?}"),
            _ => unreachable!(),
        }
        assert_eq!(std::fs::read_dir(layout.temp_dir()).unwrap().count(), 0);
    }

    // Trusted native nested archive is rejected on non-Linux-x86_64 platforms
    // even when manifest.memory_checkpoint.platform matches the override, and
    // passes preflight on linux-x86_64-kvm (hitting the corrupt tar tail).
    write_corrupt_tail_archive(
        &archive_path,
        &nested_wrong_platform.to_json_bytes().unwrap(),
    );
    let err = extract_and_validate_with_platform(
        &archive_path,
        &layout,
        ArchiveImportPolicy::Trusted,
        "darwin-arm64-hvf",
    )
    .unwrap_err();
    assert!(
        matches!(err, BoxliteError::Unsupported(ref msg) if msg.contains("nested virtualization")),
        "{err:?}"
    );
    assert_eq!(std::fs::read_dir(layout.temp_dir()).unwrap().count(), 0);

    write_corrupt_tail_archive(&archive_path, &nested.to_json_bytes().unwrap());
    let err = extract_and_validate_with_platform(
        &archive_path,
        &layout,
        ArchiveImportPolicy::Trusted,
        TEST_PLATFORM,
    )
    .unwrap_err();
    assert!(matches!(err, BoxliteError::Storage(_)), "{err:?}");
    assert_eq!(std::fs::read_dir(layout.temp_dir()).unwrap().count(), 0);

    // Without platform override, Linux x86_64 native passes preflight (for both
    // non-nested and nested archives) and hits the corrupt tar tail; other
    // builds remain fail-closed with Unsupported.
    for manifest in [&valid, &nested] {
        write_corrupt_tail_archive(&archive_path, &manifest.to_json_bytes().unwrap());
        let err = extract_and_validate(&archive_path, &layout).unwrap_err();
        if cfg!(all(
            feature = "native",
            target_os = "linux",
            target_arch = "x86_64"
        )) {
            assert!(matches!(err, BoxliteError::Storage(_)), "{err:?}");
        } else {
            assert!(matches!(err, BoxliteError::Unsupported(_)), "{err:?}");
        }
    }
}

#[test]
fn full_checkpoint_manifest_with_secrets_is_rejected_before_extraction() {
    let dir = TempDir::new_in("/tmp").unwrap();
    let layout = FilesystemLayout::new(dir.path().join("home"), Default::default());
    std::fs::create_dir_all(layout.temp_dir()).unwrap();
    let archive_path = dir.path().join("checkpoint-secrets.boxlite");

    let mut manifest = sample_full_manifest(
        "sha256:state".into(),
        64,
        "sparse-sha256:memory".into(),
        128 * 1024,
        Some("sha256:guest".into()),
        "sha256:disk".into(),
    );
    manifest
        .box_options
        .secrets
        .push(crate::runtime::options::Secret {
            name: "api_key".into(),
            hosts: vec!["api.example.com".into()],
            placeholder: "<BOXLITE_SECRET:api_key>".into(),
            value: "secret-value".into(),
            headers: Some(std::collections::BTreeMap::from([(
                "Authorization".into(),
                "Bearer {value}".into(),
            )])),
        });

    write_corrupt_tail_archive(&archive_path, &manifest.to_json_bytes().unwrap());
    let err = extract_and_validate_with_platform(
        &archive_path,
        &layout,
        ArchiveImportPolicy::Trusted,
        TEST_PLATFORM,
    )
    .unwrap_err();
    assert!(matches!(err, BoxliteError::Unsupported(_)), "{err:?}");
    assert!(
        err.to_string().contains("secrets"),
        "unexpected error: {err}"
    );
    assert_eq!(std::fs::read_dir(layout.temp_dir()).unwrap().count(), 0);
}

#[tokio::test]
async fn full_checkpoint_import_stages_dual_files_without_receipts_or_extra_members() {
    let (runtime, dir) = new_test_runtime();
    let (disk, state, memory, guest_rootfs) = build_fixture_files(dir.path());
    let extra = dir.path().join("extra.txt");
    std::fs::write(&extra, b"must-not-leak-into-box-home").unwrap();

    let mut manifest = manifest_for_files(&disk, &state, &memory, &guest_rootfs);
    manifest.memory_checkpoint.outbound_disabled = true;
    manifest.box_options.deny_net = Some(vec!["blocked.example:443".into()]);
    let archive_path = dir.path().join("checkpoint.boxlite");
    build_zstd_tar_archive(
        &archive_path,
        &manifest.to_json_bytes().unwrap(),
        &[
            (disk.as_path(), disk_filenames::CONTAINER_DISK),
            (state.as_path(), STATE_FILENAME),
            (memory.as_path(), MEMORY_FILENAME),
            (guest_rootfs.as_path(), GUEST_ROOTFS_FILENAME),
            (extra.as_path(), "extra.txt"),
        ],
        1,
    )
    .unwrap();

    let imported = import_box_with_platform(
        &runtime,
        BoxArchive::new(&archive_path),
        Some("restored".into()),
        TEST_PLATFORM,
    )
    .await
    .unwrap();

    let (config, box_state) = runtime
        .box_manager
        .box_by_id(imported.id())
        .unwrap()
        .unwrap();
    assert_eq!(box_state.status, BoxStatus::Configured);
    assert!(box_state.pending_memory_restore);
    assert_eq!(box_state.rootfs_initialized, Some(true));
    assert_eq!(box_state.pid, None);
    assert_eq!(
        config.container.id.as_str(),
        manifest.memory_checkpoint.container_id
    );
    assert_eq!(
        box_state.outbound_policy.as_ref().map(|p| p.mode.clone()),
        Some(NetworkMode::Disabled)
    );
    assert_eq!(config.options.deny_net, manifest.box_options.deny_net);
    assert_eq!(
        box_state.outbound_policy.unwrap().deny_net,
        manifest.box_options.deny_net
    );

    let checkpoint_dir = BoxFilesystemLayout::checkpoint_dir_for(&config.box_home);
    assert_eq!(
        std::fs::read(checkpoint_dir.join(STATE_FILENAME)).unwrap(),
        std::fs::read(&state).unwrap()
    );
    assert_eq!(
        std::fs::read(checkpoint_dir.join(MEMORY_FILENAME)).unwrap(),
        std::fs::read(&memory).unwrap()
    );
    assert_eq!(
        std::fs::read(checkpoint_dir.join(GUEST_ROOTFS_FILENAME)).unwrap(),
        std::fs::read(&guest_rootfs).unwrap()
    );
    assert!(
        config
            .box_home
            .join("disks")
            .join(disk_filenames::CONTAINER_DISK)
            .exists()
    );
    assert!(!config.box_home.join("extra.txt").exists());
    assert!(!checkpoint_dir.join("extra.txt").exists());

    // Zero disk receipt files are written.
    let mut entries: Vec<String> = std::fs::read_dir(&checkpoint_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    entries.sort();
    assert_eq!(
        entries,
        vec![GUEST_ROOTFS_FILENAME, MEMORY_FILENAME, STATE_FILENAME]
    );
    assert_eq!(
        std::fs::read_dir(runtime.layout.temp_dir())
            .unwrap()
            .count(),
        0
    );
}

#[tokio::test]
async fn full_checkpoint_import_rejects_tampering_size_mismatch_and_missing_members() {
    let (runtime, dir) = new_test_runtime();
    let (disk, state, memory, guest_rootfs) = build_fixture_files(dir.path());
    let base_manifest = manifest_for_files(&disk, &state, &memory, &guest_rootfs);
    let archive_path = dir.path().join("tampered.boxlite");

    // Tamper each of the 4 files independently.
    for target in ["disk", "state", "memory", "guest-rootfs"] {
        let tamper_dir = TempDir::new_in(dir.path()).unwrap();
        let (d, s, m, g) = build_fixture_files(tamper_dir.path());
        match target {
            "disk" => {
                let mut bytes = std::fs::read(&d).unwrap();
                let last = bytes.len() - 1;
                bytes[last] ^= 0xff;
                std::fs::write(&d, bytes).unwrap();
            }
            "state" => {
                let mut bytes = std::fs::read(&s).unwrap();
                bytes[0] ^= 0xff;
                std::fs::write(&s, bytes).unwrap();
            }
            "memory" => {
                let mut bytes = std::fs::read(&m).unwrap();
                bytes[4096] ^= 0xff;
                std::fs::write(&m, bytes).unwrap();
            }
            "guest-rootfs" => {
                let mut bytes = std::fs::read(&g).unwrap();
                bytes[0] ^= 0xff;
                std::fs::write(&g, bytes).unwrap();
            }
            _ => unreachable!(),
        }

        build_full_archive(&archive_path, &base_manifest, &d, &s, &m, Some(&g), 1).unwrap();
        let err = import_box_with_platform(
            &runtime,
            BoxArchive::new(&archive_path),
            None,
            TEST_PLATFORM,
        )
        .await
        .err()
        .expect("tampered member must fail import");
        assert!(
            matches!(err, BoxliteError::Storage(_)),
            "target={target} err={err:?}"
        );
        assert!(
            err.to_string().contains("checksum mismatch"),
            "target={target} err={err}"
        );
        assert!(runtime.list_info().await.unwrap().is_empty());
        assert_eq!(
            std::fs::read_dir(runtime.layout.temp_dir())
                .unwrap()
                .count(),
            0
        );
    }

    // Declared size mismatch on state and memory.
    for target in ["state", "memory"] {
        let mut bad_manifest = base_manifest.clone();
        if target == "state" {
            bad_manifest.memory_checkpoint.state_size_bytes += 1;
        } else {
            bad_manifest.memory_checkpoint.memory_size_bytes += 1;
        }
        build_full_archive(
            &archive_path,
            &bad_manifest,
            &disk,
            &state,
            &memory,
            Some(&guest_rootfs),
            1,
        )
        .unwrap();
        let err = import_box_with_platform(
            &runtime,
            BoxArchive::new(&archive_path),
            None,
            TEST_PLATFORM,
        )
        .await
        .err()
        .expect("size mismatch must fail import");
        assert!(matches!(err, BoxliteError::Storage(_)), "{err:?}");
        assert!(err.to_string().contains("size mismatch"), "{err}");
    }

    // Missing required members.
    let all_members: [(&Path, &str); 4] = [
        (disk.as_path(), disk_filenames::CONTAINER_DISK),
        (state.as_path(), STATE_FILENAME),
        (memory.as_path(), MEMORY_FILENAME),
        (guest_rootfs.as_path(), GUEST_ROOTFS_FILENAME),
    ];
    for omit in [STATE_FILENAME, MEMORY_FILENAME, GUEST_ROOTFS_FILENAME] {
        let kept: Vec<(&Path, &str)> = all_members
            .iter()
            .copied()
            .filter(|(_, name)| *name != omit)
            .collect();
        build_zstd_tar_archive(
            &archive_path,
            &base_manifest.to_json_bytes().unwrap(),
            &kept,
            1,
        )
        .unwrap();
        let err = import_box_with_platform(
            &runtime,
            BoxArchive::new(&archive_path),
            None,
            TEST_PLATFORM,
        )
        .await
        .err()
        .expect("missing member must fail import");
        assert!(matches!(err, BoxliteError::Storage(_)), "{err:?}");
        assert!(err.to_string().contains(omit), "{err}");
    }
}

#[tokio::test]
async fn full_checkpoint_import_rejects_backing_reference_and_invalid_container_id() {
    let (runtime, dir) = new_test_runtime();
    let (_, state, memory, guest_rootfs) = build_fixture_files(dir.path());
    let backing_disk = dir.path().join("backing.qcow2");
    crate::disk::qcow2::write_test_qcow2(&backing_disk, Some("/etc/passwd"));
    let archive_path = dir.path().join("backing.boxlite");

    let manifest = manifest_for_files(&backing_disk, &state, &memory, &guest_rootfs);
    build_full_archive(
        &archive_path,
        &manifest,
        &backing_disk,
        &state,
        &memory,
        Some(&guest_rootfs),
        1,
    )
    .unwrap();
    let err = import_box_with_platform(
        &runtime,
        BoxArchive::new(&archive_path),
        None,
        TEST_PLATFORM,
    )
    .await
    .err()
    .expect("backing file reference must fail import");
    assert!(matches!(err, BoxliteError::InvalidState(_)), "{err:?}");
    assert!(runtime.list_info().await.unwrap().is_empty());

    let (clean_disk, _, _, _) = build_fixture_files(dir.path());
    let mut bad_cid_manifest = manifest_for_files(&clean_disk, &state, &memory, &guest_rootfs);
    bad_cid_manifest.memory_checkpoint.container_id = "not-a-valid-container-id!".into();
    build_full_archive(
        &archive_path,
        &bad_cid_manifest,
        &clean_disk,
        &state,
        &memory,
        Some(&guest_rootfs),
        1,
    )
    .unwrap();
    let err = import_box_with_platform(
        &runtime,
        BoxArchive::new(&archive_path),
        None,
        TEST_PLATFORM,
    )
    .await
    .err()
    .expect("invalid container_id must fail import");
    assert!(matches!(err, BoxliteError::Storage(_)), "{err:?}");
    assert!(runtime.list_info().await.unwrap().is_empty());
}

#[tokio::test]
async fn full_checkpoint_import_persists_and_validates_restore_key() {
    let (runtime, dir) = new_test_runtime();
    let (disk, state, memory, guest_rootfs) = build_fixture_files(dir.path());
    let archive_path = dir.path().join("owned.boxlite");
    let manifest = manifest_for_files(&disk, &state, &memory, &guest_rootfs);
    build_full_archive(
        &archive_path,
        &manifest,
        &disk,
        &state,
        &memory,
        Some(&guest_rootfs),
        1,
    )
    .unwrap();

    // Empty restore key fails before committing DB state and leaves no box dir.
    let mut empty_key_archive = BoxArchive::new(&archive_path);
    empty_key_archive.restore_key = Some(String::new());
    let err = import_box_with_platform(&runtime, empty_key_archive, None, TEST_PLATFORM)
        .await
        .err()
        .expect("empty restore key must fail full checkpoint import");
    assert!(matches!(err, BoxliteError::InvalidArgument(_)), "{err:?}");
    assert!(runtime.list_info().await.unwrap().is_empty());
    let boxes_dir = runtime.layout.boxes_dir();
    let remaining_dirs: Vec<_> = boxes_dir
        .exists()
        .then(|| std::fs::read_dir(&boxes_dir).unwrap().count())
        .into_iter()
        .collect();
    assert!(remaining_dirs.iter().all(|&count| count == 0));

    // Valid restore key commits atomically with Configured + pending_memory_restore.
    let mut keyed_archive = BoxArchive::new(&archive_path);
    keyed_archive.restore_key = Some("target/1/op".into());
    let bx = import_box_with_platform(&runtime, keyed_archive, None, TEST_PLATFORM)
        .await
        .expect("full checkpoint import with restore key should succeed");
    let store = runtime.box_manager.store();
    assert!(store.matches_restore(bx.id(), "target/1/op").unwrap());
    assert!(!store.matches_restore(bx.id(), "target/2/op").unwrap());
    let saved_state = store.load_state(bx.id().as_str()).unwrap().unwrap();
    assert_eq!(saved_state.status, BoxStatus::Configured);
    assert!(saved_state.pending_memory_restore);
    assert_eq!(saved_state.pending_memory_restore_guest_rootfs, Some(true));
    assert_eq!(saved_state.rootfs_initialized, Some(true));
}

#[tokio::test]
async fn trusted_network_policy_replaces_archived_bandwidth_before_validation() {
    let (runtime, dir) = new_test_runtime();
    let (disk, state, memory, guest_rootfs) = build_fixture_files(dir.path());
    let mut manifest = manifest_for_files(&disk, &state, &memory, &guest_rootfs);
    // On its own this archive is contradictory: a cap on a box without a NIC.
    manifest.box_options.network = crate::runtime::options::NetworkSpec::Disabled;
    manifest.box_options.advanced.network_rate_limit.tx_kbps = Some(7_000);
    let archive_path = dir.path().join("stale-cap.boxlite");
    build_full_archive(
        &archive_path,
        &manifest,
        &disk,
        &state,
        &memory,
        Some(&guest_rootfs),
        1,
    )
    .unwrap();

    // An ordinary import has no authority to fix it and rejects it.
    let err = import_box_with_platform(
        &runtime,
        BoxArchive::new(&archive_path),
        None,
        TEST_PLATFORM,
    )
    .await
    .err()
    .expect("an archived cap without a network must fail a plain import");
    assert!(matches!(err, BoxliteError::InvalidArgument(_)), "{err:?}");

    // A trusted all-zero policy (the platform's answer for a box without
    // network) clears the stale cap before validation and persists nothing.
    let bx = import_box_inner(
        &runtime,
        BoxArchive::new(&archive_path),
        None,
        Some(crate::runtime::advanced_options::NetworkPolicy::default()),
        Some(TEST_PLATFORM),
    )
    .await
    .expect("the trusted policy overrides the archived cap");
    let (stored, _) = runtime.box_manager.box_by_id(bx.id()).unwrap().unwrap();
    assert_eq!(stored.network_policy, None);
    assert!(stored.options.advanced.network_rate_limit.is_unlimited());

    // A networked box gets the policy's bandwidth instead of the archived one.
    manifest.box_options.network = crate::runtime::options::NetworkSpec::Enabled {
        allow_net: Default::default(),
    };
    let archive_path = dir.path().join("org-policy.boxlite");
    build_full_archive(
        &archive_path,
        &manifest,
        &disk,
        &state,
        &memory,
        Some(&guest_rootfs),
        1,
    )
    .unwrap();
    let policy = crate::runtime::advanced_options::NetworkPolicy {
        tx_kbps: 100_000,
        rx_kbps: 200_000,
        tx_burst_bytes: 5_242_880,
        max_active_connections: 1_024,
        ..Default::default()
    };
    let bx = import_box_inner(
        &runtime,
        BoxArchive::new(&archive_path),
        None,
        Some(policy),
        Some(TEST_PLATFORM),
    )
    .await
    .expect("the trusted policy replaces the archived bandwidth");
    let (stored, _) = runtime.box_manager.box_by_id(bx.id()).unwrap().unwrap();
    assert_eq!(stored.network_policy, Some(policy));
    assert_eq!(stored.effective_network_policy(), policy);
    assert_eq!(
        stored.options.advanced.network_rate_limit,
        policy.bandwidth()
    );
}

#[test]
fn checkpoint_cpu_fingerprint_is_validated_before_archive_extraction() {
    const INTEL_FP: &str = "v1:x86_64:GenuineIntel:f6m106s6:3ab310024e7909bf";
    const AMD_FP: &str = "v1:x86_64:AuthenticAMD:f25m17s1:c8d39cce9ec4bff9";
    const INTEL_MODEL: &str = "Intel(R) Xeon(R) Platinum 8375C CPU @ 2.90GHz";

    let dir = TempDir::new_in("/tmp").unwrap();
    let layout = FilesystemLayout::new(dir.path().join("home"), Default::default());
    std::fs::create_dir_all(layout.temp_dir()).unwrap();
    let archive_path = dir.path().join("checkpoint-cpu.boxlite");

    let mut manifest = sample_full_manifest(
        "sha256:state".into(),
        64,
        "sparse-sha256:memory".into(),
        128 * 1024,
        Some("sha256:guest".into()),
        "sha256:disk".into(),
    );
    manifest.memory_checkpoint.cpu_model = Some(INTEL_MODEL.into());
    manifest.memory_checkpoint.cpu_fingerprint = Some(INTEL_FP.into());

    // 1. Mismatched CPU fingerprint fails before extracting archive members.
    write_corrupt_tail_archive(&archive_path, &manifest.to_json_bytes().unwrap());
    let err = extract_and_validate_with_platform_and_cpu(
        &archive_path,
        &layout,
        ArchiveImportPolicy::Trusted,
        TEST_PLATFORM,
        Some(AMD_FP),
    )
    .unwrap_err();
    assert!(matches!(err, BoxliteError::Unsupported(_)), "{err:?}");
    let msg = err.to_string();
    assert!(msg.contains(INTEL_FP), "{msg}");
    assert!(msg.contains(AMD_FP), "{msg}");
    assert!(msg.contains(INTEL_MODEL), "{msg}");
    assert_eq!(std::fs::read_dir(layout.temp_dir()).unwrap().count(), 0);

    // 2. Missing host CPU fingerprint fails closed before extraction.
    let err = extract_and_validate_with_platform_and_cpu(
        &archive_path,
        &layout,
        ArchiveImportPolicy::Trusted,
        TEST_PLATFORM,
        None,
    )
    .unwrap_err();
    assert!(matches!(err, BoxliteError::Unsupported(_)), "{err:?}");
    let msg = err.to_string();
    assert!(msg.contains(INTEL_FP), "{msg}");
    assert!(msg.contains(INTEL_MODEL), "{msg}");
    assert_eq!(std::fs::read_dir(layout.temp_dir()).unwrap().count(), 0);

    // 3. Blank cpu_fingerprint is rejected with InvalidArgument before extraction.
    let mut blank_fp = manifest.clone();
    blank_fp.memory_checkpoint.cpu_fingerprint = Some("   ".into());
    write_corrupt_tail_archive(&archive_path, &blank_fp.to_json_bytes().unwrap());
    let err = extract_and_validate_with_platform_and_cpu(
        &archive_path,
        &layout,
        ArchiveImportPolicy::Trusted,
        TEST_PLATFORM,
        Some(INTEL_FP),
    )
    .unwrap_err();
    assert!(matches!(err, BoxliteError::InvalidArgument(_)), "{err:?}");
    assert_eq!(std::fs::read_dir(layout.temp_dir()).unwrap().count(), 0);

    // 4. Legacy archive without cpu_fingerprint passes preflight (hits corrupt tail).
    let mut legacy = manifest.clone();
    legacy.memory_checkpoint.cpu_model = None;
    legacy.memory_checkpoint.cpu_fingerprint = None;
    write_corrupt_tail_archive(&archive_path, &legacy.to_json_bytes().unwrap());
    let err = extract_and_validate_with_platform_and_cpu(
        &archive_path,
        &layout,
        ArchiveImportPolicy::Trusted,
        TEST_PLATFORM,
        None,
    )
    .unwrap_err();
    assert!(matches!(err, BoxliteError::Storage(_)), "{err:?}");
    assert_eq!(std::fs::read_dir(layout.temp_dir()).unwrap().count(), 0);

    // 5. Matching CPU fingerprint passes preflight and extracts a valid archive.
    let (disk, state, memory, guest_rootfs) = build_fixture_files(dir.path());
    let mut matching = manifest_for_files(&disk, &state, &memory, &guest_rootfs);
    matching.memory_checkpoint.cpu_model = Some(INTEL_MODEL.into());
    matching.memory_checkpoint.cpu_fingerprint = Some(INTEL_FP.into());
    build_full_archive(
        &archive_path,
        &matching,
        &disk,
        &state,
        &memory,
        Some(&guest_rootfs),
        1,
    )
    .unwrap();
    let (decoded, _extracted) = extract_and_validate_with_platform_and_cpu(
        &archive_path,
        &layout,
        ArchiveImportPolicy::Trusted,
        TEST_PLATFORM,
        Some(INTEL_FP),
    )
    .unwrap();
    match decoded {
        ImportedManifest::Full(full) => {
            assert_eq!(
                full.memory_checkpoint.cpu_fingerprint.as_deref(),
                Some(INTEL_FP)
            );
            assert_eq!(
                full.memory_checkpoint.cpu_model.as_deref(),
                Some(INTEL_MODEL)
            );
        }
        ImportedManifest::Disk(_) => panic!("expected full manifest"),
    }
}

#[tokio::test]
async fn full_checkpoint_import_accepts_diskless_and_rejects_unexpected_guest_rootfs() {
    let (runtime, dir) = new_test_runtime();
    let (disk, state, memory, guest_rootfs) = build_fixture_files(dir.path());
    let manifest = sample_full_manifest(
        sha256_file(&state).unwrap(),
        std::fs::metadata(&state).unwrap().len(),
        sparse_sha256_file(&memory).unwrap(),
        std::fs::metadata(&memory).unwrap().len(),
        None,
        sha256_file(&disk).unwrap(),
    );
    let manifest_json: serde_json::Value =
        serde_json::from_slice(&manifest.to_json_bytes().unwrap()).unwrap();
    assert!(
        manifest_json["memory_checkpoint"]
            .get("guest_rootfs_checksum")
            .is_none()
    );

    // Unexpected guest-rootfs.ext4 member must fail closed when checksum is omitted.
    let bad_archive = dir.path().join("diskless-with-guest.boxlite");
    build_full_archive(
        &bad_archive,
        &manifest,
        &disk,
        &state,
        &memory,
        Some(&guest_rootfs),
        1,
    )
    .unwrap();
    let err =
        import_box_with_platform(&runtime, BoxArchive::new(&bad_archive), None, TEST_PLATFORM)
            .await
            .err()
            .expect("unexpected guest-rootfs.ext4 must fail import when checksum is omitted");
    assert!(matches!(err, BoxliteError::Storage(_)), "{err:?}");
    assert!(err.to_string().contains("unexpected"), "{err}");
    assert!(runtime.list_info().await.unwrap().is_empty());

    // Clean diskless initramfs checkpoint succeeds and stages only state + memory.
    let good_archive = dir.path().join("diskless.boxlite");
    build_full_archive(&good_archive, &manifest, &disk, &state, &memory, None, 1).unwrap();
    let imported = import_box_with_platform(
        &runtime,
        BoxArchive::new(&good_archive),
        Some("diskless-restored".into()),
        TEST_PLATFORM,
    )
    .await
    .expect("diskless full checkpoint import must succeed");
    let (config, saved) = runtime
        .box_manager
        .box_by_id(imported.id())
        .unwrap()
        .unwrap();
    assert_eq!(saved.status, BoxStatus::Configured);
    assert!(saved.pending_memory_restore);
    assert_eq!(saved.pending_memory_restore_guest_rootfs, Some(false));
    let checkpoint_dir = BoxFilesystemLayout::checkpoint_dir_for(&config.box_home);
    let mut entries: Vec<String> = std::fs::read_dir(&checkpoint_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    entries.sort();
    assert_eq!(entries, vec![MEMORY_FILENAME, STATE_FILENAME]);
}
