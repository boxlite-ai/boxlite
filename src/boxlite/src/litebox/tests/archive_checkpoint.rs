use super::*;
use tempfile::tempdir;

#[test]
fn memory_checkpoint_archive_prechecks_manifest_and_roundtrips_payload() {
    let dir = tempdir().unwrap();
    let archive_path = dir.path().join("full.boxlite");
    let extract_dir = dir.path().join("extracted");
    std::fs::create_dir_all(&extract_dir).unwrap();

    let manifest_path = dir.path().join(MANIFEST_FILENAME);
    let container_path = dir.path().join("container.qcow2");
    let checkpoint_dir = dir.path().join("checkpoint");
    std::fs::create_dir(&checkpoint_dir).unwrap();
    let vmstate_path = checkpoint_dir.join(VMSTATE_FILENAME);
    let guest_rootfs_path = checkpoint_dir.join(GUEST_ROOTFS_FILENAME);
    let manifest_json = br#"{
        "version": 8,
        "image": "alpine:latest",
        "guest_disk_checksum": "",
        "container_disk_checksum": "sha256:disk",
        "exported_at": "2026-11-25T00:00:00Z",
        "memory_checkpoint": {
            "memory_size_bytes": 13,
            "engine": "libkrun",
            "platform": "linux-x86_64-kvm",
            "container_id": "container",
            "vmstate_checksum": "sparse-sha256:vmstate",
            "vmstate_size_bytes": 13,
            "guest_rootfs_checksum": "sha256:guest"
        }
    }"#;
    std::fs::write(&manifest_path, manifest_json).unwrap();
    std::fs::write(&container_path, b"disk-bytes").unwrap();
    std::fs::write(&vmstate_path, b"vmstate-bytes").unwrap();
    std::fs::write(&guest_rootfs_path, b"guest-rootfs-bytes").unwrap();

    build_zstd_tar_archive_with_memory(
        &archive_path,
        &manifest_path,
        &container_path,
        &vmstate_path,
        &guest_rootfs_path,
        3,
    )
    .unwrap();
    let rejected = extract_archive_with_manifest(&archive_path, &extract_dir, |manifest, _| {
        assert_eq!(manifest.version, MEMORY_CHECKPOINT_ARCHIVE_VERSION);
        assert_eq!(
            manifest
                .memory_checkpoint
                .as_ref()
                .unwrap()
                .vmstate_size_bytes,
            13
        );
        assert_eq!(std::fs::read_dir(&extract_dir).unwrap().count(), 0);
        Err(BoxliteError::Storage("rejected checkpoint".into()))
    });
    assert!(matches!(rejected, Err(BoxliteError::Storage(msg)) if msg == "rejected checkpoint"));
    assert_eq!(std::fs::read_dir(&extract_dir).unwrap().count(), 0);

    let (manifest, extracted) =
        extract_archive_with_manifest(&archive_path, &extract_dir, |_, _| Ok(())).unwrap();
    assert_eq!(manifest.version, MEMORY_CHECKPOINT_ARCHIVE_VERSION);
    let extract_dir = extracted.path();
    assert!(!extract_dir.join(MANIFEST_FILENAME).exists());
    assert_eq!(
        std::fs::read(extract_dir.join(disk_filenames::CONTAINER_DISK)).unwrap(),
        b"disk-bytes"
    );
    assert_eq!(
        std::fs::read(extract_dir.join(VMSTATE_FILENAME)).unwrap(),
        b"vmstate-bytes"
    );
    assert_eq!(
        std::fs::read(extract_dir.join(GUEST_ROOTFS_FILENAME)).unwrap(),
        b"guest-rootfs-bytes"
    );
}

#[test]
fn v1_to_v7_legacy_archives_deserialize_and_unpack_without_v8_fields() {
    let dir = tempdir().unwrap();
    let extract_root = dir.path().join("extract-root");
    std::fs::create_dir_all(&extract_root).unwrap();

    // v1: plain uncompressed tar + raw v1 JSON (no box_options or memory_checkpoint).
    let v1_disk = dir.path().join("v1-container.qcow2");
    let v1_manifest = dir.path().join("manifest-v1.json");
    let v1_archive = dir.path().join("v1.boxlite");
    std::fs::write(&v1_disk, b"v1-plain-tar-disk").unwrap();
    std::fs::write(
        &v1_manifest,
        br#"{"version":1,"box_name":"legacy-v1","image":"alpine:latest","guest_disk_checksum":"","container_disk_checksum":"","exported_at":"2026-07-26T00:00:00Z"}"#,
    )
    .unwrap();
    {
        let file = std::fs::File::create(&v1_archive).unwrap();
        let mut builder = tar::Builder::new(file);
        builder
            .append_path_with_name(&v1_manifest, MANIFEST_FILENAME)
            .unwrap();
        builder
            .append_path_with_name(&v1_disk, disk_filenames::CONTAINER_DISK)
            .unwrap();
        builder.finish().unwrap();
    }
    let (v1_parsed, v1_extracted) =
        extract_archive_with_manifest(&v1_archive, &extract_root, |m, _| {
            assert_eq!(m.version, 1);
            assert!(m.box_options.is_none());
            assert_eq!(m.memory_checkpoint, None);
            Ok(())
        })
        .unwrap();
    assert_eq!(v1_parsed.version, 1);
    assert_eq!(
        std::fs::read(v1_extracted.path().join(disk_filenames::CONTAINER_DISK)).unwrap(),
        b"v1-plain-tar-disk"
    );

    // Representative v3–v7 zstd tar archives with real sha256 checksums and box_options.
    let v6_opts = crate::runtime::options::BoxOptions {
        cpus: Some(1.5),
        ..Default::default()
    };
    let mut v7_opts = crate::runtime::options::BoxOptions::default();
    v7_opts
        .volumes
        .push(crate::runtime::options::VolumeSpec::managed_volume(
            "vol-1",
            "/mnt/data",
        ));

    for (version, options) in [
        (3, crate::runtime::options::BoxOptions::default()),
        (6, v6_opts),
        (7, v7_opts),
    ] {
        let disk_path = dir.path().join(format!("disk-v{version}.qcow2"));
        let disk_bytes = format!("legacy-disk-payload-v{version}");
        std::fs::write(&disk_path, disk_bytes.as_bytes()).unwrap();
        let disk_checksum = sha256_file(&disk_path).unwrap();

        let archive_path = dir.path().join(format!("v{version}.boxlite"));
        let manifest_path = dir.path().join(format!("manifest-v{version}.json"));
        let legacy_json = serde_json::json!({
            "version": version,
            "box_name": format!("legacy-v{version}"),
            "image": "alpine:latest",
            "box_options": options,
            "guest_disk_checksum": "",
            "container_disk_checksum": disk_checksum,
            "exported_at": "2026-07-26T00:00:00Z"
        });
        std::fs::write(&manifest_path, serde_json::to_vec(&legacy_json).unwrap()).unwrap();
        build_zstd_tar_archive(&archive_path, &manifest_path, &disk_path, 1).unwrap();

        let (manifest, extracted) =
            extract_archive_with_manifest(&archive_path, &extract_root, |m, _| {
                assert_eq!(m.version, version);
                assert_eq!(m.memory_checkpoint, None);
                Ok(())
            })
            .unwrap();
        assert_eq!(manifest.version, version);
        assert_eq!(manifest.memory_checkpoint, None);
        let parsed_opts = manifest.box_options.as_ref().expect("v3–v7 box_options");
        parsed_opts.sanitize_common().unwrap();
        let extracted_disk = extracted.path().join(disk_filenames::CONTAINER_DISK);
        assert_eq!(
            sha256_file(&extracted_disk).unwrap(),
            manifest.container_disk_checksum
        );
    }
}

#[test]
fn leading_manifest_failures_precede_tempdir_and_link_rejections_clean_up() {
    let dir = tempdir().unwrap();
    let extract_root = dir.path().join("extract-root");
    std::fs::create_dir_all(&extract_root).unwrap();

    let manifest_path = dir.path().join(MANIFEST_FILENAME);
    let container_path = dir.path().join("container.qcow2");
    std::fs::write(
        &manifest_path,
        br#"{"version":7,"image":"alpine:latest","guest_disk_checksum":"","container_disk_checksum":"","exported_at":"2026-07-26T00:00:00Z"}"#,
    )
    .unwrap();
    std::fs::write(&container_path, b"payload").unwrap();

    // 1. Payload member before manifest.json -> rejected before creating temp dir.
    let reordered_archive = dir.path().join("reordered.boxlite");
    {
        let file = std::fs::File::create(&reordered_archive).unwrap();
        let mut builder = tar::Builder::new(file);
        builder
            .append_path_with_name(&container_path, disk_filenames::CONTAINER_DISK)
            .unwrap();
        builder
            .append_path_with_name(&manifest_path, MANIFEST_FILENAME)
            .unwrap();
        builder.finish().unwrap();
    }
    let err = extract_archive_with_manifest(&reordered_archive, &extract_root, |_, _| Ok(()))
        .expect_err("non-leading manifest must be rejected");
    assert!(
        err.to_string()
            .contains("first member must be manifest.json")
    );
    assert_eq!(std::fs::read_dir(&extract_root).unwrap().count(), 0);

    // 2. Symlink pretending to be leading manifest.json -> rejected before creating temp dir.
    let symlink_manifest_archive = dir.path().join("symlink-manifest.boxlite");
    {
        let file = std::fs::File::create(&symlink_manifest_archive).unwrap();
        let mut builder = tar::Builder::new(file);
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Symlink);
        header.set_size(0);
        header.set_mode(0o777);
        builder
            .append_link(&mut header, MANIFEST_FILENAME, "/etc/passwd")
            .unwrap();
        builder.finish().unwrap();
    }
    let err = extract_archive_with_manifest(&symlink_manifest_archive, &extract_root, |_, _| Ok(()))
        .expect_err("symlink manifest must be rejected");
    assert!(
        err.to_string()
            .contains("first member must be manifest.json")
    );
    assert_eq!(std::fs::read_dir(&extract_root).unwrap().count(), 0);

    // 3. Valid leading manifest followed by hardlink payload -> rejected and TempDir cleans up.
    let link_payload_archive = dir.path().join("link-payload.boxlite");
    {
        let file = std::fs::File::create(&link_payload_archive).unwrap();
        let mut builder = tar::Builder::new(file);
        builder
            .append_path_with_name(&manifest_path, MANIFEST_FILENAME)
            .unwrap();
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Link);
        header.set_size(0);
        header.set_mode(0o644);
        builder
            .append_link(
                &mut header,
                disk_filenames::CONTAINER_DISK,
                MANIFEST_FILENAME,
            )
            .unwrap();
        builder.finish().unwrap();
    }
    let err = extract_archive_with_manifest(&link_payload_archive, &extract_root, |_, _| Ok(()))
        .expect_err("link payload member must be rejected");
    assert!(err.to_string().contains(disk_filenames::CONTAINER_DISK));
    assert_eq!(std::fs::read_dir(&extract_root).unwrap().count(), 0);
}

#[test]
fn duplicate_trailing_manifest_rejected_for_exact_and_dot_slash_paths() {
    let dir = tempdir().unwrap();
    let extract_root = dir.path().join("extract-root");
    std::fs::create_dir_all(&extract_root).unwrap();

    let manifest_bytes = br#"{"version":7,"image":"alpine:latest","guest_disk_checksum":"","container_disk_checksum":"","exported_at":"2026-07-26T00:00:00Z"}"#;
    for dup_name in [MANIFEST_FILENAME, "./manifest.json"] {
        let archive_path = dir
            .path()
            .join(format!("dup-{}.boxlite", dup_name.replace('/', "_")));
        {
            let file = std::fs::File::create(&archive_path).unwrap();
            let mut builder = tar::Builder::new(file);

            let mut hdr1 = tar::Header::new_gnu();
            hdr1.set_size(manifest_bytes.len() as u64);
            hdr1.set_mode(0o644);
            builder
                .append_data(&mut hdr1, MANIFEST_FILENAME, manifest_bytes.as_slice())
                .unwrap();

            // Write raw header name bytes so `./manifest.json` is not normalized away by set_path.
            let mut hdr2 = tar::Header::new_gnu();
            hdr2.set_size(manifest_bytes.len() as u64);
            hdr2.set_mode(0o644);
            let name_bytes = dup_name.as_bytes();
            hdr2.as_mut_bytes()[..name_bytes.len()].copy_from_slice(name_bytes);
            hdr2.set_cksum();
            builder.append(&hdr2, manifest_bytes.as_slice()).unwrap();
            builder.finish().unwrap();
        }
        {
            let file = std::fs::File::open(&archive_path).unwrap();
            let mut probe = tar::Archive::new(file);
            let second_path = probe.entries().unwrap().nth(1).unwrap().unwrap();
            assert_eq!(second_path.path_bytes().as_ref(), dup_name.as_bytes());
        }

        let err = extract_archive_with_manifest(&archive_path, &extract_root, |_, _| Ok(()))
            .expect_err("duplicate trailing manifest must be rejected");
        assert!(
            matches!(err, BoxliteError::Storage(ref msg) if msg.contains("duplicate manifest.json")),
            "unexpected error for {dup_name}: {err:?}"
        );
        assert_eq!(std::fs::read_dir(&extract_root).unwrap().count(), 0);
    }
}

#[test]
fn oversized_manifest_rejected_on_write_without_creating_output() {
    let dir = tempdir().unwrap();
    let manifest_path = dir.path().join(MANIFEST_FILENAME);
    let disk_path = dir.path().join("disk.qcow2");
    let output_path = dir.path().join("oversized-out.boxlite");

    std::fs::write(
        &manifest_path,
        vec![b' '; (MAX_MANIFEST_BYTES + 1) as usize],
    )
    .unwrap();
    std::fs::write(&disk_path, b"disk").unwrap();

    let err = build_zstd_tar_archive(&output_path, &manifest_path, &disk_path, 1)
        .expect_err("oversized manifest must fail on write");
    assert!(matches!(err, BoxliteError::Storage(ref msg) if msg.contains("exceeds")));
    assert!(!output_path.exists());
}

#[test]
fn oversized_leading_manifest_rejected_before_tempdir() {
    let dir = tempdir().unwrap();
    let extract_root = dir.path().join("extract-root");
    std::fs::create_dir_all(&extract_root).unwrap();

    let archive_path = dir.path().join("oversized.boxlite");
    let payload = vec![b' '; (MAX_MANIFEST_BYTES + 1) as usize];
    {
        let file = std::fs::File::create(&archive_path).unwrap();
        let mut builder = tar::Builder::new(file);
        let mut header = tar::Header::new_gnu();
        header.set_size(payload.len() as u64);
        header.set_mode(0o644);
        builder
            .append_data(&mut header, MANIFEST_FILENAME, payload.as_slice())
            .unwrap();
        builder.finish().unwrap();
    }

    let err = extract_archive_with_manifest(&archive_path, &extract_root, |_, _| Ok(()))
        .expect_err("oversized manifest must be rejected");
    assert!(matches!(err, BoxliteError::Storage(ref msg) if msg.contains("exceeds")));
    assert_eq!(std::fs::read_dir(&extract_root).unwrap().count(), 0);
}

#[test]
fn legacy_memory_checkpoint_json_preserves_unsupported_error() {
    let dir = tempdir().unwrap();
    let extract_root = dir.path().join("extract-root");
    std::fs::create_dir_all(&extract_root).unwrap();

    let archive_path = dir.path().join("legacy-ckpt.boxlite");
    let legacy_ckpt = br#"{"version":7,"image":"alpine:latest","guest_disk_checksum":"","container_disk_checksum":"","exported_at":"2026-07-26T00:00:00Z","memory_checkpoint":{"memory_size_bytes":1024}}"#;
    {
        let file = std::fs::File::create(&archive_path).unwrap();
        let mut builder = tar::Builder::new(file);
        let mut header = tar::Header::new_gnu();
        header.set_size(legacy_ckpt.len() as u64);
        header.set_mode(0o644);
        builder
            .append_data(&mut header, MANIFEST_FILENAME, legacy_ckpt.as_slice())
            .unwrap();
        builder.finish().unwrap();
    }

    let err = extract_archive_with_manifest(&archive_path, &extract_root, |_, _| Ok(()))
        .expect_err("legacy memory_checkpoint JSON must return Unsupported");
    assert!(matches!(err, BoxliteError::Unsupported(_)), "{err:?}");
    assert_eq!(std::fs::read_dir(&extract_root).unwrap().count(), 0);
}

#[test]
fn path_traversal_member_rejected_and_cleaned_up() {
    let dir = tempdir().unwrap();
    let extract_root = dir.path().join("extract-root");
    std::fs::create_dir_all(&extract_root).unwrap();

    let archive_path = dir.path().join("traversal.boxlite");
    let manifest_bytes = br#"{"version":7,"image":"alpine:latest","guest_disk_checksum":"","container_disk_checksum":"","exported_at":"2026-07-26T00:00:00Z"}"#;
    {
        let file = std::fs::File::create(&archive_path).unwrap();
        let mut builder = tar::Builder::new(file);
        let mut hdr1 = tar::Header::new_gnu();
        hdr1.set_size(manifest_bytes.len() as u64);
        hdr1.set_mode(0o644);
        builder
            .append_data(&mut hdr1, MANIFEST_FILENAME, manifest_bytes.as_slice())
            .unwrap();

        let mut hdr2 = tar::Header::new_gnu();
        hdr2.set_size(4);
        hdr2.set_mode(0o644);
        hdr2.as_mut_bytes()[..7].copy_from_slice(b"../evil");
        hdr2.set_cksum();
        builder.append(&hdr2, b"evil".as_slice()).unwrap();
        builder.finish().unwrap();
    }

    let err = extract_archive_with_manifest(&archive_path, &extract_root, |_, _| Ok(()))
        .expect_err("path traversal member must be rejected");
    assert!(matches!(err, BoxliteError::Storage(ref msg) if msg.contains("unsafe member path")));
    assert_eq!(std::fs::read_dir(&extract_root).unwrap().count(), 0);
}

#[test]
fn v8_manifest_rejected_while_max_supported_version_is_7() {
    assert_eq!(MAX_SUPPORTED_VERSION, MANAGED_MOUNTS_ARCHIVE_VERSION);
    assert_eq!(MAX_SUPPORTED_VERSION, 7);

    let dir = tempdir().unwrap();
    let extract_root = dir.path().join("extract-root");
    std::fs::create_dir_all(&extract_root).unwrap();

    let archive_path = dir.path().join("v8.boxlite");
    let manifest_path = dir.path().join(MANIFEST_FILENAME);
    let container_path = dir.path().join("container.qcow2");
    let vmstate_path = dir.path().join(VMSTATE_FILENAME);
    let guest_rootfs_path = dir.path().join(GUEST_ROOTFS_FILENAME);
    std::fs::write(
        &manifest_path,
        br#"{
            "version": 8,
            "image": "alpine:latest",
            "guest_disk_checksum": "",
            "container_disk_checksum": "sha256:disk",
            "exported_at": "2026-11-25T00:00:00Z",
            "memory_checkpoint": {
                "memory_size_bytes": 13,
                "engine": "libkrun",
                "platform": "linux-x86_64-kvm",
                "container_id": "container",
                "vmstate_checksum": "sparse-sha256:vmstate",
                "vmstate_size_bytes": 13,
                "guest_rootfs_checksum": "sha256:guest"
            }
        }"#,
    )
    .unwrap();
    std::fs::write(&container_path, b"disk").unwrap();
    std::fs::write(&vmstate_path, b"vmstate").unwrap();
    std::fs::write(&guest_rootfs_path, b"rootfs").unwrap();
    build_zstd_tar_archive_with_memory(
        &archive_path,
        &manifest_path,
        &container_path,
        &vmstate_path,
        &guest_rootfs_path,
        1,
    )
    .unwrap();

    let err = extract_archive_with_manifest(&archive_path, &extract_root, |manifest, _| {
        if manifest.version > MAX_SUPPORTED_VERSION {
            return Err(BoxliteError::Storage(format!(
                "Unsupported archive version {} (max supported: {})",
                manifest.version, MAX_SUPPORTED_VERSION
            )));
        }
        Ok(())
    })
    .expect_err("v8 manifest must be rejected when MAX_SUPPORTED_VERSION is 7");
    assert!(err.to_string().contains("Unsupported archive version 8"));
    assert_eq!(std::fs::read_dir(&extract_root).unwrap().count(), 0);
}

fn write_at(file: &mut std::fs::File, offset: u64, data: &[u8]) {
    use std::io::{Seek, SeekFrom, Write};
    file.seek(SeekFrom::Start(offset)).unwrap();
    file.write_all(data).unwrap();
}

#[test]
fn sparse_sha256_matches_solid_zero_padded_file_across_multiple_holes() {
    let dir = tempdir().unwrap();
    let sparse_path = dir.path().join("sparse.bin");
    let solid_path = dir.path().join("solid.bin");

    let total_len: u64 = 512 * 1024 + 1234; // > 8 blocks, unaligned tail
    let seg1 = vec![0xA5u8; 4096];
    let seg2 = vec![0x5Au8; 70 * 1024]; // spans multiple 64 KiB blocks
    let seg3 = vec![0x3Cu8; 1000];

    {
        let mut f = std::fs::File::create(&sparse_path).unwrap();
        f.set_len(total_len).unwrap();
        write_at(&mut f, 0, &seg1);
        write_at(&mut f, 128 * 1024 + 500, &seg2);
        write_at(&mut f, total_len - seg3.len() as u64, &seg3);
    }
    {
        let mut data = vec![0u8; total_len as usize];
        data[..seg1.len()].copy_from_slice(&seg1);
        let s2 = 128 * 1024 + 500;
        data[s2..s2 + seg2.len()].copy_from_slice(&seg2);
        let s3 = total_len as usize - seg3.len();
        data[s3..].copy_from_slice(&seg3);
        std::fs::write(&solid_path, &data).unwrap();
    }

    let h_sparse = sparse_sha256_file(&sparse_path).unwrap();
    let h_solid = sparse_sha256_file(&solid_path).unwrap();
    assert!(h_sparse.starts_with("sparse-sha256:"));
    assert_eq!(h_sparse, h_solid);
}

#[test]
fn sparse_sha256_sub_block_holes_match_solid_without_double_hashing() {
    let dir = tempdir().unwrap();
    let sparse_path = dir.path().join("sub_block_sparse.bin");
    let solid_path = dir.path().join("sub_block_solid.bin");

    let total_len: u64 = 128 * 1024;
    let p0 = vec![0x11u8; 4096];
    let p2 = vec![0x22u8; 4096];
    // Both writes sit inside block 0 [0, 64 KiB) with a 4 KiB hole at [4 KiB, 8 KiB).
    {
        let mut f = std::fs::File::create(&sparse_path).unwrap();
        f.set_len(total_len).unwrap();
        write_at(&mut f, 0, &p0);
        write_at(&mut f, 8192, &p2);
    }
    {
        let mut data = vec![0u8; total_len as usize];
        data[..4096].copy_from_slice(&p0);
        data[8192..12288].copy_from_slice(&p2);
        std::fs::write(&solid_path, &data).unwrap();
    }

    assert_eq!(
        sparse_sha256_file(&sparse_path).unwrap(),
        sparse_sha256_file(&solid_path).unwrap()
    );
}

#[test]
fn sparse_sha256_detects_single_byte_tampering_shift_and_resize() {
    let dir = tempdir().unwrap();
    let base_path = dir.path().join("base.bin");
    let total_len: u64 = 256 * 1024;

    let make_base = |path: &Path| {
        let mut f = std::fs::File::create(path).unwrap();
        f.set_len(total_len).unwrap();
        write_at(&mut f, 1024, b"hello-sparse");
        write_at(&mut f, 192 * 1024, b"tail-data");
    };
    make_base(&base_path);
    let base_hash = sparse_sha256_file(&base_path).unwrap();

    // 1. Flip 1 bit in data region.
    let flip_data = dir.path().join("flip_data.bin");
    make_base(&flip_data);
    {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .open(&flip_data)
            .unwrap();
        write_at(&mut f, 1024, b"i");
    }
    assert_ne!(sparse_sha256_file(&flip_data).unwrap(), base_hash);

    // 2. Write 1 non-zero byte inside a hole region.
    let hole_write = dir.path().join("hole_write.bin");
    make_base(&hole_write);
    {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .open(&hole_write)
            .unwrap();
        write_at(&mut f, 96 * 1024, &[0x01]);
    }
    assert_ne!(sparse_sha256_file(&hole_write).unwrap(), base_hash);

    // 3. Shift data to a different offset.
    let shifted = dir.path().join("shifted.bin");
    {
        let mut f = std::fs::File::create(&shifted).unwrap();
        f.set_len(total_len).unwrap();
        write_at(&mut f, 2048, b"hello-sparse");
        write_at(&mut f, 192 * 1024, b"tail-data");
    }
    assert_ne!(sparse_sha256_file(&shifted).unwrap(), base_hash);

    // 4. Truncate by 1 byte.
    let truncated = dir.path().join("truncated.bin");
    make_base(&truncated);
    std::fs::OpenOptions::new()
        .write(true)
        .open(&truncated)
        .unwrap()
        .set_len(total_len - 1)
        .unwrap();
    assert_ne!(sparse_sha256_file(&truncated).unwrap(), base_hash);

    // 5. Extend by 1 zero byte.
    let extended = dir.path().join("extended.bin");
    make_base(&extended);
    std::fs::OpenOptions::new()
        .write(true)
        .open(&extended)
        .unwrap()
        .set_len(total_len + 1)
        .unwrap();
    assert_ne!(sparse_sha256_file(&extended).unwrap(), base_hash);
}

#[test]
fn sparse_sha256_empty_and_all_zero_files_differ_and_match_solid_zero() {
    let dir = tempdir().unwrap();
    let empty_path = dir.path().join("empty.bin");
    let zero_path = dir.path().join("zero.bin");
    let solid_zero_path = dir.path().join("solid_zero.bin");

    std::fs::File::create(&empty_path).unwrap();
    {
        let f = std::fs::File::create(&zero_path).unwrap();
        f.set_len(128 * 1024).unwrap();
    }
    std::fs::write(&solid_zero_path, vec![0u8; 128 * 1024]).unwrap();

    let h_empty = sparse_sha256_file(&empty_path).unwrap();
    let h_zero = sparse_sha256_file(&zero_path).unwrap();
    let h_solid_zero = sparse_sha256_file(&solid_zero_path).unwrap();
    assert!(h_empty.starts_with("sparse-sha256:"));
    assert!(h_zero.starts_with("sparse-sha256:"));
    assert_ne!(h_empty, h_zero);
    assert_eq!(h_zero, h_solid_zero);
}

#[test]
fn sparse_sha256_cross_block_shift_changes_digest() {
    let dir = tempdir().unwrap();
    let block0_path = dir.path().join("block0.bin");
    let block1_path = dir.path().join("block1.bin");
    let total_len: u64 = 256 * 1024;
    let payload = vec![0xABu8; 4096];

    {
        let mut f = std::fs::File::create(&block0_path).unwrap();
        f.set_len(total_len).unwrap();
        write_at(&mut f, 0, &payload);
    }
    {
        let mut f = std::fs::File::create(&block1_path).unwrap();
        f.set_len(total_len).unwrap();
        write_at(&mut f, SPARSE_HASH_BLOCK_SIZE, &payload);
    }

    assert_ne!(
        sparse_sha256_file(&block0_path).unwrap(),
        sparse_sha256_file(&block1_path).unwrap()
    );
}
