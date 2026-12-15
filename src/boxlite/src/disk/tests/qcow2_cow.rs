use super::*;
use tempfile::TempDir;

fn write_raw_disk(path: &Path, size: u64) {
    let f = std::fs::File::create(path).unwrap();
    f.set_len(size).unwrap();
}

fn assert_sparse_cow_metadata(child: &Path, virtual_size: u64) {
    let cluster_size = 1u64 << CLUSTER_BITS;
    let bytes_per_l2 = (cluster_size / 8) * cluster_size;
    let l1_entries = virtual_size.div_ceil(bytes_per_l2);
    let l1_clusters = (l1_entries * 8).div_ceil(cluster_size);
    let total_clusters = 1 + l1_clusters + 2;
    let data = std::fs::read(child).unwrap();
    assert_eq!(data.len() as u64, total_clusters * cluster_size);

    // L1 table at cluster 1 must be all zeros.
    let l1_start = cluster_size as usize;
    let l1_end = ((1 + l1_clusters) * cluster_size) as usize;
    assert!(data[l1_start..l1_end].iter().all(|&b| b == 0));

    // Refcount table first entry points to refcount block.
    let rt_offset = ((1 + l1_clusters) * cluster_size) as usize;
    let rb_offset = ((1 + l1_clusters + 1) * cluster_size) as usize;
    assert_eq!(
        u64::from_be_bytes(data[rt_offset..rt_offset + 8].try_into().unwrap()),
        rb_offset as u64
    );

    // Refcount block marks metadata clusters as 1 and leaves the rest 0.
    for i in 0..total_clusters as usize {
        let off = rb_offset + i * 2;
        assert_eq!(
            u16::from_be_bytes(data[off..off + 2].try_into().unwrap()),
            1
        );
    }
    let after_used = rb_offset + (total_clusters as usize) * 2;
    assert!(data[after_used..].iter().all(|&b| b == 0));
}

#[test]
fn test_create_cow_child_disk_sparse_metadata_synced_and_unsynced() {
    let dir = TempDir::new().unwrap();
    let cluster_size = 1u64 << CLUSTER_BITS;
    let virtual_size = cluster_size * 4;
    let base = dir.path().join("base.raw");
    write_raw_disk(&base, virtual_size);
    let canonical_base = base.canonicalize().unwrap();

    let synced = dir.path().join("child-synced.qcow2");
    let synced_disk =
        Qcow2Helper::create_cow_child_disk(&base, BackingFormat::Raw, &synced, virtual_size)
            .unwrap();
    assert_sparse_cow_metadata(&synced, virtual_size);
    drop(synced_disk);

    let unsynced = dir.path().join("child-unsynced-meta.qcow2");
    let unsynced_disk = Qcow2Helper::create_cow_child_disk_unsynced(
        &canonical_base,
        BackingFormat::Raw,
        &unsynced,
        virtual_size,
    )
    .unwrap();
    assert_sparse_cow_metadata(&unsynced, virtual_size);
    drop(unsynced_disk);
}

#[test]
fn test_write_cow_child_header_rejects_relative_long_and_oversized() {
    let dir = TempDir::new().unwrap();
    let cluster_size = 1u64 << CLUSTER_BITS;
    let child = dir.path().join("invalid.qcow2");

    // Relative backing path must be rejected even in release builds.
    let err = Qcow2Helper::create_cow_child_disk_unsynced(
        Path::new("relative/base.raw"),
        BackingFormat::Raw,
        &child,
        cluster_size,
    )
    .err()
    .unwrap();
    assert!(matches!(err, BoxliteError::Storage(_)));

    // Backing path exceeding cluster_size - 512 must be rejected.
    let long_backing = PathBuf::from("/".to_string() + &"a".repeat(cluster_size as usize));
    let err = Qcow2Helper::create_cow_child_disk_unsynced(
        &long_backing,
        BackingFormat::Raw,
        &child,
        cluster_size,
    )
    .err()
    .unwrap();
    assert!(matches!(err, BoxliteError::Storage(_)));

    // Oversized virtual_size overflowing L1 / refcount block must be rejected.
    let base = dir.path().join("base.raw");
    write_raw_disk(&base, cluster_size);
    let canonical_base = base.canonicalize().unwrap();
    let refcount_overflow_size =
        (cluster_size / 2) * (cluster_size / 8) * (cluster_size / 8) * cluster_size;
    for bad_size in [u64::MAX, refcount_overflow_size] {
        let err = Qcow2Helper::create_cow_child_disk_unsynced(
            &canonical_base,
            BackingFormat::Raw,
            &child,
            bad_size,
        )
        .err()
        .unwrap();
        assert!(matches!(err, BoxliteError::Storage(_)));
    }

    // Missing base disk must fail canonicalize() in create_cow_child_disk.
    let err = Qcow2Helper::create_cow_child_disk(
        &dir.path().join("missing-base.raw"),
        BackingFormat::Raw,
        &child,
        cluster_size,
    )
    .err()
    .unwrap();
    assert!(matches!(err, BoxliteError::Storage(_)));
}
