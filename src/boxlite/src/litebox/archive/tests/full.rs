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

    let decoded = FullCheckpointManifest::from_json_slice(&bytes).unwrap();
    assert_eq!(
        decoded.format_version,
        FullCheckpointManifest::FORMAT_VERSION
    );
    assert_eq!(decoded.memory_checkpoint, manifest.memory_checkpoint);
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
            memory_checkpoint: MemoryCheckpointMetadata { memory_size_bytes },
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
        r#"{"version":8,"image":"alpine:latest","memory_checkpoint":{"memory_size_bytes":1024,"snapshot_format":"krun","vmm":"libkrun","f3":1,"f4":2,"f5":3,"f6":4,"f7":5}}"#,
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
            r#"{{{extra},"box_name":null,"image":"alpine:latest","box_options":{{}},"memory_checkpoint":{{"memory_size_bytes":64}},"container_disk_checksum":"","exported_at":"2026-07-26T00:00:00Z"}}"#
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
fn full_checkpoint_manifest_to_json_bytes_rejects_invalid_format_version() {
    for bad_version in [0, 2] {
        let manifest = FullCheckpointManifest {
            format_version: bad_version,
            box_name: None,
            image: "alpine:latest".into(),
            box_options: BoxOptions::default(),
            memory_checkpoint: MemoryCheckpointMetadata {
                memory_size_bytes: 64,
            },
            container_disk_checksum: String::new(),
            exported_at: "2026-07-26T00:00:00Z".into(),
        };
        let err = manifest.to_json_bytes().unwrap_err();
        assert!(
            matches!(err, BoxliteError::Storage(_)),
            "to_json_bytes must reject format_version={bad_version}, got: {err:?}"
        );
    }
}

#[test]
fn manifest_precheck_rejects_invalid_utf8_in_ignored_field() {
    let mut raw = br#"{"format":"full","format_version":1,"ignored":""#.to_vec();
    raw.push(0xFF);
    raw.extend_from_slice(
        br#"","box_name":null,"image":"alpine:latest","box_options":{},"memory_checkpoint":{"memory_size_bytes":64},"container_disk_checksum":"","exported_at":"2026-07-26T00:00:00Z"}"#,
    );
    let err = FullCheckpointManifest::from_json_slice(&raw).unwrap_err();
    assert!(
        matches!(err, BoxliteError::Storage(_)),
        "invalid UTF-8 in ignored field must be rejected with Storage, got: {err:?}"
    );
    assert!(err.to_string().contains("UTF-8"), "got: {err}");
}
