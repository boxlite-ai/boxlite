use boxlite_shared::errors::BoxliteError;

use crate::litebox::archive::disk::{
    ARCHIVE_VERSION, ArchiveManifest, CAPABILITY_POLICY_ARCHIVE_VERSION,
    PUBLISHED_PORTS_ARCHIVE_VERSION, archive_version_for_options, parse_manifest,
};

#[test]
fn disk_manifest_round_trips_v7_without_emitting_memory_checkpoint() {
    let legacy = serde_json::json!({
        "version": 7,
        "box_name": null,
        "image": "alpine:latest",
        "guest_disk_checksum": "",
        "container_disk_checksum": "",
        "exported_at": "2026-07-26T00:00:00Z"
    });
    let manifest = parse_manifest(&serde_json::to_vec(&legacy).unwrap()).unwrap();
    assert_eq!(manifest.version, 7);
    assert_eq!(serde_json::to_value(&manifest).unwrap(), legacy);

    let with_null = serde_json::json!({
        "version": 7,
        "box_name": null,
        "image": "alpine:latest",
        "memory_checkpoint": null,
        "guest_disk_checksum": "",
        "container_disk_checksum": "",
        "exported_at": "2026-07-26T00:00:00Z"
    });
    let decoded = parse_manifest(&serde_json::to_vec(&with_null).unwrap()).unwrap();
    assert_eq!(serde_json::to_value(&decoded).unwrap(), legacy);
}

#[test]
fn disk_parse_manifest_rejects_tagged_disk_and_legacy_v8() {
    let tagged_v8 = br#"{"format":"disk","format_version":8,"image":"alpine:latest","guest_disk_checksum":"","container_disk_checksum":"","exported_at":"2026-07-26T00:00:00Z"}"#;
    let err = parse_manifest(tagged_v8).unwrap_err();
    assert!(matches!(err, BoxliteError::Storage(_)));
    assert!(
        err.to_string()
            .contains("Unsupported disk archive version 8")
    );

    let tagged_v7 = br#"{"format":"disk","format_version":7,"image":"alpine:latest"}"#;
    assert!(matches!(
        parse_manifest(tagged_v7),
        Err(BoxliteError::Storage(_))
    ));

    let legacy_v8 = br#"{"version":8,"image":"alpine:latest","guest_disk_checksum":"","container_disk_checksum":"","exported_at":"2026-07-26T00:00:00Z"}"#;
    assert!(matches!(
        parse_manifest(legacy_v8),
        Err(BoxliteError::Unsupported(_))
    ));

    let full_v1 = br#"{"format":"full","format_version":1,"image":"alpine:latest","box_options":{},"memory_checkpoint":{"memory_size_bytes":1024},"container_disk_checksum":"","exported_at":"2026-07-26T00:00:00Z"}"#;
    assert!(matches!(
        parse_manifest(full_v1),
        Err(BoxliteError::Unsupported(_))
    ));
}

#[test]
fn configuration_an_older_importer_would_drop_raises_the_archive_version() {
    assert_eq!(ARCHIVE_VERSION, 3);
    assert_eq!(CAPABILITY_POLICY_ARCHIVE_VERSION, 4);
    assert_eq!(PUBLISHED_PORTS_ARCHIVE_VERSION, 5);

    let ordinary = crate::runtime::options::BoxOptions::default();
    assert_eq!(archive_version_for_options(&ordinary), ARCHIVE_VERSION);
    let limited = crate::BoxOptions {
        cpus: Some(0.125),
        ..ordinary.clone()
    };
    assert_eq!(archive_version_for_options(&limited), 6);

    let mut custom_advanced = crate::runtime::advanced_options::AdvancedBoxOptions::default();
    custom_advanced
        .set_capabilities(Some(
            crate::runtime::advanced_options::ContainerCapabilities {
                drop: vec!["NET_RAW".into()],
                ..Default::default()
            },
        ))
        .unwrap();
    let custom = crate::runtime::options::BoxOptions {
        advanced: custom_advanced,
        ..Default::default()
    };
    assert_eq!(
        archive_version_for_options(&custom),
        CAPABILITY_POLICY_ARCHIVE_VERSION
    );

    let mut explicit_empty_advanced =
        crate::runtime::advanced_options::AdvancedBoxOptions::default();
    explicit_empty_advanced
        .set_capabilities(Some(
            crate::runtime::advanced_options::ContainerCapabilities::default(),
        ))
        .unwrap();
    let explicit_empty = crate::runtime::options::BoxOptions {
        advanced: explicit_empty_advanced,
        ..Default::default()
    };
    assert_eq!(
        archive_version_for_options(&explicit_empty),
        CAPABILITY_POLICY_ARCHIVE_VERSION
    );

    for ports in [
        vec![crate::runtime::options::PortSpec {
            host_port: None,
            guest_port: 3000,
            protocol: crate::runtime::options::PortProtocol::Tcp,
            host_ip: None,
        }],
        vec![crate::runtime::options::PortSpec {
            host_port: Some(18080),
            guest_port: 80,
            protocol: crate::runtime::options::PortProtocol::Tcp,
            host_ip: Some("127.0.0.1".to_string()),
        }],
    ] {
        let published = crate::runtime::options::BoxOptions {
            ports,
            ..Default::default()
        };
        assert_eq!(
            archive_version_for_options(&published),
            PUBLISHED_PORTS_ARCHIVE_VERSION
        );
    }
}

#[test]
fn managed_mounts_require_archive_v7() {
    use crate::runtime::options::{MountSpec, VolumeSpec};

    let legacy = crate::runtime::options::BoxOptions {
        volumes: vec![VolumeSpec::managed_volume("workspace", "/workspace")],
        ..Default::default()
    };
    assert_eq!(archive_version_for_options(&legacy), 7);

    for mount in [
        MountSpec::volume_mount("workspace", "/workspace"),
        MountSpec::bind_mount("/srv/data", "/data"),
    ] {
        let options = crate::runtime::options::BoxOptions {
            mounts: vec![mount],
            ..Default::default()
        };
        assert_eq!(archive_version_for_options(&options), 7);
    }
}

#[test]
fn this_builds_port_exports_are_never_canonicalized_on_import() {
    let published = crate::runtime::options::BoxOptions {
        ports: vec![crate::runtime::options::PortSpec {
            host_port: Some(18080),
            guest_port: 80,
            protocol: crate::runtime::options::PortProtocol::Tcp,
            host_ip: Some("127.0.0.1".to_string()),
        }],
        ..Default::default()
    };

    assert!(
        archive_version_for_options(&published) >= PUBLISHED_PORTS_ARCHIVE_VERSION,
        "an export carrying ports must be stamped at or above the version \
         below which the importer rewrites them"
    );
}

#[test]
fn archive_manifest_type_stays_disk_only() {
    let manifest = ArchiveManifest {
        version: 7,
        box_name: None,
        image: "alpine:latest".into(),
        box_options: None,
        guest_disk_checksum: String::new(),
        container_disk_checksum: "sha256:abc".into(),
        exported_at: "2026-07-26T00:00:00Z".into(),
    };
    let value = serde_json::to_value(&manifest).unwrap();
    assert!(value.get("memory_checkpoint").is_none());
    assert!(value.get("format").is_none());
    assert!(value.get("format_version").is_none());
}

fn write_zstd_manifest_with_corrupt_tail(archive_path: &std::path::Path, manifest_bytes: &[u8]) {
    use std::io::Write;
    let mut tar_buf = Vec::new();
    {
        let mut builder = tar::Builder::new(&mut tar_buf);
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Regular);
        header.set_mode(0o644);
        header.set_size(manifest_bytes.len() as u64);
        header.set_cksum();
        builder
            .append_data(
                &mut header,
                crate::litebox::archive::MANIFEST_FILENAME,
                manifest_bytes,
            )
            .unwrap();
        builder.finish().unwrap();
    }
    assert!(tar_buf.ends_with(&[0u8; 1024]));
    tar_buf.truncate(tar_buf.len() - 1024);

    let file = std::fs::File::create(archive_path).unwrap();
    let mut encoder = zstd::Encoder::new(file, 3).unwrap();
    encoder.write_all(&tar_buf).unwrap();
    encoder.write_all(&[0xFF; 512]).unwrap();
    encoder.finish().unwrap();
}

#[test]
fn disk_v1_plain_tar_extract_and_verify_succeeds() {
    use crate::disk::constants::filenames as disk_filenames;
    use crate::litebox::archive::MANIFEST_FILENAME;
    use crate::litebox::archive::disk::extract_and_verify;

    let dir = tempfile::tempdir().unwrap();
    let archive_path = dir.path().join("v1.tar");
    let temp_root = dir.path().join("tmp");
    std::fs::create_dir_all(&temp_root).unwrap();

    let manifest_file = dir.path().join(MANIFEST_FILENAME);
    let disk_file = dir.path().join(disk_filenames::CONTAINER_DISK);
    std::fs::write(
        &manifest_file,
        br#"{"version":1,"box_name":null,"image":"alpine:latest","guest_disk_checksum":"","container_disk_checksum":"","exported_at":"2026-07-26T00:00:00Z"}"#,
    )
    .unwrap();
    std::fs::write(&disk_file, b"v1-plain-tar-disk").unwrap();

    {
        let file = std::fs::File::create(&archive_path).unwrap();
        let mut builder = tar::Builder::new(file);
        builder
            .append_path_with_name(&manifest_file, MANIFEST_FILENAME)
            .unwrap();
        builder
            .append_path_with_name(&disk_file, disk_filenames::CONTAINER_DISK)
            .unwrap();
        builder.finish().unwrap();
    }

    let (manifest, extracted_dir) = extract_and_verify(&archive_path, &temp_root).unwrap();
    assert_eq!(manifest.version, 1);
    assert!(manifest.box_options.is_none());
    assert_eq!(
        std::fs::read(extracted_dir.path().join(disk_filenames::CONTAINER_DISK)).unwrap(),
        b"v1-plain-tar-disk"
    );
}

#[test]
fn disk_v2_zstd_tar_with_checksum_extract_and_verify_succeeds() {
    use crate::disk::constants::filenames as disk_filenames;
    use crate::litebox::archive::container::{build_zstd_tar_archive, sha256_file};
    use crate::litebox::archive::disk::extract_and_verify;

    let dir = tempfile::tempdir().unwrap();
    let archive_path = dir.path().join("v2.boxlite");
    let temp_root = dir.path().join("tmp");
    std::fs::create_dir_all(&temp_root).unwrap();

    let disk_file = dir.path().join(disk_filenames::CONTAINER_DISK);
    std::fs::write(&disk_file, b"v2-zstd-disk").unwrap();
    let checksum = sha256_file(&disk_file).unwrap();

    let manifest_json = serde_json::json!({
        "version": 2,
        "box_name": "legacy-v2",
        "image": "alpine:latest",
        "guest_disk_checksum": "",
        "container_disk_checksum": checksum,
        "exported_at": "2026-07-26T00:00:00Z"
    });
    build_zstd_tar_archive(
        &archive_path,
        &serde_json::to_vec(&manifest_json).unwrap(),
        &[(disk_file.as_path(), disk_filenames::CONTAINER_DISK)],
        3,
    )
    .unwrap();

    let (manifest, extracted_dir) = extract_and_verify(&archive_path, &temp_root).unwrap();
    assert_eq!(manifest.version, 2);
    assert!(manifest.box_options.is_none());
    assert_eq!(
        std::fs::read(extracted_dir.path().join(disk_filenames::CONTAINER_DISK)).unwrap(),
        b"v2-zstd-disk"
    );
}

#[test]
fn disk_v3_to_v7_build_and_extract_roundtrip_and_wire_shape() {
    use crate::disk::constants::filenames as disk_filenames;
    use crate::litebox::archive::MANIFEST_FILENAME;
    use crate::litebox::archive::container::sha256_file;
    use crate::litebox::archive::disk::{build_archive, extract_and_verify};
    use crate::runtime::advanced_options::{AdvancedBoxOptions, ContainerCapabilities};
    use crate::runtime::options::{BoxOptions, MountSpec, PortProtocol, PortSpec, VolumeSpec};

    let mut cap_drop_adv = AdvancedBoxOptions::default();
    cap_drop_adv
        .set_capabilities(Some(ContainerCapabilities {
            drop: vec!["NET_RAW".into()],
            ..Default::default()
        }))
        .unwrap();

    let mut cap_empty_adv = AdvancedBoxOptions::default();
    cap_empty_adv
        .set_capabilities(Some(ContainerCapabilities::default()))
        .unwrap();

    let cases: Vec<(u32, BoxOptions)> = vec![
        (3, BoxOptions::default()),
        (
            4,
            BoxOptions {
                advanced: cap_drop_adv.clone(),
                ..Default::default()
            },
        ),
        (
            4,
            BoxOptions {
                advanced: cap_empty_adv,
                ..Default::default()
            },
        ),
        (
            5,
            BoxOptions {
                ports: vec![PortSpec {
                    host_port: Some(18080),
                    guest_port: 80,
                    protocol: PortProtocol::Tcp,
                    host_ip: Some("127.0.0.1".into()),
                }],
                ..Default::default()
            },
        ),
        (
            6,
            BoxOptions {
                cpus: Some(0.25),
                ..Default::default()
            },
        ),
        (
            7,
            BoxOptions {
                volumes: vec![VolumeSpec::managed_volume("ws", "/ws")],
                ..Default::default()
            },
        ),
        (
            7,
            BoxOptions {
                mounts: vec![MountSpec::bind_mount("/host", "/guest")],
                ..Default::default()
            },
        ),
        (
            7,
            BoxOptions {
                cpus: Some(0.5),
                ports: vec![PortSpec {
                    host_port: None,
                    guest_port: 3000,
                    protocol: PortProtocol::Tcp,
                    host_ip: None,
                }],
                advanced: cap_drop_adv,
                mounts: vec![MountSpec::volume_mount("data", "/data")],
                ..Default::default()
            },
        ),
    ];

    let dir = tempfile::tempdir().unwrap();
    let disk_file = dir.path().join(disk_filenames::CONTAINER_DISK);
    std::fs::write(&disk_file, b"roundtrip-disk-payload").unwrap();
    let checksum = sha256_file(&disk_file).unwrap();

    for (idx, (expected_ver, opts)) in cases.into_iter().enumerate() {
        assert_eq!(archive_version_for_options(&opts), expected_ver);

        let archive_path = dir.path().join(format!("case-{idx}.boxlite"));
        let temp_root = dir.path().join(format!("tmp-{idx}"));
        std::fs::create_dir_all(&temp_root).unwrap();

        let manifest = ArchiveManifest {
            version: expected_ver,
            box_name: Some(format!("box-{idx}")),
            image: "alpine:latest".into(),
            box_options: Some(opts),
            guest_disk_checksum: String::new(),
            container_disk_checksum: checksum.clone(),
            exported_at: "2026-07-26T00:00:00Z".into(),
        };
        build_archive(&archive_path, &manifest, &disk_file, 3).unwrap();

        // Verify manifest.json is the first member and omits full/tagged fields
        {
            let f = std::fs::File::open(&archive_path).unwrap();
            let dec = zstd::Decoder::new(f).unwrap();
            let mut tar = tar::Archive::new(dec);
            let mut entries = tar.entries().unwrap();
            let mut first = entries.next().unwrap().unwrap();
            assert_eq!(first.path().unwrap().to_str(), Some(MANIFEST_FILENAME));
            let mut raw = Vec::new();
            std::io::Read::read_to_end(&mut first, &mut raw).unwrap();
            let val: serde_json::Value = serde_json::from_slice(&raw).unwrap();
            assert_eq!(val["version"], expected_ver);
            assert!(val.get("format").is_none());
            assert!(val.get("format_version").is_none());
            assert!(val.get("memory_checkpoint").is_none());
        }

        let (decoded, extracted_dir) = extract_and_verify(&archive_path, &temp_root).unwrap();
        assert_eq!(decoded.version, expected_ver);
        assert_eq!(decoded.container_disk_checksum, checksum);
        decoded
            .box_options
            .as_ref()
            .expect("v3-v7 box_options")
            .sanitize_common()
            .unwrap();
        assert_eq!(
            std::fs::read(extracted_dir.path().join(disk_filenames::CONTAINER_DISK)).unwrap(),
            b"roundtrip-disk-payload"
        );
    }
}

#[test]
fn disk_legacy_v1_to_v7_accepts_explicit_null_memory_checkpoint() {
    for v in 1..=7 {
        let json = serde_json::json!({
            "version": v,
            "box_name": null,
            "image": "alpine:latest",
            "memory_checkpoint": null,
            "guest_disk_checksum": "",
            "container_disk_checksum": "",
            "exported_at": "2026-07-26T00:00:00Z"
        });
        let manifest = parse_manifest(&serde_json::to_vec(&json).unwrap()).unwrap();
        assert_eq!(manifest.version, v);
    }
}

#[test]
fn disk_extract_and_verify_rejects_checksum_mismatch_and_missing_disk() {
    use crate::disk::constants::filenames as disk_filenames;
    use crate::litebox::archive::container::build_zstd_tar_archive;
    use crate::litebox::archive::disk::{build_archive, extract_and_verify};

    let dir = tempfile::tempdir().unwrap();
    let temp_root = dir.path().join("tmp");
    std::fs::create_dir_all(&temp_root).unwrap();

    // Tampered disk / wrong checksum
    let disk_file = dir.path().join(disk_filenames::CONTAINER_DISK);
    std::fs::write(&disk_file, b"tampered-disk-bytes").unwrap();
    let bad_checksum_archive = dir.path().join("bad-checksum.boxlite");
    let manifest = ArchiveManifest {
        version: 3,
        box_name: None,
        image: "alpine:latest".into(),
        box_options: None,
        guest_disk_checksum: String::new(),
        container_disk_checksum:
            "sha256:0000000000000000000000000000000000000000000000000000000000000000".into(),
        exported_at: "2026-07-26T00:00:00Z".into(),
    };
    build_archive(&bad_checksum_archive, &manifest, &disk_file, 3).unwrap();
    let err = extract_and_verify(&bad_checksum_archive, &temp_root).unwrap_err();
    assert!(matches!(err, BoxliteError::Storage(_)));
    assert!(err.to_string().contains("checksum mismatch"));

    // Missing disk.qcow2
    let other_file = dir.path().join("other.txt");
    std::fs::write(&other_file, b"not-a-disk").unwrap();
    let missing_disk_archive = dir.path().join("missing-disk.boxlite");
    let manifest_bytes = serde_json::to_vec(&manifest).unwrap();
    build_zstd_tar_archive(
        &missing_disk_archive,
        &manifest_bytes,
        &[(other_file.as_path(), "other.txt")],
        3,
    )
    .unwrap();
    let err = extract_and_verify(&missing_disk_archive, &temp_root).unwrap_err();
    assert!(matches!(err, BoxliteError::Storage(_)));
    assert!(err.to_string().contains("not found"));
}

#[test]
fn disk_extract_and_verify_rejects_full_checkpoints_and_legacy_drafts_before_tempdir() {
    use crate::litebox::archive::disk::extract_and_verify;
    use crate::litebox::archive::full::{FullCheckpointManifest, MemoryCheckpointMetadata};
    use crate::runtime::options::BoxOptions;

    let full_v1 = FullCheckpointManifest {
        format_version: 1,
        box_name: Some("cp".into()),
        image: "alpine:latest".into(),
        box_options: BoxOptions::default(),
        memory_checkpoint: MemoryCheckpointMetadata {
            memory_size_bytes: 64 * 1024 * 1024,
            engine: "libkrun".into(),
            platform: "linux-x86_64-kvm".into(),
            container_id: "container".into(),
            vmstate_checksum: "sparse-sha256:vmstate".into(),
            vmstate_size_bytes: 64 * 1024 * 1024,
            guest_rootfs_checksum: "sha256:guest".into(),
            outbound_disabled: false,
        },
        container_disk_checksum: "sha256:abc".into(),
        exported_at: "2026-07-26T00:00:00Z".into(),
    };
    let full_v1_bytes = full_v1.to_json_bytes().unwrap();

    let cases: Vec<(&str, Vec<u8>)> = vec![
        ("full_v1", full_v1_bytes),
        (
            "full_v2",
            br#"{"format":"full","format_version":2,"image":"alpine:latest"}"#.to_vec(),
        ),
        (
            "legacy_v8_no_mc",
            br#"{"version":8,"image":"alpine:latest"}"#.to_vec(),
        ),
        (
            "legacy_v8_std_mc",
            br#"{"version":8,"image":"alpine:latest","memory_checkpoint":{"memory_size_bytes":1024}}"#.to_vec(),
        ),
        (
            "legacy_v8_3368_8_fields",
            br#"{"version":8,"image":"alpine:latest","memory_checkpoint":{"memory_size_bytes":1024,"engine":"libkrun","platform":"linux-x86_64-kvm","container_id":"container","vmstate_checksum":"sparse-sha256:vmstate","vmstate_size_bytes":1024,"guest_rootfs_checksum":"sha256:guest","outbound_disabled":false}}"#.to_vec(),
        ),
        (
            "legacy_v8_corrupt_mc",
            br#"{"version":8,"image":"alpine:latest","memory_checkpoint":"corrupted"}"#.to_vec(),
        ),
        (
            "v7_non_null_mc",
            br#"{"version":7,"image":"alpine:latest","memory_checkpoint":{"memory_size_bytes":1}}"#.to_vec(),
        ),
    ];

    let dir = tempfile::tempdir().unwrap();
    for (name, bytes) in cases {
        let archive_path = dir.path().join(format!("{name}.boxlite"));
        let temp_root = dir.path().join(format!("must-not-exist-{name}"));

        write_zstd_manifest_with_corrupt_tail(&archive_path, &bytes);
        let err = extract_and_verify(&archive_path, &temp_root).unwrap_err();
        assert!(
            matches!(err, BoxliteError::Unsupported(_)),
            "{name} must return Unsupported, got: {err:?}"
        );
        assert!(
            !temp_root.exists(),
            "{name} must fail before calling tempdir_in"
        );
    }

    // Positive control: a valid v3 manifest passes precheck and reaches the corrupt tar tail.
    let control_archive = dir.path().join("control-v3.boxlite");
    let control_temp_root = dir.path().join("tmp-control");
    std::fs::create_dir_all(&control_temp_root).unwrap();
    write_zstd_manifest_with_corrupt_tail(
        &control_archive,
        br#"{"version":3,"image":"alpine:latest","guest_disk_checksum":"","container_disk_checksum":"","exported_at":"2026-07-26T00:00:00Z"}"#,
    );
    let control_err = extract_and_verify(&control_archive, &control_temp_root).unwrap_err();
    assert!(
        matches!(control_err, BoxliteError::Storage(_))
            && control_err
                .to_string()
                .contains("Failed to read archive member"),
        "positive control must reach corrupt tar tail, got: {control_err:?}"
    );
}

#[test]
fn disk_extract_and_verify_rejects_tagged_disk_v8_and_bare_v9_before_tempdir() {
    use crate::litebox::archive::disk::extract_and_verify;

    let cases = [
        (
            "tagged_disk_8",
            br#"{"format":"disk","format_version":8,"image":"alpine:latest"}"#.as_slice(),
            "8",
        ),
        (
            "bare_v9",
            br#"{"version":9,"image":"alpine:latest"}"#.as_slice(),
            "9",
        ),
    ];

    let dir = tempfile::tempdir().unwrap();
    for (name, bytes, expected_ver) in cases {
        let archive_path = dir.path().join(format!("{name}.boxlite"));
        let temp_root = dir.path().join(format!("must-not-exist-{name}"));

        write_zstd_manifest_with_corrupt_tail(&archive_path, bytes);
        let err = extract_and_verify(&archive_path, &temp_root).unwrap_err();
        assert!(matches!(err, BoxliteError::Storage(_)));
        let msg = err.to_string();
        assert!(msg.contains(expected_ver), "got: {msg}");
        assert!(msg.contains('7'), "expected max supported 7 in: {msg}");
        assert!(!temp_root.exists());
    }
}

#[test]
fn disk_parse_manifest_rejects_tagged_disk_v1_to_v7_and_tagged_disk_memory_checkpoint() {
    for v in 1..=7 {
        let raw = format!(r#"{{"format":"disk","format_version":{v},"image":"alpine:latest"}}"#);
        assert!(
            matches!(
                parse_manifest(raw.as_bytes()),
                Err(BoxliteError::Storage(_))
            ),
            "tagged disk v{v} must be rejected"
        );
    }

    for mc in ["null", r#"{"memory_size_bytes":1}"#] {
        for v in [3, 8] {
            let raw = format!(
                r#"{{"format":"disk","format_version":{v},"memory_checkpoint":{mc},"image":"alpine:latest"}}"#
            );
            assert!(
                matches!(
                    parse_manifest(raw.as_bytes()),
                    Err(BoxliteError::Storage(_))
                ),
                "tagged disk v{v} with memory_checkpoint={mc} must be rejected"
            );
        }
    }
}

#[test]
fn disk_parse_manifest_rejects_duplicate_and_malformed_discriminants() {
    let invalid = [
        r#"{"version":8,"version":3}"#,
        r#"{"format":"full","format":"disk","format_version":1}"#,
        r#"{"format":"disk","format_version":8,"format_version":8}"#,
        r#"{"version":7,"memory_checkpoint":null,"memory_checkpoint":null}"#,
        r#"{"version":3,"format":"disk"}"#,
        r#"{"version":3,"format_version":3}"#,
        r#"{"format":"disk"}"#,
        r#"{"format_version":1}"#,
        r#"{"format":null,"format_version":1}"#,
        r#"{"format":"full","format_version":null}"#,
        r#"{"version":null}"#,
        r#"{"version":0}"#,
        r#"{"version":0,"memory_checkpoint":{}}"#,
        r#"{"format":"disk","format_version":0}"#,
        r#"{"format":"full","format_version":0}"#,
        r#"{"format":"future","format_version":1}"#,
    ];
    for raw in invalid {
        assert!(
            matches!(
                parse_manifest(raw.as_bytes()),
                Err(BoxliteError::Storage(_))
            ),
            "must fail closed for: {raw}"
        );
    }
}

#[test]
fn archive_manifest_serde_deserialize_enforces_disk_only_contract() {
    let base_with = |extra: &str| {
        format!(
            r#"{{{extra},"box_name":null,"image":"alpine:latest","guest_disk_checksum":"","container_disk_checksum":"","exported_at":"2026-07-26T00:00:00Z"}}"#
        )
    };

    // Allowed: v7 without memory_checkpoint or with explicit null memory_checkpoint
    for raw in [
        base_with(r#""version":7"#),
        base_with(r#""version":7,"memory_checkpoint":null"#),
    ] {
        let val: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(
            serde_json::from_str::<ArchiveManifest>(&raw)
                .unwrap()
                .version,
            7
        );
        assert_eq!(
            serde_json::from_slice::<ArchiveManifest>(raw.as_bytes())
                .unwrap()
                .version,
            7
        );
        assert_eq!(
            serde_json::from_value::<ArchiveManifest>(val)
                .unwrap()
                .version,
            7
        );
    }

    // Rejected: non-null memory_checkpoint (8-field object, empty object, string),
    // out-of-range/null version, or any format/format_version key (including null)
    let rejected = [
        base_with(
            r#""version":7,"memory_checkpoint":{"memory_size_bytes":1024,"engine":"libkrun","platform":"linux-x86_64-kvm","container_id":"c","vmstate_checksum":"sparse-sha256:x","vmstate_size_bytes":1024,"guest_rootfs_checksum":"sha256:y","outbound_disabled":false}"#,
        ),
        base_with(r#""version":7,"memory_checkpoint":{}"#),
        base_with(r#""version":7,"memory_checkpoint":"corrupted""#),
        base_with(r#""version":0"#),
        base_with(r#""version":8"#),
        base_with(r#""version":9"#),
        base_with(r#""version":null"#),
        base_with(r#""version":7,"format":"disk""#),
        base_with(r#""version":7,"format":null"#),
        base_with(r#""version":7,"format_version":1"#),
        base_with(r#""version":7,"format_version":null"#),
    ];

    for raw in rejected {
        let val: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert!(
            serde_json::from_str::<ArchiveManifest>(&raw).is_err(),
            "from_str must reject: {raw}"
        );
        assert!(
            serde_json::from_slice::<ArchiveManifest>(raw.as_bytes()).is_err(),
            "from_slice must reject: {raw}"
        );
        assert!(
            serde_json::from_value::<ArchiveManifest>(val).is_err(),
            "from_value must reject: {raw}"
        );
    }
}

#[test]
fn archive_manifest_serde_serialize_enforces_version_range() {
    use crate::litebox::archive::disk::MAX_SUPPORTED_VERSION;

    let make_manifest = |version| ArchiveManifest {
        version,
        box_name: Some("test-box".into()),
        image: "alpine:latest".into(),
        box_options: None,
        guest_disk_checksum: "sha256:guest".into(),
        container_disk_checksum: "sha256:container".into(),
        exported_at: "2026-07-26T00:00:00Z".into(),
    };

    for invalid_version in [0, 8, 9] {
        let manifest = make_manifest(invalid_version);
        for (entry_point, err) in [
            ("to_vec", serde_json::to_vec(&manifest).unwrap_err()),
            ("to_string", serde_json::to_string(&manifest).unwrap_err()),
            ("to_value", serde_json::to_value(&manifest).unwrap_err()),
        ] {
            let msg = err.to_string();
            assert!(
                msg.contains(&format!(
                    "Unsupported disk archive version {invalid_version} (supported: 1..={MAX_SUPPORTED_VERSION})"
                )),
                "{entry_point} for version {invalid_version} returned unexpected error: {msg}"
            );
        }
    }

    for valid_version in 1..=MAX_SUPPORTED_VERSION {
        let manifest = make_manifest(valid_version);

        let vec_bytes = serde_json::to_vec(&manifest).unwrap();
        let from_vec: ArchiveManifest = serde_json::from_slice(&vec_bytes).unwrap();
        assert_eq!(from_vec.version, valid_version);
        assert_eq!(from_vec.box_name, manifest.box_name);
        assert_eq!(from_vec.image, manifest.image);
        assert!(from_vec.box_options.is_none());

        let json_str = serde_json::to_string(&manifest).unwrap();
        assert!(
            !json_str.contains("box_options"),
            "box_options: None must be omitted in to_string output for v{valid_version}: {json_str}"
        );
        let from_str: ArchiveManifest = serde_json::from_str(&json_str).unwrap();
        assert_eq!(from_str.version, valid_version);

        let json_val = serde_json::to_value(&manifest).unwrap();
        assert!(
            !json_val.as_object().unwrap().contains_key("box_options"),
            "box_options: None must be omitted in to_value output for v{valid_version}: {json_val}"
        );
        let from_val: ArchiveManifest = serde_json::from_value(json_val).unwrap();
        assert_eq!(from_val.version, valid_version);
    }
}

fn write_zstd_tar_with_entries(
    archive_path: &std::path::Path,
    leading_dir: Option<&str>,
    manifest_bytes: &[u8],
    trailing_dir: Option<&str>,
) {
    let file = std::fs::File::create(archive_path).unwrap();
    let encoder = zstd::Encoder::new(file, 3).unwrap();
    let mut builder = tar::Builder::new(encoder);

    let append_dir = |builder: &mut tar::Builder<zstd::Encoder<'_, std::fs::File>>, name: &str| {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Directory);
        header.set_mode(0o755);
        header.set_size(0);
        header.set_cksum();
        builder
            .append_data(&mut header, name, std::io::empty())
            .unwrap();
    };

    if let Some(dir_name) = leading_dir {
        append_dir(&mut builder, dir_name);
    }

    let mut manifest_header = tar::Header::new_gnu();
    manifest_header.set_entry_type(tar::EntryType::Regular);
    manifest_header.set_mode(0o644);
    manifest_header.set_size(manifest_bytes.len() as u64);
    manifest_header.set_cksum();
    builder
        .append_data(
            &mut manifest_header,
            crate::litebox::archive::MANIFEST_FILENAME,
            manifest_bytes,
        )
        .unwrap();

    if let Some(dir_name) = trailing_dir {
        append_dir(&mut builder, dir_name);
    }

    let encoder = builder.into_inner().unwrap();
    encoder.finish().unwrap();
}

/// Faithful reproduction of the `v0.16.0`–`v0.16.3` (`#3104`) extraction and
/// manifest validation order (`extract_and_validate` -> `extract_archive_with_manifest`
/// -> `unpack_file_members` -> `carries_file_contents`):
/// 1. Creates a `TempDir` under `temp_root`;
/// 2. Iterates tar members in archive order, rejecting any non-file member with
///    `"Invalid archive: member '...' is {:?}, only files are allowed"`;
/// 3. Unpacks `manifest.json` to disk inside `TempDir`, then immediately reads
///    and deserializes it with `LegacyV016Manifest` (requiring `version: u32`)
///    before advancing to trailing members.
fn legacy_v016_extract_and_validate(
    archive_path: &std::path::Path,
    temp_root: &std::path::Path,
) -> Result<(), BoxliteError> {
    use crate::litebox::archive::MANIFEST_FILENAME;
    use std::path::{Component, Path};

    #[derive(Debug, serde::Deserialize)]
    #[allow(dead_code)]
    struct LegacyV016Manifest {
        version: u32,
        image: String,
    }

    let temp_dir = tempfile::tempdir_in(temp_root)
        .map_err(|e| BoxliteError::Storage(format!("Failed to create temp directory: {e}")))?;

    let file = std::fs::File::open(archive_path).map_err(|e| {
        BoxliteError::Storage(format!(
            "Failed to open archive {}: {e}",
            archive_path.display()
        ))
    })?;
    let decoder = zstd::Decoder::new(file)
        .map_err(|e| BoxliteError::Storage(format!("Failed to create zstd decoder: {e}")))?;
    let mut archive = tar::Archive::new(decoder);
    let entries = archive
        .entries()
        .map_err(|e| BoxliteError::Storage(format!("Failed to read archive: {e}")))?;

    for entry in entries {
        let mut entry = entry
            .map_err(|e| BoxliteError::Storage(format!("Failed to read archive member: {e}")))?;
        let entry_type = entry.header().entry_type();
        if !matches!(
            entry_type,
            tar::EntryType::Regular | tar::EntryType::Continuous | tar::EntryType::GNUSparse
        ) {
            let name = entry
                .path()
                .map(|path| path.display().to_string())
                .unwrap_or_else(|_| "<unreadable>".to_string());
            return Err(BoxliteError::Storage(format!(
                "Invalid archive: member '{name}' is {entry_type:?}, only files are allowed"
            )));
        }

        let unpacked = entry
            .unpack_in(temp_dir.path())
            .map_err(|e| BoxliteError::Storage(format!("Failed to extract archive: {e}")))?;
        if unpacked
            && entry
                .path()?
                .components()
                .filter(|part| matches!(part, Component::Normal(_)))
                .eq(Path::new(MANIFEST_FILENAME).components())
        {
            let manifest_path = temp_dir.path().join(MANIFEST_FILENAME);
            let manifest_bytes = std::fs::read(&manifest_path)
                .map_err(|e| BoxliteError::Storage(format!("Failed to read manifest: {e}")))?;
            serde_json::from_slice::<LegacyV016Manifest>(&manifest_bytes)
                .map_err(|e| BoxliteError::Storage(format!("Invalid manifest: {e}")))?;
            return Ok(());
        }
    }

    Err(BoxliteError::Storage(format!(
        "Invalid archive: {MANIFEST_FILENAME} not found"
    )))
}

#[test]
fn pre_3453_archive_manifest_fails_closed_on_full_and_tagged_disk() {
    use crate::litebox::archive::disk::extract_and_verify;
    use crate::litebox::archive::full::{FullCheckpointManifest, MemoryCheckpointMetadata};
    use crate::runtime::options::BoxOptions;

    // Importer version boundaries for `full/1` and `"format": "disk"` (`>= 8`):
    // - `<= v0.15.0`: extracts the full payload before reading `manifest.json`; fails
    //   closed on missing `version` after extraction.
    // - `v0.16.0`–`v0.16.3` (#3104; `v0.16.3` tag = `73c5adc195`): creates `TempDir`
    //   and extracts leading `manifest.json`, then fails immediately on missing
    //   `version` without extracting trailing members.
    // - Post-`v0.16.3` `main` (starting at commit `cef3f950a` / `#3368`, until a
    //   release tag includes it): preflights leading `manifest.json` in memory
    //   before creating `TempDir` or touching payload (`full/1` -> `Unsupported`,
    //   `tagged_disk_v8` -> `Storage`).
    let full = FullCheckpointManifest {
        format_version: 1,
        box_name: None,
        image: "alpine:latest".into(),
        box_options: BoxOptions::default(),
        memory_checkpoint: MemoryCheckpointMetadata {
            memory_size_bytes: 1024,
            engine: "libkrun".into(),
            platform: "linux-x86_64-kvm".into(),
            container_id: "container".into(),
            vmstate_checksum: "sparse-sha256:vmstate".into(),
            vmstate_size_bytes: 1024,
            guest_rootfs_checksum: "sha256:guest".into(),
            outbound_disabled: false,
        },
        container_disk_checksum: String::new(),
        exported_at: "2026-07-26T00:00:00Z".into(),
    };
    let full_bytes = full.to_json_bytes().unwrap();
    let tagged_disk_v8 = br#"{"format":"disk","format_version":8,"image":"alpine:latest","guest_disk_checksum":"","container_disk_checksum":"","exported_at":"2026-07-26T00:00:00Z"}"#;

    // JSON-level rejection on ArchiveManifest
    for (name, bytes) in [
        ("full_v1", full_bytes.as_slice()),
        ("tagged_disk_v8", tagged_disk_v8.as_slice()),
    ] {
        let err = serde_json::from_slice::<ArchiveManifest>(bytes).unwrap_err();
        assert!(
            err.to_string().contains("missing field `version`"),
            "{name} JSON deserialize error: {err}"
        );
    }

    // Two-tier early-rejection verification:
    // 1. `v0.16.0`–`v0.16.3` (`#3104`) model under a real writable `temp_root`:
    //    - Leading `manifest.json` + trailing `trailing_dir/`: writes `manifest.json`
    //      into `TempDir` and fails immediately on `missing field \`version\``
    //      without touching `trailing_dir/` (no `"only files are allowed"` error),
    //      then cleans up `TempDir` on drop.
    //    - Leading `leading_dir/` + trailing `manifest.json`: fails on the leading
    //      directory member (`"only files are allowed"` / `Directory`) before
    //      reaching `manifest.json` (no `missing field \`version\`` error), then
    //      cleans up `TempDir` on drop.
    // 2. Post-`v0.16.3` `main` (`cef3f950a` / `#3368` onward) `disk::extract_and_verify`:
    //    rejects `full/1` with `Unsupported` and `tagged_disk_v8` with `Storage`,
    //    without creating `TempDir` or touching the corrupt payload tail.
    let dir = tempfile::tempdir().unwrap();
    for (name, bytes) in [
        ("full_v1", full_bytes.as_slice()),
        ("tagged_disk_v8", tagged_disk_v8.as_slice()),
    ] {
        let legacy_temp_root = dir.path().join(format!("legacy-v016-tmp-{name}"));
        std::fs::create_dir_all(&legacy_temp_root).unwrap();

        // Control group 1: leading manifest.json + trailing EntryType::Directory
        let leading_manifest_archive = dir
            .path()
            .join(format!("legacy-leading-manifest-{name}.boxlite"));
        write_zstd_tar_with_entries(
            &leading_manifest_archive,
            None,
            bytes,
            Some("trailing_dir/"),
        );
        let err = legacy_v016_extract_and_validate(&leading_manifest_archive, &legacy_temp_root)
            .unwrap_err();
        let err_msg = err.to_string();
        assert!(
            err_msg.contains("missing field `version`"),
            "{name} leading-manifest archive must fail on missing version, got: {err_msg}"
        );
        assert!(
            !err_msg.contains("only files are allowed"),
            "{name} leading-manifest archive must not reach trailing directory check: {err_msg}"
        );
        assert!(
            std::fs::read_dir(&legacy_temp_root)
                .unwrap()
                .next()
                .is_none(),
            "{name} TempDir must be cleaned up after leading-manifest failure"
        );

        // Control group 2: leading EntryType::Directory + trailing manifest.json
        let leading_dir_archive = dir
            .path()
            .join(format!("legacy-leading-dir-{name}.boxlite"));
        write_zstd_tar_with_entries(&leading_dir_archive, Some("leading_dir/"), bytes, None);
        let dir_err =
            legacy_v016_extract_and_validate(&leading_dir_archive, &legacy_temp_root).unwrap_err();
        let dir_err_msg = dir_err.to_string();
        assert!(
            dir_err_msg.contains("only files are allowed") && dir_err_msg.contains("Directory"),
            "{name} leading-directory archive must fail on directory member first, got: {dir_err_msg}"
        );
        assert!(
            !dir_err_msg.contains("missing field `version`"),
            "{name} leading-directory archive must not reach manifest parse: {dir_err_msg}"
        );
        assert!(
            std::fs::read_dir(&legacy_temp_root)
                .unwrap()
                .next()
                .is_none(),
            "{name} TempDir must be cleaned up after leading-directory failure"
        );

        // Post-v0.16.3 main (cef3f950a / #3368 onward): in-memory preflight before TempDir
        let corrupt_tail_archive = dir
            .path()
            .join(format!("current-corrupt-tail-{name}.boxlite"));
        write_zstd_manifest_with_corrupt_tail(&corrupt_tail_archive, bytes);
        let current_temp_root = dir.path().join(format!("must-not-exist-current-{name}"));
        let current_err =
            extract_and_verify(&corrupt_tail_archive, &current_temp_root).unwrap_err();
        if name == "full_v1" {
            assert!(
                matches!(current_err, BoxliteError::Unsupported(_)),
                "current extract_and_verify must return Unsupported for {name}, got: {current_err:?}"
            );
        } else {
            assert!(
                matches!(current_err, BoxliteError::Storage(_)),
                "current extract_and_verify must return Storage for {name}, got: {current_err:?}"
            );
        }
        assert!(
            !current_temp_root.exists(),
            "{name} current preflight must reject before creating temp_root"
        );
    }
}
