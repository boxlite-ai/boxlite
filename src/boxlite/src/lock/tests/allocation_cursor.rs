use super::*;
use std::sync::atomic::Ordering;
use tempfile::TempDir;

#[test]
fn tmp_retained_allocations_scan_linear_work() {
    let temp = TempDir::new().unwrap();
    let manager = TmpFileLockManager::new(temp.path()).unwrap();
    const COUNT: u32 = 2_048;
    for id in 0..COUNT {
        assert_eq!(manager.reserve_next_id(), LockId(id));
    }
    let steps = manager.inner.scan_steps.load(Ordering::Relaxed);
    eprintln!("{COUNT} retained IDs visited {steps} occupied IDs");
    assert!(
        steps <= COUNT as usize,
        "{COUNT} retained IDs visited {steps} occupied IDs; expected linear work"
    );
}

#[test]
fn disk_retained_allocations_scan_linear_work() {
    let temp = TempDir::new().unwrap();
    let manager = FileLockManager::new(temp.path()).unwrap();
    const COUNT: u32 = 128;
    for id in 0..COUNT {
        assert_eq!(manager.allocate().unwrap(), LockId(id));
    }
    let steps = manager.scan_steps.load(Ordering::Relaxed);
    eprintln!("{COUNT} retained IDs visited {steps} occupied IDs");
    assert!(
        steps <= COUNT as usize,
        "{COUNT} retained IDs visited {steps} occupied IDs; expected linear work"
    );
}

fn manager_at(path: &Path, tmp: bool) -> Box<dyn LockManager> {
    if tmp {
        Box::new(TmpFileLockManager::new(path).unwrap())
    } else {
        Box::new(FileLockManager::new(path).unwrap())
    }
}

#[test]
fn automatic_ids_fill_lowest_holes_after_explicit_ids_and_release() {
    for tmp in [false, true] {
        let temp = TempDir::new().unwrap();
        let manager = manager_at(temp.path(), tmp);
        for id in [1, 5, u32::MAX] {
            manager.allocate_and_retrieve(LockId(id)).unwrap();
        }
        for id in [0, 2, 3, 4, 6] {
            assert_eq!(manager.allocate().unwrap(), LockId(id));
        }
        for id in [3, 0] {
            manager.free(LockId(id)).unwrap();
        }
        for id in [0, 3, 7] {
            assert_eq!(manager.allocate().unwrap(), LockId(id));
        }
        manager.free_all().unwrap();
        assert_eq!(manager.allocate().unwrap(), LockId(0));
        assert_eq!(manager.allocate().unwrap(), LockId(1));
        manager.clear_all_locks().unwrap();
        assert_eq!(manager.allocate().unwrap(), LockId(0));
    }
}

#[test]
fn reopened_managers_skip_existing_ids_and_reuse_lowest_holes() {
    for tmp in [false, true] {
        let temp = TempDir::new().unwrap();
        {
            let manager = manager_at(temp.path(), tmp);
            for id in [0, 2, u32::MAX] {
                manager.allocate_and_retrieve(LockId(id)).unwrap();
            }
        }
        let manager = manager_at(temp.path(), tmp);
        assert_eq!(manager.allocated_count().unwrap(), 3);
        for id in [1, 3, 4] {
            assert_eq!(manager.allocate().unwrap(), LockId(id));
        }
        manager.free(LockId(0)).unwrap();
        assert_eq!(manager.allocate().unwrap(), LockId(0));
    }
}

#[test]
fn foreign_files_still_reject_allocation_without_skipping_the_id() {
    for tmp in [false, true] {
        let temp = TempDir::new().unwrap();
        let manager = manager_at(temp.path(), tmp);
        assert_eq!(manager.allocate().unwrap(), LockId(0));
        let peer = manager_at(temp.path(), tmp);
        assert_eq!(peer.allocate().unwrap(), LockId(1));
        for _ in 0..2 {
            assert!(matches!(manager.allocate(), Err(BoxliteError::Internal(_))));
            assert_eq!(manager.allocated_count().unwrap(), 1);
            assert!(temp.path().join("1").is_file());
        }
        peer.free(LockId(1)).unwrap();
        assert_eq!(manager.allocate().unwrap(), LockId(1));
    }
}

#[test]
fn failed_free_keeps_the_released_id_as_the_next_candidate() {
    for tmp in [false, true] {
        let temp = TempDir::new().unwrap();
        let manager = manager_at(temp.path(), tmp);
        for id in 0..3 {
            assert_eq!(manager.allocate().unwrap(), LockId(id));
        }
        // A directory at the lock path makes unlink fail after set removal.
        let path = temp.path().join("0");
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(matches!(
            manager.free(LockId(0)),
            Err(BoxliteError::Storage(_))
        ));
        assert_eq!(manager.allocated_count().unwrap(), 2);
        assert!(manager.allocate().is_err());
        assert!(path.is_dir());
        fs::remove_dir(&path).unwrap();
        assert_eq!(manager.allocate().unwrap(), LockId(0));
    }
}

#[test]
fn delayed_rollback_rewinds_past_later_successful_reservations() {
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::sync::{Barrier, atomic::AtomicBool};
    use std::thread;

    for explicit in [false, true] {
        for panic in [false, true] {
            let temp = TempDir::new().unwrap();
            let entered = Arc::new(Barrier::new(2));
            let resume = Arc::new(Barrier::new(2));
            let manager = TmpFileLockManager::new(temp.path())
                .unwrap()
                .with_create_hook({
                    let entered = entered.clone();
                    let resume = resume.clone();
                    let first = AtomicBool::new(true);
                    move || {
                        if first.swap(false, Ordering::Relaxed) {
                            entered.wait();
                            resume.wait();
                            assert!(!panic, "injected creation panic");
                            return Err(std::io::Error::other("injected creation failure"));
                        }
                        Ok(())
                    }
                });
            thread::scope(|scope| {
                let failed = scope.spawn(|| {
                    catch_unwind(AssertUnwindSafe(|| {
                        if explicit {
                            manager
                                .allocate_and_retrieve(LockId(0))
                                .map(|lock| lock.id())
                        } else {
                            manager.allocate()
                        }
                    }))
                });
                entered.wait();
                let later = manager.allocate();
                resume.wait();
                let result = failed.join().unwrap();
                assert_eq!(later.unwrap(), LockId(1));
                if panic {
                    assert!(result.is_err());
                } else {
                    assert!(result.unwrap().is_err());
                }
            });
            assert_eq!(manager.allocated_count().unwrap(), 1);
            assert_eq!(manager.allocate().unwrap(), LockId(0));
            assert_eq!(manager.allocate().unwrap(), LockId(2));
        }
    }
}
