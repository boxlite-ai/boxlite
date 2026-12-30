use boxlite_shared::errors::BoxliteError;

use crate::litebox::archive::full::{FullCheckpointManifest, MemoryCheckpointMetadata};
use crate::runtime::options::BoxOptions;

#[test]
fn full_checkpoint_manifest_round_trips_and_omits_disk_fields() {
    let manifest = FullCheckpointManifest {
        format_version: FullCheckpointManifest::FORMAT_VERSION,
        box_name: Some("cp-box".into()),
        image: "alpine:latest".into(),
        box_options: BoxOptions::default(),
        memory_checkpoint: MemoryCheckpointMetadata {
            memory_size_bytes: 512 * 1024 * 1024,
            engine: "native".into(),
            platform: "linux-x86_64-kvm".into(),
            container_id: "a".repeat(64),
            state_checksum: "sha256:state".into(),
            state_size_bytes: 4096,
            memory_checksum: "sparse-sha256:memory".into(),
            guest_rootfs_checksum: Some("sha256:guest".into()),
            outbound_disabled: true,
            cpu_model: Some("Intel(R) Xeon(R) Platinum 8375C CPU @ 2.90GHz".into()),
            cpu_fingerprint: Some("v1:x86_64:GenuineIntel:f6m106s6:3ab310024e7909bf".into()),
        },
        container_disk_checksum: "sha256:deadbeef".into(),
        exported_at: "2026-07-26T00:00:00Z".into(),
    };

    let bytes = manifest.to_json_bytes().unwrap();
    let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(value["format"], "full");
    assert_eq!(value["format_version"], 1);
    assert!(value.get("version").is_none());
    assert!(value.get("guest_disk_checksum").is_none());
    assert_eq!(
        value["memory_checkpoint"]["cpu_model"],
        "Intel(R) Xeon(R) Platinum 8375C CPU @ 2.90GHz"
    );
    assert_eq!(
        value["memory_checkpoint"]["cpu_fingerprint"],
        "v1:x86_64:GenuineIntel:f6m106s6:3ab310024e7909bf"
    );

    let decoded = FullCheckpointManifest::from_json_slice(&bytes).unwrap();
    assert_eq!(
        decoded.format_version,
        FullCheckpointManifest::FORMAT_VERSION
    );
    assert_eq!(decoded.memory_checkpoint, manifest.memory_checkpoint);
    assert!(value["box_options"].get("deny_net").is_none());
    for deny in [
        serde_json::json!([]),
        serde_json::json!(["example.org:443"]),
    ] {
        let mut extended = value.clone();
        extended["box_options"]["deny_net"] = deny.clone();
        let bytes = serde_json::to_vec(&extended).unwrap();
        let decoded = FullCheckpointManifest::from_json_slice(&bytes).unwrap();
        let saved: serde_json::Value =
            serde_json::from_slice(&decoded.to_json_bytes().unwrap()).unwrap();
        assert_eq!(saved["box_options"]["deny_net"], deny);
        assert_eq!(saved["format_version"], 1);
        assert_eq!(decoded.memory_checkpoint, manifest.memory_checkpoint);
    }
    let mut invalid = value;
    for rules in [
        serde_json::Value::Null,
        serde_json::json!(["invalid:70000"]),
    ] {
        invalid["box_options"]["deny_net"] = rules;
        assert!(
            FullCheckpointManifest::from_json_slice(&serde_json::to_vec(&invalid).unwrap())
                .is_err()
        );
    }
}

#[test]
fn full_checkpoint_manifest_rejects_disk_and_legacy_drafts() {
    for bad in [
        br#"{"version":7,"image":"alpine:latest","guest_disk_checksum":"","container_disk_checksum":"","exported_at":"2026-07-26T00:00:00Z"}"#.as_slice(),
        br#"{"version":8,"image":"alpine:latest","memory_checkpoint":{"memory_size_bytes":1},"guest_disk_checksum":"","container_disk_checksum":"","exported_at":"2026-07-26T00:00:00Z"}"#,
        br#"{"format":"disk","format_version":8,"image":"alpine:latest","box_options":{},"memory_checkpoint":{"memory_size_bytes":1},"container_disk_checksum":"","exported_at":"2026-07-26T00:00:00Z"}"#,
        br#"{"format":"full","format_version":2,"image":"alpine:latest","box_options":{},"memory_checkpoint":{"memory_size_bytes":1},"container_disk_checksum":"","exported_at":"2026-07-26T00:00:00Z"}"#,
        br#"{"format":"full","format_version":0,"image":"alpine:latest","box_options":{},"memory_checkpoint":{"memory_size_bytes":1},"container_disk_checksum":"","exported_at":"2026-07-26T00:00:00Z"}"#,
    ] {
        assert!(matches!(
            FullCheckpointManifest::from_json_slice(bad),
            Err(BoxliteError::Storage(_))
        ));
    }
}

#[test]
fn full_checkpoint_manifest_wire_format_and_memory_size_bounds() {
    for memory_size_bytes in [0u64, i64::MAX as u64] {
        let manifest = FullCheckpointManifest {
            format_version: FullCheckpointManifest::FORMAT_VERSION,
            box_name: Some("cp-bounds".into()),
            image: "alpine:latest".into(),
            box_options: BoxOptions::default(),
            memory_checkpoint: MemoryCheckpointMetadata {
                memory_size_bytes,
                engine: "native".into(),
                platform: "linux-x86_64-kvm".into(),
                container_id: "container".into(),
                state_checksum: "sha256:state".into(),
                state_size_bytes: 1024,
                memory_checksum: "sparse-sha256:memory".into(),
                guest_rootfs_checksum: Some("sha256:guest".into()),
                outbound_disabled: false,
                cpu_model: None,
                cpu_fingerprint: None,
            },
            container_disk_checksum: "sha256:cafe".into(),
            exported_at: "2026-07-26T00:00:00Z".into(),
        };

        let bytes = manifest.to_json_bytes().unwrap();
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["format"], "full");
        assert_eq!(value["format_version"], 1);
        assert_eq!(
            value["memory_checkpoint"]["memory_size_bytes"],
            memory_size_bytes
        );
        assert!(value.get("version").is_none());
        assert!(value.get("guest_disk_checksum").is_none());

        let decoded = FullCheckpointManifest::from_json_slice(&bytes).unwrap();
        assert_eq!(decoded.format_version, 1);
        assert_eq!(
            decoded.memory_checkpoint.memory_size_bytes,
            memory_size_bytes
        );
    }
}

#[test]
fn full_checkpoint_manifest_rejects_disk_v1_to_v7_and_legacy_drafts() {
    for v in 1..=7 {
        let legacy = format!(
            r#"{{"version":{v},"image":"alpine:latest","guest_disk_checksum":"","container_disk_checksum":"","exported_at":"2026-07-26T00:00:00Z"}}"#
        );
        assert!(
            matches!(
                FullCheckpointManifest::from_json_slice(legacy.as_bytes()),
                Err(BoxliteError::Storage(_))
            ),
            "v{v} disk manifest must be rejected"
        );
    }

    let extra_rejects = [
        r#"{"version":8,"image":"alpine:latest"}"#,
        r#"{"version":8,"image":"alpine:latest","memory_checkpoint":{"memory_size_bytes":1024}}"#,
        r#"{"version":8,"image":"alpine:latest","memory_checkpoint":{"memory_size_bytes":1024,"engine":"native","platform":"linux-x86_64-kvm","container_id":"container","state_checksum":"sha256:state","state_size_bytes":256,"memory_checksum":"sparse-sha256:memory","guest_rootfs_checksum":"sha256:guest","outbound_disabled":false}}"#,
        r#"{"version":8,"image":"alpine:latest","memory_checkpoint":"corrupted"}"#,
        r#"{"version":7,"image":"alpine:latest","memory_checkpoint":{"memory_size_bytes":1}}"#,
        r#"{"format":"disk","format_version":8,"image":"alpine:latest"}"#,
        r#"{"format":"disk","format_version":8,"memory_checkpoint":null,"image":"alpine:latest"}"#,
        r#"{"format":"full","format_version":2,"image":"alpine:latest","box_options":{},"memory_checkpoint":{"memory_size_bytes":1},"container_disk_checksum":"","exported_at":"2026-07-26T00:00:00Z"}"#,
    ];
    for raw in extra_rejects {
        assert!(
            matches!(
                FullCheckpointManifest::from_json_slice(raw.as_bytes()),
                Err(BoxliteError::Storage(_))
            ),
            "must reject: {raw}"
        );
    }
}

#[test]
fn full_checkpoint_manifest_rejects_duplicate_and_malformed_discriminants() {
    let invalid = [
        r#"{"version":8,"version":3}"#,
        r#"{"format":"full","format":"disk","format_version":1}"#,
        r#"{"format":"disk","format_version":8,"format_version":8}"#,
        r#"{"format":"full","format_version":1,"memory_checkpoint":{"memory_size_bytes":0},"memory_checkpoint":{"memory_size_bytes":1},"image":"alpine:latest","box_options":{},"container_disk_checksum":"","exported_at":"2026-07-26T00:00:00Z"}"#,
        r#"{"version":3,"format":"full"}"#,
        r#"{"version":3,"format_version":1}"#,
        r#"{"format":"full"}"#,
        r#"{"format_version":1}"#,
        r#"{"format":null,"format_version":1}"#,
        r#"{"format":"full","format_version":null}"#,
        r#"{"version":null}"#,
        r#"{"version":0}"#,
        r#"{"version":0,"memory_checkpoint":{}}"#,
        r#"{"format":"full","format_version":0}"#,
        r#"{"format":"future","format_version":1}"#,
        r#"{"version":9,"image":"alpine:latest"}"#,
    ];
    for raw in invalid {
        assert!(
            matches!(
                FullCheckpointManifest::from_json_slice(raw.as_bytes()),
                Err(BoxliteError::Storage(_))
            ),
            "must fail closed for: {raw}"
        );
    }
}

#[test]
fn full_checkpoint_manifest_serde_rejects_version_null_zero_and_non_full_format() {
    let base = |extra: &str| {
        format!(
            r#"{{{extra},"box_name":null,"image":"alpine:latest","box_options":{{}},"memory_checkpoint":{{"memory_size_bytes":64,"engine":"native","platform":"linux-x86_64-kvm","container_id":"container","state_checksum":"sha256:state","state_size_bytes":16,"memory_checksum":"sparse-sha256:memory","guest_rootfs_checksum":"sha256:guest"}},"container_disk_checksum":"","exported_at":"2026-07-26T00:00:00Z"}}"#
        )
    };

    for raw in [
        base(r#""format":"full","format_version":1,"version":null"#),
        base(r#""format":"full","format_version":0"#),
        base(r#""format":"full","format_version":2"#),
        base(r#""format":"disk","format_version":1"#),
    ] {
        assert!(
            serde_json::from_str::<FullCheckpointManifest>(&raw).is_err(),
            "direct serde Deserialize must reject: {raw}"
        );
        assert!(
            serde_json::from_slice::<FullCheckpointManifest>(raw.as_bytes()).is_err(),
            "direct serde Deserialize from_slice must reject: {raw}"
        );
    }
}

#[test]
fn full_checkpoint_manifest_serialize_validates_format_version() {
    use crate::litebox::archive::full::MAX_SUPPORTED_FULL_VERSION;

    let make_manifest = |format_version: u32| FullCheckpointManifest {
        format_version,
        box_name: None,
        image: "alpine:latest".into(),
        box_options: BoxOptions::default(),
        memory_checkpoint: MemoryCheckpointMetadata {
            memory_size_bytes: 64,
            engine: "native".into(),
            platform: "linux-x86_64-kvm".into(),
            container_id: "container".into(),
            state_checksum: "sha256:state".into(),
            state_size_bytes: 16,
            memory_checksum: "sparse-sha256:memory".into(),
            guest_rootfs_checksum: Some("sha256:guest".into()),
            outbound_disabled: false,
            cpu_model: None,
            cpu_fingerprint: None,
        },
        container_disk_checksum: String::new(),
        exported_at: "2026-07-26T00:00:00Z".into(),
    };

    for bad_version in [0, MAX_SUPPORTED_FULL_VERSION + 1] {
        let manifest = make_manifest(bad_version);
        assert!(
            serde_json::to_vec(&manifest).is_err(),
            "serde_json::to_vec must reject format_version={bad_version}"
        );
        assert!(
            serde_json::to_string(&manifest).is_err(),
            "serde_json::to_string must reject format_version={bad_version}"
        );
        assert!(
            serde_json::to_value(&manifest).is_err(),
            "serde_json::to_value must reject format_version={bad_version}"
        );
        let err = manifest.to_json_bytes().unwrap_err();
        assert!(
            matches!(err, BoxliteError::Storage(_)),
            "to_json_bytes must reject format_version={bad_version}, got: {err:?}"
        );
    }

    let valid = make_manifest(FullCheckpointManifest::FORMAT_VERSION);
    let vec_bytes = serde_json::to_vec(&valid).unwrap();
    let json_str = serde_json::to_string(&valid).unwrap();
    let val = serde_json::to_value(&valid).unwrap();
    let pretty_bytes = valid.to_json_bytes().unwrap();

    for decoded in [
        FullCheckpointManifest::from_json_slice(&vec_bytes).unwrap(),
        FullCheckpointManifest::from_json_slice(json_str.as_bytes()).unwrap(),
        serde_json::from_value::<FullCheckpointManifest>(val).unwrap(),
        FullCheckpointManifest::from_json_slice(&pretty_bytes).unwrap(),
    ] {
        assert_eq!(decoded.format_version, 1);
        assert_eq!(decoded.memory_checkpoint, valid.memory_checkpoint);
    }
}

#[test]
fn manifest_precheck_rejects_invalid_utf8_in_ignored_field() {
    let mut raw = br#"{"format":"full","format_version":1,"ignored":""#.to_vec();
    raw.push(0xFF);
    raw.extend_from_slice(
        br#"","box_name":null,"image":"alpine:latest","box_options":{},"memory_checkpoint":{"memory_size_bytes":64,"engine":"native","platform":"linux-x86_64-kvm","container_id":"container","state_checksum":"sha256:state","state_size_bytes":16,"memory_checksum":"sparse-sha256:memory","guest_rootfs_checksum":"sha256:guest"},"container_disk_checksum":"","exported_at":"2026-07-26T00:00:00Z"}"#,
    );
    let err = FullCheckpointManifest::from_json_slice(&raw).unwrap_err();
    assert!(
        matches!(err, BoxliteError::Storage(_)),
        "invalid UTF-8 in ignored field must be rejected with Storage, got: {err:?}"
    );
    assert!(err.to_string().contains("UTF-8"), "got: {err}");
}

#[test]
fn build_full_archive_prechecks_manifest_and_roundtrips_payload() {
    use crate::disk::constants::filenames as disk_filenames;
    use crate::litebox::archive::MANIFEST_FILENAME;
    use crate::litebox::archive::container::extract_with_manifest_precheck;
    use crate::litebox::archive::full::{
        GUEST_ROOTFS_FILENAME, MEMORY_FILENAME, STATE_FILENAME, build_full_archive,
    };

    let dir = tempfile::tempdir().unwrap();
    let archive_path = dir.path().join("full.boxlite");
    let temp_root = dir.path().join("extract-root");
    std::fs::create_dir_all(&temp_root).unwrap();

    let container_path = dir.path().join("container.qcow2");
    let state_path = dir.path().join(STATE_FILENAME);
    let memory_path = dir.path().join(MEMORY_FILENAME);
    let guest_rootfs_path = dir.path().join(GUEST_ROOTFS_FILENAME);
    std::fs::write(&container_path, b"disk-bytes").unwrap();
    std::fs::write(&state_path, b"state-bytes").unwrap();
    std::fs::write(&memory_path, b"memory-bytes").unwrap();
    std::fs::write(&guest_rootfs_path, b"guest-rootfs-bytes").unwrap();

    for outbound_disabled in [false, true] {
        let manifest = FullCheckpointManifest {
            format_version: FullCheckpointManifest::FORMAT_VERSION,
            box_name: Some("full-cp".into()),
            image: "alpine:latest".into(),
            box_options: BoxOptions::default(),
            memory_checkpoint: MemoryCheckpointMetadata {
                memory_size_bytes: 12,
                engine: "native".into(),
                platform: "linux-x86_64-kvm".into(),
                container_id: "container".into(),
                state_checksum: "sha256:state".into(),
                state_size_bytes: 11,
                memory_checksum: "sparse-sha256:memory".into(),
                guest_rootfs_checksum: Some("sha256:guest".into()),
                outbound_disabled,
                cpu_model: None,
                cpu_fingerprint: None,
            },
            container_disk_checksum: "sha256:disk".into(),
            exported_at: "2026-11-25T00:00:00Z".into(),
        };

        build_full_archive(
            &archive_path,
            &manifest,
            &container_path,
            &state_path,
            &memory_path,
            Some(&guest_rootfs_path),
            3,
        )
        .unwrap();

        let member_names = {
            let file = std::fs::File::open(&archive_path).unwrap();
            let decoder = zstd::stream::read::Decoder::new(file).unwrap();
            let mut tar = tar::Archive::new(decoder);
            tar.entries()
                .unwrap()
                .map(|entry| entry.unwrap().path().unwrap().display().to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            member_names,
            vec![
                MANIFEST_FILENAME,
                disk_filenames::CONTAINER_DISK,
                STATE_FILENAME,
                MEMORY_FILENAME,
                GUEST_ROOTFS_FILENAME,
            ]
        );

        let rejected = extract_with_manifest_precheck(&archive_path, &temp_root, |bytes| {
            let parsed = FullCheckpointManifest::from_json_slice(bytes)?;
            assert_eq!(parsed.format_version, 1);
            assert_eq!(parsed.memory_checkpoint.state_size_bytes, 11);
            assert_eq!(parsed.memory_checkpoint.memory_size_bytes, 12);
            assert_eq!(std::fs::read_dir(&temp_root).unwrap().count(), 0);
            Err::<(), _>(BoxliteError::Storage("rejected checkpoint".into()))
        });
        assert!(matches!(
            rejected,
            Err(BoxliteError::Storage(ref msg)) if msg == "rejected checkpoint"
        ));
        assert_eq!(std::fs::read_dir(&temp_root).unwrap().count(), 0);

        let (decoded, extracted) =
            extract_with_manifest_precheck(&archive_path, &temp_root, |bytes| {
                let raw: serde_json::Value = serde_json::from_slice(bytes).unwrap();
                assert_eq!(raw["format"], "full");
                assert_eq!(raw["format_version"], 1);
                assert!(raw.get("version").is_none());
                if outbound_disabled {
                    assert_eq!(raw["memory_checkpoint"]["outbound_disabled"], true);
                } else {
                    assert!(raw["memory_checkpoint"].get("outbound_disabled").is_none());
                }
                FullCheckpointManifest::from_json_slice(bytes)
            })
            .unwrap();
        assert_eq!(decoded.memory_checkpoint, manifest.memory_checkpoint);
        let extract_dir = extracted.path();
        assert_eq!(
            std::fs::read(extract_dir.join(disk_filenames::CONTAINER_DISK)).unwrap(),
            b"disk-bytes"
        );
        assert_eq!(
            std::fs::read(extract_dir.join(STATE_FILENAME)).unwrap(),
            b"state-bytes"
        );
        assert_eq!(
            std::fs::read(extract_dir.join(MEMORY_FILENAME)).unwrap(),
            b"memory-bytes"
        );
        assert_eq!(
            std::fs::read(extract_dir.join(GUEST_ROOTFS_FILENAME)).unwrap(),
            b"guest-rootfs-bytes"
        );
        assert!(!extract_dir.join(MANIFEST_FILENAME).exists());
    }
}

#[test]
fn build_full_archive_rejects_oversized_manifest_without_creating_output() {
    use crate::litebox::archive::MAX_MANIFEST_BYTES;
    use crate::litebox::archive::full::{
        GUEST_ROOTFS_FILENAME, MEMORY_FILENAME, STATE_FILENAME, build_full_archive,
    };

    let dir = tempfile::tempdir().unwrap();
    let output_path = dir.path().join("oversized-full.boxlite");
    let container_path = dir.path().join("container.qcow2");
    let state_path = dir.path().join(STATE_FILENAME);
    let memory_path = dir.path().join(MEMORY_FILENAME);
    let guest_rootfs_path = dir.path().join(GUEST_ROOTFS_FILENAME);
    std::fs::write(&container_path, b"disk").unwrap();
    std::fs::write(&state_path, b"state").unwrap();
    std::fs::write(&memory_path, b"memory").unwrap();
    std::fs::write(&guest_rootfs_path, b"rootfs").unwrap();

    let manifest = FullCheckpointManifest {
        format_version: FullCheckpointManifest::FORMAT_VERSION,
        box_name: Some("x".repeat(MAX_MANIFEST_BYTES + 1)),
        image: "alpine:latest".into(),
        box_options: BoxOptions::default(),
        memory_checkpoint: MemoryCheckpointMetadata {
            memory_size_bytes: 6,
            engine: "native".into(),
            platform: "linux-x86_64-kvm".into(),
            container_id: "container".into(),
            state_checksum: "sha256:state".into(),
            state_size_bytes: 5,
            memory_checksum: "sparse-sha256:memory".into(),
            guest_rootfs_checksum: Some("sha256:guest".into()),
            outbound_disabled: false,
            cpu_model: None,
            cpu_fingerprint: None,
        },
        container_disk_checksum: "sha256:disk".into(),
        exported_at: "2026-11-25T00:00:00Z".into(),
    };

    let err = build_full_archive(
        &output_path,
        &manifest,
        &container_path,
        &state_path,
        &memory_path,
        Some(&guest_rootfs_path),
        1,
    )
    .expect_err("oversized full manifest must fail before creating output");
    assert!(matches!(err, BoxliteError::Storage(ref msg) if msg.contains("exceeds")));
    assert!(!output_path.exists());
}

#[test]
fn full_checkpoint_manifest_omits_none_cpu_fields_and_accepts_legacy_json() {
    let manifest = FullCheckpointManifest {
        format_version: FullCheckpointManifest::FORMAT_VERSION,
        box_name: None,
        image: "alpine:latest".into(),
        box_options: BoxOptions::default(),
        memory_checkpoint: MemoryCheckpointMetadata {
            memory_size_bytes: 64,
            engine: "native".into(),
            platform: "linux-x86_64-kvm".into(),
            container_id: "container".into(),
            state_checksum: "sha256:state".into(),
            state_size_bytes: 16,
            memory_checksum: "sparse-sha256:memory".into(),
            guest_rootfs_checksum: Some("sha256:guest".into()),
            outbound_disabled: false,
            cpu_model: None,
            cpu_fingerprint: None,
        },
        container_disk_checksum: "sha256:disk".into(),
        exported_at: "2026-12-23T00:00:00Z".into(),
    };

    let bytes = manifest.to_json_bytes().unwrap();
    let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert!(value["memory_checkpoint"].get("cpu_model").is_none());
    assert!(value["memory_checkpoint"].get("cpu_fingerprint").is_none());

    let legacy_json = br#"{"format":"full","format_version":1,"box_name":null,"image":"alpine:latest","box_options":{},"memory_checkpoint":{"memory_size_bytes":64,"engine":"native","platform":"linux-x86_64-kvm","container_id":"container","state_checksum":"sha256:state","state_size_bytes":16,"memory_checksum":"sparse-sha256:memory","guest_rootfs_checksum":"sha256:guest"},"container_disk_checksum":"sha256:disk","exported_at":"2026-12-23T00:00:00Z"}"#;
    let decoded = FullCheckpointManifest::from_json_slice(legacy_json).unwrap();
    assert_eq!(decoded.memory_checkpoint.cpu_model, None);
    assert_eq!(decoded.memory_checkpoint.cpu_fingerprint, None);
}
