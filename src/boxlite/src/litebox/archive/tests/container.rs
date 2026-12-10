use tempfile::tempdir;

use crate::disk::constants::filenames as disk_filenames;
use crate::litebox::archive::MANIFEST_FILENAME;
use crate::litebox::archive::container::{
    ZSTD_MAGIC, build_zstd_tar_archive, extract_archive, move_file, sha256_file,
};

#[test]
fn test_extract_zstd_archive_via_magic_bytes() {
    let dir = tempdir().unwrap();
    let archive_path = dir.path().join("test.boxlite");
    let extract_dir = dir.path().join("extracted");
    std::fs::create_dir_all(&extract_dir).unwrap();

    let test_file = dir.path().join("test.txt");
    std::fs::write(&test_file, b"hello from zstd archive").unwrap();

    {
        let file = std::fs::File::create(&archive_path).unwrap();
        let encoder = zstd::Encoder::new(file, 3).unwrap();
        let mut builder = tar::Builder::new(encoder);
        builder
            .append_path_with_name(&test_file, "test.txt")
            .unwrap();
        let encoder = builder.into_inner().unwrap();
        encoder.finish().unwrap();
    }

    let header = std::fs::read(&archive_path).unwrap();
    assert_eq!(&header[..4], &ZSTD_MAGIC);

    extract_archive(&archive_path, &extract_dir).unwrap();
    let content = std::fs::read_to_string(extract_dir.join("test.txt")).unwrap();
    assert_eq!(content, "hello from zstd archive");
}

#[test]
fn test_extract_plain_tar_via_magic_bytes() {
    let dir = tempdir().unwrap();
    let archive_path = dir.path().join("test.tar");
    let extract_dir = dir.path().join("extracted");
    std::fs::create_dir_all(&extract_dir).unwrap();

    let test_file = dir.path().join("test.txt");
    std::fs::write(&test_file, b"hello from plain tar").unwrap();

    {
        let file = std::fs::File::create(&archive_path).unwrap();
        let mut builder = tar::Builder::new(file);
        builder
            .append_path_with_name(&test_file, "test.txt")
            .unwrap();
        builder.finish().unwrap();
    }

    let header = std::fs::read(&archive_path).unwrap();
    assert_ne!(&header[..4], &ZSTD_MAGIC);

    extract_archive(&archive_path, &extract_dir).unwrap();
    let content = std::fs::read_to_string(extract_dir.join("test.txt")).unwrap();
    assert_eq!(content, "hello from plain tar");
}

#[test]
fn test_move_file_same_filesystem() {
    let dir = tempdir().unwrap();
    let src = dir.path().join("src.txt");
    let dst = dir.path().join("dst.txt");
    std::fs::write(&src, "move me").unwrap();

    move_file(&src, &dst).unwrap();

    assert!(!src.exists());
    assert_eq!(std::fs::read_to_string(&dst).unwrap(), "move me");
}

#[test]
fn test_move_file_nonexistent_source_errors() {
    let dir = tempdir().unwrap();
    let src = dir.path().join("nonexistent.txt");
    let dst = dir.path().join("dst.txt");

    assert!(move_file(&src, &dst).is_err());
}

#[test]
fn test_sha256_file_deterministic() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("test.bin");
    std::fs::write(&path, b"deterministic content").unwrap();

    let hash1 = sha256_file(&path).unwrap();
    let hash2 = sha256_file(&path).unwrap();
    assert_eq!(hash1, hash2);
    assert!(hash1.starts_with("sha256:"));
}

#[test]
fn test_build_and_extract_roundtrip() {
    let dir = tempdir().unwrap();
    let archive_path = dir.path().join("roundtrip.boxlite");
    let extract_dir = dir.path().join("extracted");
    std::fs::create_dir_all(&extract_dir).unwrap();

    let container_path = dir.path().join("container.qcow2");
    std::fs::write(&container_path, "fake-container-disk").unwrap();

    build_zstd_tar_archive(
        &archive_path,
        br#"{"version":2}"#,
        &[(container_path.as_path(), disk_filenames::CONTAINER_DISK)],
        3,
    )
    .unwrap();
    extract_archive(&archive_path, &extract_dir).unwrap();

    assert_eq!(
        std::fs::read_to_string(extract_dir.join(MANIFEST_FILENAME)).unwrap(),
        r#"{"version":2}"#
    );
    assert_eq!(
        std::fs::read_to_string(extract_dir.join(disk_filenames::CONTAINER_DISK)).unwrap(),
        "fake-container-disk",
        "the container disk must be extracted"
    );
    assert!(
        !extract_dir.join(disk_filenames::GUEST_ROOTFS_DISK).exists(),
        "the archive must not contain a guest rootfs member"
    );
}

#[test]
fn extract_archive_rejects_symlink_entry() {
    let dir = tempdir().unwrap();
    let archive_path = dir.path().join("evil.boxlite");
    let extract_dir = dir.path().join("extracted");
    std::fs::create_dir_all(&extract_dir).unwrap();

    let victim = dir.path().join("victim-disk.qcow2");
    std::fs::write(&victim, b"victim bytes").unwrap();

    {
        let file = std::fs::File::create(&archive_path).unwrap();
        let mut builder = tar::Builder::new(file);
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Symlink);
        header.set_size(0);
        header.set_mode(0o777);
        builder
            .append_link(&mut header, disk_filenames::CONTAINER_DISK, &victim)
            .unwrap();
        builder.finish().unwrap();
    }

    let error = extract_archive(&archive_path, &extract_dir)
        .expect_err("a symlink archive member must be rejected");
    assert!(
        error.to_string().contains(disk_filenames::CONTAINER_DISK),
        "the error must name the offending member, got: {error}"
    );
    assert!(
        extract_dir
            .join(disk_filenames::CONTAINER_DISK)
            .symlink_metadata()
            .is_err(),
        "the link must never reach the filesystem"
    );
}

#[test]
fn extract_archive_rejects_hardlink_entry() {
    let dir = tempdir().unwrap();
    let archive_path = dir.path().join("evil.boxlite");
    let extract_dir = dir.path().join("extracted");
    std::fs::create_dir_all(&extract_dir).unwrap();

    let manifest = dir.path().join(MANIFEST_FILENAME);
    std::fs::write(&manifest, br#"{"version":3}"#).unwrap();

    {
        let file = std::fs::File::create(&archive_path).unwrap();
        let mut builder = tar::Builder::new(file);
        builder
            .append_path_with_name(&manifest, MANIFEST_FILENAME)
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

    let error = extract_archive(&archive_path, &extract_dir)
        .expect_err("a hard link archive member must be rejected");
    assert!(
        error.to_string().contains(disk_filenames::CONTAINER_DISK),
        "the error must name the offending member, got: {error}"
    );
    assert!(
        extract_dir
            .join(disk_filenames::CONTAINER_DISK)
            .symlink_metadata()
            .is_err(),
        "the link must never reach the filesystem"
    );
}

#[test]
fn extract_archive_accepts_legacy_guest_rootfs_member() {
    let dir = tempdir().unwrap();
    let archive_path = dir.path().join("legacy.boxlite");
    let extract_dir = dir.path().join("extracted");
    std::fs::create_dir_all(&extract_dir).unwrap();

    let manifest = dir.path().join(MANIFEST_FILENAME);
    let container = dir.path().join("container-src");
    let guest = dir.path().join("guest-src");
    std::fs::write(&manifest, br#"{"version":2}"#).unwrap();
    std::fs::write(&container, b"container-disk").unwrap();
    std::fs::write(&guest, b"guest-rootfs-disk").unwrap();

    {
        let file = std::fs::File::create(&archive_path).unwrap();
        let mut builder = tar::Builder::new(file);
        builder
            .append_path_with_name(&manifest, MANIFEST_FILENAME)
            .unwrap();
        builder
            .append_path_with_name(&container, disk_filenames::CONTAINER_DISK)
            .unwrap();
        builder
            .append_path_with_name(&guest, disk_filenames::GUEST_ROOTFS_DISK)
            .unwrap();
        builder.finish().unwrap();
    }

    extract_archive(&archive_path, &extract_dir).expect("a legacy 3-member archive must import");
    assert_eq!(
        std::fs::read_to_string(extract_dir.join(disk_filenames::CONTAINER_DISK)).unwrap(),
        "container-disk"
    );
    assert_eq!(
        std::fs::read_to_string(extract_dir.join(disk_filenames::GUEST_ROOTFS_DISK)).unwrap(),
        "guest-rootfs-disk"
    );
}

#[test]
fn extract_archive_accepts_sparse_disk_member() {
    use std::io::{Seek, SeekFrom, Write};

    const HOLE_END: u64 = 8 * 1024 * 1024;

    let dir = tempdir().unwrap();
    let archive_path = dir.path().join("sparse.boxlite");
    let extract_dir = dir.path().join("extracted");
    std::fs::create_dir_all(&extract_dir).unwrap();

    let disk = dir.path().join("sparse-disk");
    {
        let mut file = std::fs::File::create(&disk).unwrap();
        file.write_all(b"head").unwrap();
        file.seek(SeekFrom::Start(HOLE_END)).unwrap();
        file.write_all(b"tail").unwrap();
        file.sync_all().unwrap();
    }

    build_zstd_tar_archive(
        &archive_path,
        br#"{"version":3}"#,
        &[(disk.as_path(), disk_filenames::CONTAINER_DISK)],
        3,
    )
    .unwrap();

    #[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd"))]
    {
        let file = std::fs::File::open(&archive_path).unwrap();
        let decoder = zstd::Decoder::new(file).unwrap();
        let mut probe = tar::Archive::new(decoder);
        let mut disk_member_type = None;
        for entry in probe.entries().unwrap() {
            let entry = entry.unwrap();
            if entry.path().unwrap().to_string_lossy() == disk_filenames::CONTAINER_DISK {
                disk_member_type = Some(entry.header().entry_type());
            }
        }
        assert_eq!(
            disk_member_type,
            Some(tar::EntryType::GNUSparse),
            "the fixture must be encoded the way a real exported disk is"
        );
    }

    extract_archive(&archive_path, &extract_dir).expect("a sparse disk member must extract");

    let extracted = std::fs::read(extract_dir.join(disk_filenames::CONTAINER_DISK)).unwrap();
    assert_eq!(extracted.len() as u64, HOLE_END + 4);
    assert_eq!(&extracted[..4], b"head");
    assert_eq!(&extracted[HOLE_END as usize..], b"tail");
}

#[test]
fn extract_with_manifest_precheck_rejects_non_first_manifest_without_temp_dir() {
    use crate::litebox::archive::container::extract_with_manifest_precheck;
    use boxlite_shared::errors::BoxliteError;

    let dir = tempdir().unwrap();
    let archive_path = dir.path().join("non-first.boxlite");
    let temp_root = dir.path().join("must-not-exist");

    let disk = dir.path().join("disk.qcow2");
    let manifest = dir.path().join(MANIFEST_FILENAME);
    std::fs::write(&disk, b"disk-bytes").unwrap();
    std::fs::write(&manifest, br#"{"version":3}"#).unwrap();

    {
        let file = std::fs::File::create(&archive_path).unwrap();
        let mut builder = tar::Builder::new(file);
        builder
            .append_path_with_name(&disk, disk_filenames::CONTAINER_DISK)
            .unwrap();
        builder
            .append_path_with_name(&manifest, MANIFEST_FILENAME)
            .unwrap();
        builder.finish().unwrap();
    }

    let err = extract_with_manifest_precheck(&archive_path, &temp_root, |_| Ok(()))
        .expect_err("non-first manifest.json must be rejected");
    assert!(matches!(err, BoxliteError::Storage(_)));
    assert!(
        err.to_string().contains("first member must be"),
        "unexpected error: {err}"
    );
    assert!(!temp_root.exists());
}

#[test]
fn extract_with_manifest_precheck_rejects_symlink_and_hardlink_manifest_without_temp_dir() {
    use crate::litebox::archive::container::extract_with_manifest_precheck;
    use boxlite_shared::errors::BoxliteError;

    for entry_type in [tar::EntryType::Symlink, tar::EntryType::Link] {
        let dir = tempdir().unwrap();
        let archive_path = dir.path().join("link-manifest.boxlite");
        let temp_root = dir.path().join("must-not-exist");

        {
            let file = std::fs::File::create(&archive_path).unwrap();
            let mut builder = tar::Builder::new(file);
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(entry_type);
            header.set_size(0);
            header.set_mode(0o644);
            builder
                .append_link(&mut header, MANIFEST_FILENAME, "target.json")
                .unwrap();
            builder.finish().unwrap();
        }

        let err = extract_with_manifest_precheck(&archive_path, &temp_root, |_| Ok(()))
            .expect_err("symlink/hardlink first manifest.json must be rejected");
        assert!(matches!(err, BoxliteError::Storage(_)));
        assert!(!temp_root.exists());
    }
}

#[test]
fn extract_with_manifest_precheck_rejects_duplicate_manifest_variants() {
    use crate::litebox::archive::container::extract_with_manifest_precheck;
    use boxlite_shared::errors::BoxliteError;

    for dup_name in [
        "manifest.json",
        "./manifest.json",
        "/manifest.json",
        "MANIFEST.JSON",
        "./Manifest.json",
        "/MANIFEST.JSON",
    ] {
        let dir = tempdir().unwrap();
        let archive_path = dir.path().join("dup-manifest.tar");
        let temp_root = dir.path().join("tmp");
        std::fs::create_dir_all(&temp_root).unwrap();

        {
            let file = std::fs::File::create(&archive_path).unwrap();
            let mut builder = tar::Builder::new(file);
            for name in [MANIFEST_FILENAME, dup_name] {
                let mut header = tar::Header::new_gnu();
                let data = br#"{"version":3}"#;
                header.set_entry_type(tar::EntryType::Regular);
                header.set_mode(0o644);
                header.set_size(data.len() as u64);
                let name_bytes = name.as_bytes();
                header.as_gnu_mut().unwrap().name[..name_bytes.len()].copy_from_slice(name_bytes);
                header.set_cksum();
                builder.append(&header, &data[..]).unwrap();
            }
            builder.finish().unwrap();
        }

        let err = extract_with_manifest_precheck(&archive_path, &temp_root, |_| Ok(()))
            .expect_err("duplicate manifest member must be rejected");
        assert!(matches!(err, BoxliteError::Storage(_)));
        assert!(
            err.to_string().contains("duplicate"),
            "expected duplicate error for {dup_name}, got: {err}"
        );
        assert_eq!(std::fs::read_dir(&temp_root).unwrap().count(), 0);
    }
}

#[test]
fn manifest_size_limit_enforced_on_write_and_read() {
    use crate::litebox::archive::MAX_MANIFEST_BYTES;
    use crate::litebox::archive::container::extract_with_manifest_precheck;
    use boxlite_shared::errors::BoxliteError;

    let dir = tempdir().unwrap();
    let oversized = vec![b'a'; MAX_MANIFEST_BYTES + 1];
    let dummy_disk = dir.path().join("disk.qcow2");
    std::fs::write(&dummy_disk, b"disk").unwrap();

    // Write side
    let write_archive = dir.path().join("write-oversized.boxlite");
    let write_err = build_zstd_tar_archive(
        &write_archive,
        &oversized,
        &[(dummy_disk.as_path(), disk_filenames::CONTAINER_DISK)],
        3,
    )
    .expect_err("oversized manifest must be rejected on build");
    assert!(matches!(write_err, BoxliteError::Storage(_)));

    // Read side
    let read_archive = dir.path().join("read-oversized.tar");
    let temp_root = dir.path().join("must-not-exist");
    {
        let file = std::fs::File::create(&read_archive).unwrap();
        let mut builder = tar::Builder::new(file);
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Regular);
        header.set_mode(0o644);
        header.set_size(oversized.len() as u64);
        header.set_cksum();
        builder
            .append_data(&mut header, MANIFEST_FILENAME, &oversized[..])
            .unwrap();
        builder.finish().unwrap();
    }

    let read_err = extract_with_manifest_precheck(&read_archive, &temp_root, |_| Ok(()))
        .expect_err("oversized manifest must be rejected on read");
    assert!(matches!(read_err, BoxliteError::Storage(_)));
    assert!(!temp_root.exists());
}

#[test]
fn extract_with_manifest_precheck_rejects_empty_archives_without_temp_dir() {
    use crate::litebox::archive::container::extract_with_manifest_precheck;
    use boxlite_shared::errors::BoxliteError;

    let dir = tempdir().unwrap();
    let temp_root = dir.path().join("must-not-exist");

    // 0-byte file
    let zero_byte = dir.path().join("empty.boxlite");
    std::fs::write(&zero_byte, b"").unwrap();
    let err = extract_with_manifest_precheck(&zero_byte, &temp_root, |_| Ok(()))
        .expect_err("0-byte archive must fail");
    assert!(matches!(err, BoxliteError::Storage(_)));
    assert!(!temp_root.exists());

    // Valid empty tar
    let empty_tar = dir.path().join("empty.tar");
    {
        let file = std::fs::File::create(&empty_tar).unwrap();
        let mut builder = tar::Builder::new(file);
        builder.finish().unwrap();
    }
    let err = extract_with_manifest_precheck(&empty_tar, &temp_root, |_| Ok(()))
        .expect_err("empty tar archive must fail");
    assert!(matches!(err, BoxliteError::Storage(_)));
    assert!(!temp_root.exists());
}

#[test]
fn extract_with_manifest_precheck_rejects_path_traversal() {
    use crate::litebox::archive::container::extract_with_manifest_precheck;
    use boxlite_shared::errors::BoxliteError;

    let dir = tempdir().unwrap();
    let archive_path = dir.path().join("traversal.tar");
    let temp_root = dir.path().join("tmp");
    std::fs::create_dir_all(&temp_root).unwrap();

    {
        let file = std::fs::File::create(&archive_path).unwrap();
        let mut builder = tar::Builder::new(file);

        let manifest_bytes = br#"{"version":3}"#;
        let mut m_hdr = tar::Header::new_gnu();
        m_hdr.set_entry_type(tar::EntryType::Regular);
        m_hdr.set_mode(0o644);
        m_hdr.set_size(manifest_bytes.len() as u64);
        m_hdr.set_cksum();
        builder
            .append_data(&mut m_hdr, MANIFEST_FILENAME, &manifest_bytes[..])
            .unwrap();

        let payload = b"evil";
        let mut t_hdr = tar::Header::new_gnu();
        t_hdr.set_entry_type(tar::EntryType::Regular);
        t_hdr.set_mode(0o644);
        t_hdr.set_size(payload.len() as u64);
        let traversal = b"../escape";
        t_hdr.as_gnu_mut().unwrap().name[..traversal.len()].copy_from_slice(traversal);
        t_hdr.set_cksum();
        builder.append(&t_hdr, &payload[..]).unwrap();

        builder.finish().unwrap();
    }

    let err = extract_with_manifest_precheck(&archive_path, &temp_root, |_| Ok(()))
        .expect_err("path traversal member must be rejected");
    assert!(matches!(err, BoxliteError::Storage(_)));
    assert!(!dir.path().join("escape").exists());
    assert_eq!(std::fs::read_dir(&temp_root).unwrap().count(), 0);
}
