use super::*;
use tempfile::tempdir;

#[test]
fn failed_install_removes_links_and_concurrent_conflict_retains_only_the_winner() {
    let tmp = tempdir().unwrap();
    let cache = ImmutableCache::new(
        tmp.path().join("cache"),
        Database::open(&tmp.path().join("db")).unwrap(),
    );
    let key = ArtifactVersion {
        scope: "image:test".into(),
        version: "one".into(),
    };
    let directory = cache.directory(&key);
    fs::create_dir_all(&directory).unwrap();
    let first = tmp.path().join("a");
    let second = tmp.path().join("b");
    fs::write(&first, b"a").unwrap();
    fs::write(&second, b"b").unwrap();
    let obstacle = directory.join(hex::encode(Sha256::digest(b"b")));
    fs::create_dir(&obstacle).unwrap();
    let member = |path, role| StagedMember {
        path,
        role,
        format: "raw",
    };
    assert!(
        cache
            .publish(&key, &[member(&first, "disk"), member(&second, "memory")])
            .is_err()
    );
    assert!(cache.acquire(&key).unwrap().is_none());
    assert_eq!(fs::read_dir(&directory).unwrap().count(), 1);
    fs::remove_dir(obstacle).unwrap();
    let barrier = std::sync::Barrier::new(2);
    let mut success = 0;
    let submit = |path| {
        barrier.wait();
        cache.publish(&key, &[member(path, "disk")]).is_ok()
    };
    std::thread::scope(|s| {
        let a = s.spawn(|| submit(&first));
        let b = s.spawn(|| submit(&second));
        success = usize::from(a.join().unwrap()) + usize::from(b.join().unwrap());
    });
    assert_eq!(success, 1);
    assert_eq!(fs::read_dir(directory).unwrap().count(), 1);
    assert!(cache.acquire(&key).unwrap().is_some());
}

#[test]
fn version_conflicts_and_scope_isolation() {
    let tmp = tempdir().unwrap();
    let cache = ImmutableCache::new(
        tmp.path().join("immutable"),
        Database::open(&tmp.path().join("db")).unwrap(),
    );
    let key = ArtifactVersion {
        scope: "checkpoint:a".into(),
        version: "one".into(),
    };
    let source = tmp.path().join("source");
    fs::write(&source, b"first bytes").unwrap();
    let staged = |path| StagedMember {
        role: "disk",
        format: "qcow2",
        path,
    };
    let first = cache.publish(&key, &[staged(&source)]).unwrap();
    let path = first.path("disk").unwrap();
    let second = cache.publish(&key, &[staged(&source)]).unwrap();
    assert_eq!(path, second.path("disk").unwrap());
    let probe = File::open(path).unwrap();
    assert!(lock_file(&probe, libc::LOCK_EX | libc::LOCK_NB).is_err());
    drop(second);
    assert!(lock_file(&probe, libc::LOCK_EX | libc::LOCK_NB).is_err());
    let other = ArtifactVersion {
        scope: "checkpoint:b".into(),
        ..key.clone()
    };
    assert!(cache.acquire(&other).unwrap().is_none());
    let other_lease = cache.publish(&other, &[staged(&source)]).unwrap();
    assert_ne!(path, other_lease.path("disk").unwrap());
    drop(other_lease);
    drop(first);
    assert!(lock_file(&probe, libc::LOCK_EX | libc::LOCK_NB).is_ok());
    drop(probe);
    let conflict = tmp.path().join("conflict");
    fs::write(&conflict, b"new content").unwrap();
    assert!(
        cache
            .publish(&key, &[staged(&conflict)])
            .unwrap_err()
            .to_string()
            .contains("different content")
    );
    assert_eq!(
        fs::read(cache.acquire(&key).unwrap().unwrap().path("disk").unwrap()).unwrap(),
        b"first bytes"
    );
}

#[test]
fn multi_member_lease_rejects_missing_corrupt_and_symlink_files() {
    let tmp = tempdir().unwrap();
    let cache = ImmutableCache::new(
        tmp.path().join("immutable"),
        Database::open(&tmp.path().join("db")).unwrap(),
    );
    let key = ArtifactVersion {
        scope: "scope".into(),
        version: "version".into(),
    };
    let disk = tmp.path().join("a");
    let memory = tmp.path().join("b");
    fs::write(&disk, b"disk").unwrap();
    let input = [
        StagedMember {
            role: "disk",
            format: "qcow2",
            path: &disk,
        },
        StagedMember {
            role: "memory",
            format: "raw",
            path: &memory,
        },
    ];
    assert!(cache.publish(&key, &input).is_err());
    assert!(cache.acquire(&key).unwrap().is_none());
    fs::write(&memory, b"memory").unwrap();
    let lease = cache.publish(&key, &input).unwrap();
    let memory_path = lease.path("memory").unwrap().to_owned();
    drop(lease);
    fs::remove_file(&memory_path).unwrap();
    assert!(cache.acquire(&key).unwrap().is_none());
    std::os::unix::fs::symlink(&memory, &memory_path).unwrap();
    assert!(cache.acquire(&key).is_err());
    fs::remove_file(&memory_path).unwrap();
    drop(cache.publish(&key, &input).unwrap());
    fs::set_permissions(&memory_path, fs::Permissions::from_mode(0o600)).unwrap();
    fs::write(&memory_path, b"mutate").unwrap();
    fs::set_permissions(&memory_path, fs::Permissions::from_mode(0o400)).unwrap();
    assert!(
        cache
            .acquire(&key)
            .unwrap_err()
            .to_string()
            .contains("Digest mismatch")
    );
}
