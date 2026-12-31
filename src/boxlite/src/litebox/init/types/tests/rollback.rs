use super::*;

#[tokio::test]
async fn watcher_registration_rollback_stops_detached_shim_after_vm_handoff() {
    let home = tempfile::tempdir_in("/tmp").unwrap();
    let runtime = crate::runtime::rt_impl::RuntimeImpl::new_for_test(crate::BoxliteOptions {
        home_dir: home.path().into(),
        ..Default::default()
    })
    .unwrap();
    let bx = runtime
        .create(
            crate::BoxOptions {
                detach: true,
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    let id = bx.id().clone();
    let (mut shim, vm) = crate::vmm::controller::stand_in_shim(
        &runtime.layout.box_layout(id.as_str(), false).unwrap(),
        &id,
        crate::vmm::VmmKind::Libkrun,
    );
    let mut state = runtime.box_manager.update_box(&id).unwrap();
    state.mark_started();
    state.status = crate::litebox::BoxStatus::Running;
    state.pid = Some(shim.id());
    runtime.box_manager.save_box(&id, &state).unwrap();
    let mut guard = CleanupGuard::new(runtime.clone(), id.clone());
    guard.set_vm(vm);
    // The live state keeps its own clone of the handle the guard rolls back.
    let _live_vm = guard.vm().unwrap().clone();
    guard.set_last_error(&BoxliteError::Internal(
        "watcher executor unavailable".into(),
    ));
    let pid = shim.id();
    drop(guard);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let failed = runtime
            .box_manager
            .update_box(&id)
            .is_ok_and(|s| s.status == crate::litebox::BoxStatus::Failed);
        if failed && !crate::util::is_process_alive(pid) {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let stopped = matches!(
        shim.try_wait(),
        Err(ref e) if e.raw_os_error() == Some(libc::ECHILD)
    );
    if !stopped {
        let _ = shim.kill();
        let _ = shim.wait();
    }
    assert!(stopped, "detached shim survived the armed guard");
    assert_eq!(
        runtime.box_manager.update_box(&id).unwrap().status,
        crate::litebox::BoxStatus::Failed
    );
}

#[test]
fn cleanup_guard_drop_syncs_cached_box_state_to_failed() {
    use crate::litebox::config::ContainerRuntimeConfig;
    use crate::runtime::options::{BoxOptions, BoxliteOptions, RootfsSpec};
    use crate::runtime::rt_impl::RuntimeImpl;
    use crate::runtime::types::{BoxState, BoxStatus, ContainerID};
    use crate::vmm::VmmKind;
    use chrono::Utc;

    let tmp = tempfile::tempdir().expect("create tempdir");
    let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: tmp.path().to_path_buf(),
        ..Default::default()
    })
    .expect("create runtime");

    let box_id = BoxID::parse("01HJK4TNRPQSXYZ8WM6NCVT9CG2").unwrap();
    let config = BoxConfig {
        id: box_id.clone(),
        name: None,
        created_at: Utc::now(),
        container: ContainerRuntimeConfig {
            id: ContainerID::new(),
        },
        options: BoxOptions {
            rootfs: RootfsSpec::Image("test:latest".to_string()),
            ..Default::default()
        },
        engine_kind: VmmKind::Libkrun,
        box_home: PathBuf::from("/tmp/box-sync"),
    };
    let initial_state = BoxState::new();
    runtime
        .box_manager
        .add_box(&config, &initial_state)
        .expect("seed Configured box");

    let cached_state = std::sync::Arc::new(parking_lot::RwLock::new(initial_state));
    let err = BoxliteError::Stopped("Container start cancelled".to_string());
    let err_display = err.to_string();

    {
        let mut guard = CleanupGuard::new(runtime.clone(), box_id.clone());
        guard.set_box_state(std::sync::Arc::clone(&cached_state));
        guard.set_last_error(&err);
    }

    let cached = cached_state.read();
    assert_eq!(cached.status, BoxStatus::Failed);
    assert!(
        cached
            .error_reason
            .as_deref()
            .is_some_and(|reason| reason.contains(&err_display)),
        "cached error_reason should contain {err_display:?}, got {:?}",
        cached.error_reason
    );

    let persisted = runtime.box_manager.update_box(&box_id).unwrap();
    assert_eq!(persisted.status, BoxStatus::Failed);
}

fn spawn_sigterm_ignoring_child() -> std::process::Child {
    use std::io::Read;

    let mut child = std::process::Command::new("sh")
        .args(["-c", "trap '' TERM; printf ready; exec sleep 60"])
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("spawn sigterm-ignoring child");
    let mut ready = [0u8; 5];
    child
        .stdout
        .as_mut()
        .expect("piped stdout")
        .read_exact(&mut ready)
        .expect("wait for trap readiness");
    assert_eq!(&ready, b"ready");
    child
}

/// Returns true only when `waitid(P_PID, pid, WEXITED | WNOHANG | WNOWAIT)`
/// reports `ECHILD`, proving production code actually reaped the child without
/// this probe reaping a zombie or racing with `try_reap_or_gone()`.
fn is_reaped_echild(pid: u32) -> bool {
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    let ret = unsafe {
        libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    ret == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ECHILD)
}

#[tokio::test(flavor = "current_thread")]
async fn cleanup_async_does_not_block_current_thread_worker() {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };

    let home = tempfile::tempdir_in("/tmp").unwrap();
    let runtime = crate::runtime::rt_impl::RuntimeImpl::new_for_test(crate::BoxliteOptions {
        home_dir: home.path().into(),
        ..Default::default()
    })
    .unwrap();
    let bx = runtime
        .create(
            crate::BoxOptions {
                detach: true,
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    let id = bx.id().clone();
    let mut child = spawn_sigterm_ignoring_child();
    let pid = child.id();

    let mut state = runtime.box_manager.update_box(&id).unwrap();
    let lock_id = state.lock_id.expect("box should have lock_id");
    let locker = runtime.lock_manager.retrieve(lock_id).unwrap();
    let op_lock = crate::lock::OwnedLockGuard::new_async(Arc::clone(&locker)).await;
    state.mark_started();
    state.status = crate::litebox::BoxStatus::Running;
    state.pid = Some(pid);
    runtime.box_manager.save_box(&id, &state).unwrap();
    let cached_state = Arc::new(parking_lot::RwLock::new(state));

    let mut guard = CleanupGuard::new(runtime.clone(), id.clone());
    guard.set_operation_lock(op_lock);
    guard.set_vm(crate::vmm::controller::attach_stand_in_shim(
        &child,
        &runtime.layout.box_layout(id.as_str(), false).unwrap(),
        &id,
        crate::vmm::VmmKind::Libkrun,
    ));
    guard.set_box_state(Arc::clone(&cached_state));
    guard.set_last_error(&BoxliteError::Internal("simulated boot timeout".into()));

    let ticks = Arc::new(AtomicUsize::new(0));
    let done = Arc::new(AtomicBool::new(false));
    let ticker = tokio::spawn({
        let ticks = Arc::clone(&ticks);
        let done = Arc::clone(&done);
        async move {
            while !done.load(Ordering::Relaxed) {
                tokio::time::sleep(Duration::from_millis(10)).await;
                ticks.fetch_add(1, Ordering::SeqCst);
            }
        }
    });

    guard.cleanup().await;
    let ticks_during_cleanup = ticks.load(Ordering::SeqCst);
    done.store(true, Ordering::Relaxed);
    let _ = ticker.await;

    let reaped = is_reaped_echild(pid);
    if !reaped {
        let _ = child.kill();
    }
    let _ = child.wait();

    assert!(
        ticks_during_cleanup >= 20,
        "cleanup().await must not block the single-threaded Tokio worker (ticks={ticks_during_cleanup})"
    );
    assert!(
        reaped,
        "sigterm-ignoring child must be killed by SIGKILL and reaped (ECHILD)"
    );
    assert_eq!(
        cached_state.read().status,
        crate::litebox::BoxStatus::Failed
    );
    assert_eq!(
        runtime.box_manager.update_box(&id).unwrap().status,
        crate::litebox::BoxStatus::Failed
    );

    // Calling cleanup again and dropping must be idempotent no-ops (guard disarmed).
    guard.cleanup().await;
    drop(guard);
    assert_eq!(
        runtime.runtime_metrics.boxes_failed.load(Ordering::Relaxed),
        1,
        "disarmed guard must not double-count failures"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn cleanup_guard_drop_offloads_without_blocking_current_thread_worker() {
    use std::sync::{Arc, atomic::Ordering};

    let home = tempfile::tempdir_in("/tmp").unwrap();
    let runtime = crate::runtime::rt_impl::RuntimeImpl::new_for_test(crate::BoxliteOptions {
        home_dir: home.path().into(),
        ..Default::default()
    })
    .unwrap();
    let bx = runtime
        .create(
            crate::BoxOptions {
                detach: true,
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    let id = bx.id().clone();
    let mut child = spawn_sigterm_ignoring_child();
    let pid = child.id();

    let mut state = runtime.box_manager.update_box(&id).unwrap();
    let lock_id = state.lock_id.expect("box should have lock_id");
    let locker = runtime.lock_manager.retrieve(lock_id).unwrap();
    let op_lock = crate::lock::OwnedLockGuard::new_async(Arc::clone(&locker)).await;
    state.mark_started();
    state.status = crate::litebox::BoxStatus::Running;
    state.pid = Some(pid);
    runtime.box_manager.save_box(&id, &state).unwrap();
    let cached_state = Arc::new(parking_lot::RwLock::new(state));

    let mut guard = CleanupGuard::new(runtime.clone(), id.clone());
    guard.set_operation_lock(op_lock);
    guard.set_vm(crate::vmm::controller::attach_stand_in_shim(
        &child,
        &runtime.layout.box_layout(id.as_str(), false).unwrap(),
        &id,
        crate::vmm::VmmKind::Libkrun,
    ));
    guard.set_box_state(Arc::clone(&cached_state));
    guard.set_last_error(&BoxliteError::Internal("cancelled future".into()));

    let drop_start = std::time::Instant::now();
    drop(guard);
    let drop_elapsed = drop_start.elapsed();
    assert!(
        drop_elapsed < Duration::from_millis(50),
        "Drop must offload cleanup without blocking the Tokio worker (elapsed={drop_elapsed:?})"
    );

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut reaped = false;
    loop {
        if is_reaped_echild(pid) {
            reaped = true;
        }
        let failed = cached_state.read().status == crate::litebox::BoxStatus::Failed;
        let lock_released = crate::lock::LockGuard::try_new(locker.as_ref()).is_some();
        if reaped && failed && lock_released {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    if !reaped {
        let _ = child.kill();
    }
    let _ = child.wait();

    assert!(
        reaped,
        "background Drop cleanup must terminate and reap the process (ECHILD)"
    );
    assert_eq!(
        cached_state.read().status,
        crate::litebox::BoxStatus::Failed
    );
    assert_eq!(
        runtime.box_manager.update_box(&id).unwrap().status,
        crate::litebox::BoxStatus::Failed
    );
    assert_eq!(
        runtime.runtime_metrics.boxes_failed.load(Ordering::Relaxed),
        1
    );
    assert!(
        crate::lock::LockGuard::try_new(locker.as_ref()).is_some(),
        "op_lock must be released after Drop cleanup"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn cleanup_async_cancelled_during_graceful_wait_still_kills_reaps_and_marks_failed() {
    use std::sync::{Arc, atomic::Ordering};

    let home = tempfile::tempdir_in("/tmp").unwrap();
    let runtime = crate::runtime::rt_impl::RuntimeImpl::new_for_test(crate::BoxliteOptions {
        home_dir: home.path().into(),
        ..Default::default()
    })
    .unwrap();
    let bx = runtime
        .create(
            crate::BoxOptions {
                detach: true,
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    let id = bx.id().clone();
    let mut child = spawn_sigterm_ignoring_child();
    let pid = child.id();

    let mut state = runtime.box_manager.update_box(&id).unwrap();
    let lock_id = state.lock_id.expect("box should have lock_id");
    let locker = runtime.lock_manager.retrieve(lock_id).unwrap();
    let op_lock = crate::lock::OwnedLockGuard::new_async(Arc::clone(&locker)).await;
    state.mark_started();
    state.status = crate::litebox::BoxStatus::Running;
    state.pid = Some(pid);
    runtime.box_manager.save_box(&id, &state).unwrap();
    let cached_state = Arc::new(parking_lot::RwLock::new(state));

    let mut guard = CleanupGuard::new(runtime.clone(), id.clone());
    guard.set_operation_lock(op_lock);
    guard.set_vm(crate::vmm::controller::attach_stand_in_shim(
        &child,
        &runtime.layout.box_layout(id.as_str(), false).unwrap(),
        &id,
        crate::vmm::VmmKind::Libkrun,
    ));
    guard.set_box_state(Arc::clone(&cached_state));
    guard.set_last_error(&BoxliteError::Internal("cancelled mid-cleanup".into()));

    // Cancel cleanup().await while it is polling SIGTERM exit.
    let timed_out = tokio::time::timeout(Duration::from_millis(200), guard.cleanup()).await;
    assert!(
        timed_out.is_err(),
        "cleanup().await should still be waiting for SIGTERM-ignoring child at 200ms"
    );

    let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    let mut reaped = false;
    loop {
        if is_reaped_echild(pid) {
            reaped = true;
        }
        let failed = cached_state.read().status == crate::litebox::BoxStatus::Failed
            && runtime
                .box_manager
                .update_box(&id)
                .is_ok_and(|s| s.status == crate::litebox::BoxStatus::Failed);
        let lock_released = crate::lock::LockGuard::try_new(locker.as_ref()).is_some();
        if reaped && failed && lock_released {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    if !reaped {
        let _ = child.kill();
    }
    let _ = child.wait();

    assert!(
        reaped,
        "cancelling cleanup().await must still kill and reap the child via CleanupPayload::drop"
    );
    assert_eq!(
        cached_state.read().status,
        crate::litebox::BoxStatus::Failed
    );
    assert_eq!(
        runtime.box_manager.update_box(&id).unwrap().status,
        crate::litebox::BoxStatus::Failed
    );
    assert_eq!(
        runtime.runtime_metrics.boxes_failed.load(Ordering::Relaxed),
        1
    );
    assert!(
        crate::lock::LockGuard::try_new(locker.as_ref()).is_some(),
        "op_lock must be released after Drop cleanup"
    );
}

#[test]
fn cleanup_guard_drop_completes_after_tokio_runtime_shutdown() {
    // Covers both:
    // 1. drop(guard) right before Runtime::drop cancels the spawned cleanup task;
    // 2. a spawned task holding an armed guard dropped BY Runtime::drop itself
    //    (when OwnedTasks.closed == true causes handle.spawn to drop unpolled).
    let home = tempfile::tempdir_in("/tmp").unwrap();
    let runtime = crate::runtime::rt_impl::RuntimeImpl::new_for_test(crate::BoxliteOptions {
        home_dir: home.path().into(),
        ..Default::default()
    })
    .unwrap();

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();

    let (id1, mut child1, pid1, id2, mut child2, pid2) = rt.block_on(async {
        let bx1 = runtime
            .create(
                crate::BoxOptions {
                    detach: true,
                    ..Default::default()
                },
                None,
            )
            .await
            .unwrap();
        let id1 = bx1.id().clone();
        let child1 = spawn_sigterm_ignoring_child();
        let pid1 = child1.id();

        let bx2 = runtime
            .create(
                crate::BoxOptions {
                    detach: true,
                    ..Default::default()
                },
                None,
            )
            .await
            .unwrap();
        let id2 = bx2.id().clone();
        let child2 = spawn_sigterm_ignoring_child();
        let pid2 = child2.id();

        let mut guard1 = CleanupGuard::new(runtime.clone(), id1.clone());
        guard1.set_vm(crate::vmm::controller::attach_stand_in_shim(
            &child1,
            &runtime.layout.box_layout(id1.as_str(), false).unwrap(),
            &id1,
            crate::vmm::VmmKind::Libkrun,
        ));
        guard1.set_last_error(&BoxliteError::Internal(
            "dropped before runtime drop".into(),
        ));
        drop(guard1);

        let mut guard2 = CleanupGuard::new(runtime.clone(), id2.clone());
        guard2.set_vm(crate::vmm::controller::attach_stand_in_shim(
            &child2,
            &runtime.layout.box_layout(id2.as_str(), false).unwrap(),
            &id2,
            crate::vmm::VmmKind::Libkrun,
        ));
        guard2.set_last_error(&BoxliteError::Internal(
            "dropped during runtime drop".into(),
        ));
        tokio::spawn(async move {
            let _keep_armed = guard2;
            std::future::pending::<()>().await;
        });
        tokio::task::yield_now().await;

        (id1, child1, pid1, id2, child2, pid2)
    });

    // Immediately shut down the Tokio runtime so spawned cleanup futures are
    // cancelled/dropped unpolled and must complete on dedicated OS threads.
    drop(rt);

    let deadline = std::time::Instant::now() + Duration::from_secs(6);
    let mut reaped1 = false;
    let mut reaped2 = false;
    loop {
        if !reaped1 && is_reaped_echild(pid1) {
            reaped1 = true;
        }
        if !reaped2 && is_reaped_echild(pid2) {
            reaped2 = true;
        }
        let failed1 = runtime
            .box_manager
            .update_box(&id1)
            .is_ok_and(|s| s.status == crate::litebox::BoxStatus::Failed);
        let failed2 = runtime
            .box_manager
            .update_box(&id2)
            .is_ok_and(|s| s.status == crate::litebox::BoxStatus::Failed);
        if reaped1 && reaped2 && failed1 && failed2 {
            break;
        }
        if std::time::Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }

    if !reaped1 {
        let _ = child1.kill();
    }
    let _ = child1.wait();
    if !reaped2 {
        let _ = child2.kill();
    }
    let _ = child2.wait();

    assert!(
        reaped1,
        "guard dropped before Runtime::drop must still kill and reap child"
    );
    assert!(
        reaped2,
        "guard dropped inside Runtime::drop (OwnedTasks.closed) must still kill and reap child"
    );
    assert_eq!(
        runtime.box_manager.update_box(&id1).unwrap().status,
        crate::litebox::BoxStatus::Failed
    );
    assert_eq!(
        runtime.box_manager.update_box(&id2).unwrap().status,
        crate::litebox::BoxStatus::Failed
    );
}

#[tokio::test(flavor = "current_thread")]
async fn cancel_and_immediate_retry_does_not_deadlock() {
    use std::sync::{Arc, atomic::Ordering};

    let home = tempfile::tempdir_in("/tmp").unwrap();
    let runtime = crate::runtime::rt_impl::RuntimeImpl::new_for_test(crate::BoxliteOptions {
        home_dir: home.path().into(),
        ..Default::default()
    })
    .unwrap();
    let bx = runtime
        .create(
            crate::BoxOptions {
                detach: true,
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    let id = bx.id().clone();

    let initial_state = runtime.box_manager.update_box(&id).unwrap();
    let lock_id = initial_state.lock_id.expect("box should have lock_id");
    let cached_state = Arc::new(parking_lot::RwLock::new(initial_state));
    let locker = runtime.lock_manager.retrieve(lock_id).unwrap();

    // Start #1 acquires the per-box lifecycle lock.
    let op_lock = crate::lock::OwnedLockGuard::new_async(Arc::clone(&locker)).await;

    let mut old_child = spawn_sigterm_ignoring_child();
    let old_pid = old_child.id();

    let mut guard = CleanupGuard::new(runtime.clone(), id.clone());
    guard.set_box_state(Arc::clone(&cached_state));
    guard.set_operation_lock(op_lock);
    guard.set_vm(crate::vmm::controller::attach_stand_in_shim(
        &old_child,
        &runtime.layout.box_layout(id.as_str(), false).unwrap(),
        &id,
        crate::vmm::VmmKind::Libkrun,
    ));
    guard.set_last_error(&BoxliteError::Internal(
        "cancelled during READY wait".into(),
    ));

    // Start #1 is cancelled during READY wait; guard drops and transfers
    // op_lock into background cleanup.
    drop(guard);

    // Immediate retry for the SAME box acquires op_lock. Under the
    // transferred-owner design, cleanup never re-acquires any lock so AB-BA
    // deadlock is impossible.
    let retry = tokio::time::timeout(Duration::from_secs(6), async {
        let retry_op_lock = crate::lock::OwnedLockGuard::new_async(Arc::clone(&locker)).await;
        let observed_db_status = runtime.box_manager.update_box(&id).unwrap().status;
        let observed_cached_status = cached_state.read().status;
        let observed_old_reaped = is_reaped_echild(old_pid);
        drop(retry_op_lock);
        (
            observed_db_status,
            observed_cached_status,
            observed_old_reaped,
        )
    })
    .await;

    let (observed_db_status, observed_cached_status, observed_old_reaped) = match retry {
        Ok(tuple) => tuple,
        Err(_) => {
            let _ = old_child.kill();
            let _ = old_child.wait();
            panic!("retry deadlocked waiting for op_lock after cancelled start");
        }
    };

    if !observed_old_reaped {
        let _ = old_child.kill();
    }
    let _ = old_child.wait();

    assert!(
        observed_old_reaped,
        "old VM process must already be reaped before retry acquires op_lock"
    );
    assert_eq!(
        observed_db_status,
        crate::litebox::BoxStatus::Failed,
        "DB must already reflect Failed before retry acquires op_lock"
    );
    assert_eq!(
        observed_cached_status,
        crate::litebox::BoxStatus::Failed,
        "cached state must already reflect Failed before retry acquires op_lock"
    );
    assert!(crate::lock::LockGuard::try_new(locker.as_ref()).is_some());
    assert_eq!(
        runtime.runtime_metrics.boxes_failed.load(Ordering::Relaxed),
        1
    );
}

#[tokio::test(flavor = "current_thread")]
async fn cleanup_async_cancelled_during_spawn_blocking_finish_stop_retains_op_lock_until_complete()
{
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    };

    struct SlowFinishStopHandler {
        entered_tx: Mutex<Option<mpsc::Sender<()>>>,
        release_rx: Mutex<Option<mpsc::Receiver<()>>>,
        finish_done: Arc<AtomicBool>,
    }

    impl crate::vmm::controller::VmmHandler for SlowFinishStopHandler {
        fn stop(&mut self) -> BoxliteResult<()> {
            self.finish_stop()
        }
        fn request_graceful_stop(&mut self) -> BoxliteResult<Option<bool>> {
            // Immediately enter Phase 2 (`spawn_blocking` -> `finish_stop`).
            Ok(Some(true))
        }
        fn finish_stop(&mut self) -> BoxliteResult<()> {
            if let Some(tx) = self.entered_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            if let Some(rx) = self.release_rx.lock().unwrap().take() {
                let _ = rx.recv_timeout(Duration::from_secs(5));
            }
            self.finish_done.store(true, Ordering::SeqCst);
            Ok(())
        }
        fn metrics(&self) -> BoxliteResult<crate::vmm::controller::VmmMetrics> {
            Ok(crate::vmm::controller::VmmMetrics::default())
        }
        fn is_running(&self) -> bool {
            !self.finish_done.load(Ordering::SeqCst)
        }
        fn pid(&self) -> u32 {
            1
        }
    }

    let home = tempfile::tempdir_in("/tmp").unwrap();
    let runtime = crate::runtime::rt_impl::RuntimeImpl::new_for_test(crate::BoxliteOptions {
        home_dir: home.path().into(),
        ..Default::default()
    })
    .unwrap();
    let bx = runtime
        .create(
            crate::BoxOptions {
                detach: true,
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    let id = bx.id().clone();

    let initial_state = runtime.box_manager.update_box(&id).unwrap();
    let lock_id = initial_state.lock_id.expect("box should have lock_id");
    let cached_state = Arc::new(parking_lot::RwLock::new(initial_state));
    let locker = runtime.lock_manager.retrieve(lock_id).unwrap();

    let op_lock = crate::lock::OwnedLockGuard::new_async(Arc::clone(&locker)).await;

    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let finish_done = Arc::new(AtomicBool::new(false));

    let mut guard = CleanupGuard::new(runtime.clone(), id.clone());
    guard.set_box_state(Arc::clone(&cached_state));
    guard.set_operation_lock(op_lock);
    guard.set_handler(Box::new(SlowFinishStopHandler {
        entered_tx: Mutex::new(Some(entered_tx)),
        release_rx: Mutex::new(Some(release_rx)),
        finish_done: Arc::clone(&finish_done),
    }));
    guard.set_last_error(&BoxliteError::Internal(
        "cancelled while finish_stop running".into(),
    ));

    let cleanup_task = tokio::spawn(async move {
        guard.cleanup().await;
    });

    // Wait until `spawn_blocking` has entered `finish_stop()`.
    tokio::task::spawn_blocking(move || {
        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("finish_stop must be entered on blocking pool");
    })
    .await
    .unwrap();

    // Cancel explicit `cleanup().await` right after `spawn_blocking` started.
    cleanup_task.abort();
    assert!(
        cleanup_task.await.unwrap_err().is_cancelled(),
        "aborted cleanup task must exit via cancellation"
    );

    // While `finish_stop` is still in flight on the blocking pool, `op_lock` must
    // remain held so no retry can start a new VM or commit `Running` ahead of
    // `persist_failed_state`.
    assert!(
        crate::lock::LockGuard::try_new(locker.as_ref()).is_none(),
        "op_lock must remain held by the in-flight spawn_blocking cleanup task"
    );
    assert_eq!(
        runtime.box_manager.update_box(&id).unwrap().status,
        crate::litebox::BoxStatus::Configured
    );

    // An immediate retry attempting to acquire `op_lock` must stay blocked while
    // `finish_stop` is still running.
    let locker_for_retry = Arc::clone(&locker);
    let mut retry_lock_fut = Box::pin(crate::lock::OwnedLockGuard::new_async(locker_for_retry));
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut retry_lock_fut)
            .await
            .is_err(),
        "retry must not acquire op_lock before finish_stop + persist_failed_state complete"
    );

    // Allow `finish_stop` to finish.
    release_tx.send(()).unwrap();

    // Retry now acquires `op_lock` only AFTER finish_stop and Failed
    // persistence have both completed.
    let retry_lock = tokio::time::timeout(Duration::from_secs(2), retry_lock_fut)
        .await
        .expect("retry should acquire op_lock promptly once blocking cleanup completes");

    assert!(
        finish_done.load(Ordering::SeqCst),
        "finish_stop must have completed before op_lock was released"
    );
    assert_eq!(
        cached_state.read().status,
        crate::litebox::BoxStatus::Failed
    );
    assert_eq!(
        runtime.box_manager.update_box(&id).unwrap().status,
        crate::litebox::BoxStatus::Failed
    );
    drop(retry_lock);
    assert_eq!(
        runtime.runtime_metrics.boxes_failed.load(Ordering::Relaxed),
        1
    );
}

#[tokio::test(flavor = "current_thread")]
async fn cancelled_start_blocks_concurrent_remove_until_cleanup_finishes_reap_and_failed() {
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    };

    struct GatedReapTrackingShim {
        inner: crate::vmm::controller::ShimHandler,
        entered_tx: Mutex<Option<mpsc::Sender<()>>>,
        release_rx: Mutex<Option<mpsc::Receiver<()>>>,
        finish_stop_completed: Arc<AtomicBool>,
    }

    impl crate::vmm::controller::VmmHandler for GatedReapTrackingShim {
        fn stop(&mut self) -> BoxliteResult<()> {
            if let Some(tx) = self.entered_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            if let Some(rx) = self.release_rx.lock().unwrap().take() {
                let _ = rx.recv_timeout(Duration::from_secs(5));
            }
            let res = self.inner.stop();
            self.finish_stop_completed.store(true, Ordering::SeqCst);
            res
        }
        fn request_graceful_stop(&mut self) -> BoxliteResult<Option<bool>> {
            self.inner.request_graceful_stop()
        }
        fn poll_stopped(&mut self) -> BoxliteResult<bool> {
            self.inner.poll_stopped()
        }
        fn finish_stop(&mut self) -> BoxliteResult<()> {
            if let Some(tx) = self.entered_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            if let Some(rx) = self.release_rx.lock().unwrap().take() {
                let _ = rx.recv_timeout(Duration::from_secs(5));
            }
            let res = self.inner.finish_stop();
            self.finish_stop_completed.store(true, Ordering::SeqCst);
            res
        }
        fn metrics(&self) -> BoxliteResult<crate::vmm::controller::VmmMetrics> {
            self.inner.metrics()
        }
        fn is_running(&self) -> bool {
            self.inner.is_running()
        }
        fn pid(&self) -> u32 {
            self.inner.pid()
        }
    }

    let home = tempfile::tempdir_in("/tmp").unwrap();
    let runtime = crate::runtime::rt_impl::RuntimeImpl::new_for_test(crate::BoxliteOptions {
        home_dir: home.path().into(),
        ..Default::default()
    })
    .unwrap();
    let bx = runtime
        .create(
            crate::BoxOptions {
                detach: true,
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    let id = bx.id().clone();

    let initial_state = runtime.box_manager.update_box(&id).unwrap();
    let lock_id = initial_state.lock_id.expect("box should have lock_id");
    let cached_state = Arc::new(parking_lot::RwLock::new(initial_state));
    let locker = runtime.lock_manager.retrieve(lock_id).unwrap();

    let mut child = std::process::Command::new("sleep")
        .arg("60")
        .spawn()
        .unwrap();
    let pid = child.id();

    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let finish_stop_completed = Arc::new(AtomicBool::new(false));

    let op_lock = crate::lock::OwnedLockGuard::new_async(Arc::clone(&locker)).await;
    let mut guard = CleanupGuard::new(runtime.clone(), id.clone());
    guard.set_box_state(Arc::clone(&cached_state));
    guard.set_operation_lock(op_lock);
    guard.set_handler(Box::new(GatedReapTrackingShim {
        inner: crate::vmm::controller::ShimHandler::from_pid(pid, id.clone()),
        entered_tx: Mutex::new(Some(entered_tx)),
        release_rx: Mutex::new(Some(release_rx)),
        finish_stop_completed: Arc::clone(&finish_stop_completed),
    }));
    guard.set_last_error(&BoxliteError::Internal("cancelled before remove".into()));

    // Cancel start; background cleanup retains op_lock.
    drop(guard);

    // Wait until background cleanup is paused inside finish_stop (before reap_box).
    tokio::task::spawn_blocking(move || {
        entered_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("background cleanup must reach finish_stop");
    })
    .await
    .unwrap();

    // Concurrent remove() while cleanup is in flight must see op_lock held and
    // refuse removal instead of deleting the DB row mid-cleanup.
    let remove_err = runtime
        .remove_box(&id, true)
        .expect_err("concurrent remove must fail while cleanup holds op_lock");
    assert!(
        matches!(remove_err, BoxliteError::InvalidState(ref msg) if msg.contains("operation in progress")),
        "expected operation-in-progress error, got {remove_err:?}"
    );
    assert!(
        runtime.box_manager.has_box(&id).unwrap(),
        "box record must not be deleted while cleanup holds op_lock"
    );

    // Unblock cleanup so finish_stop (reap_box) + Failed persistence complete.
    release_tx.send(()).unwrap();

    // Acquiring op_lock waits until cleanup finishes and releases it last.
    let after_cleanup_lock = tokio::time::timeout(
        Duration::from_secs(3),
        crate::lock::OwnedLockGuard::new_async(Arc::clone(&locker)),
    )
    .await
    .expect("cleanup must release op_lock after finishing");

    let reaped = is_reaped_echild(pid);
    if !reaped {
        let _ = child.kill();
    }
    let _ = child.wait();

    assert!(
        finish_stop_completed.load(Ordering::SeqCst),
        "cleanup must complete finish_stop/reap_box and never skip it"
    );
    assert!(reaped, "child process must be reaped by cleanup");
    assert_eq!(
        cached_state.read().status,
        crate::litebox::BoxStatus::Failed
    );
    assert_eq!(
        runtime.box_manager.update_box(&id).unwrap().status,
        crate::litebox::BoxStatus::Failed
    );

    // Once op_lock is released, subsequent remove() succeeds cleanly.
    drop(after_cleanup_lock);
    runtime
        .remove_box(&id, false)
        .expect("remove after cleanup completes must succeed");
    assert!(!runtime.box_manager.has_box(&id).unwrap());
}

#[test]
fn shim_handler_from_spawned_two_phase_stop_reaps_and_is_idempotent() {
    use crate::vmm::controller::{ShimHandler, SpawnedChild, SpawnedShim, VmmHandler};

    let box_id = BoxID::parse("01HJK4TNRPQSXYZ8WM6NCVT9CG3").unwrap();
    let child = std::process::Command::new("sleep")
        .arg("60")
        .spawn()
        .expect("spawn sleep child");
    let pid = child.id();

    let mut handler = ShimHandler::from_spawned(
        SpawnedShim {
            child: SpawnedChild::Std(child),
            keepalive: None,
        },
        box_id.clone(),
    );

    let initial = handler
        .request_graceful_stop()
        .expect("request_graceful_stop must succeed");
    assert!(
        matches!(initial, Some(false) | Some(true)),
        "ShimHandler must support two-phase stop, got {initial:?}"
    );

    if initial == Some(false) {
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let mut exited = false;
        while std::time::Instant::now() < deadline {
            if handler.poll_stopped().expect("poll_stopped must succeed") {
                exited = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(exited, "sleep child must exit promptly on SIGTERM");
    }

    // Reaped during request_graceful_stop / poll_stopped itself (not zombie),
    // and self.stopped is already set so subsequent calls never re-signal PID.
    assert!(
        is_reaped_echild(pid),
        "two-phase stop must reap SpawnedChild before finish_stop"
    );
    assert!(!handler.is_running());
    assert_eq!(handler.request_graceful_stop().unwrap(), Some(true));
    assert!(handler.poll_stopped().unwrap());
    handler
        .finish_stop()
        .expect("finish_stop() after reap must be an idempotent no-op");
    handler
        .stop()
        .expect("stop() after reap must be an idempotent no-op");

    // Also verify attached-PID two-phase stop sets stopped=true once reaped.
    let mut attached_child = std::process::Command::new("sleep")
        .arg("60")
        .spawn()
        .expect("spawn attached sleep child");
    let attached_pid = attached_child.id();
    let mut attached_handler = ShimHandler::from_pid(attached_pid, box_id);
    let attached_initial = attached_handler.request_graceful_stop().unwrap();
    if attached_initial == Some(false) {
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let mut exited = false;
        while std::time::Instant::now() < deadline {
            if attached_handler.poll_stopped().unwrap() {
                exited = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(exited, "attached child must exit promptly on SIGTERM");
    }
    let attached_reaped = is_reaped_echild(attached_pid);
    if !attached_reaped {
        let _ = attached_child.kill();
    }
    let _ = attached_child.wait();
    assert!(
        attached_reaped,
        "attached two-phase stop must reap child during poll_stopped"
    );
    assert!(!attached_handler.is_running());
    assert_eq!(
        attached_handler.request_graceful_stop().unwrap(),
        Some(true)
    );
    attached_handler.finish_stop().unwrap();
}

#[test]
fn cleanup_guard_drop_outside_tokio_while_holding_box_lock_does_not_deadlock() {
    use crate::litebox::config::ContainerRuntimeConfig;
    use crate::runtime::options::{BoxOptions, BoxliteOptions, RootfsSpec};
    use crate::runtime::rt_impl::RuntimeImpl;
    use crate::runtime::types::{BoxState, BoxStatus, ContainerID};
    use crate::vmm::VmmKind;
    use chrono::Utc;
    use std::sync::{Arc, atomic::Ordering, mpsc};

    let tmp = tempfile::tempdir().expect("create tempdir");
    let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: tmp.path().to_path_buf(),
        ..Default::default()
    })
    .expect("create runtime");

    let box_id = BoxID::parse("01HJK4TNRPQSXYZ8WM6NCVT9CG4").unwrap();
    let lock_id = runtime.lock_manager.allocate().expect("allocate box lock");
    let config = BoxConfig {
        id: box_id.clone(),
        name: None,
        created_at: Utc::now(),
        container: ContainerRuntimeConfig {
            id: ContainerID::new(),
        },
        options: BoxOptions {
            rootfs: RootfsSpec::Image("test:latest".to_string()),
            ..Default::default()
        },
        engine_kind: VmmKind::Libkrun,
        box_home: tmp.path().join("box-sync-lock"),
    };
    let mut initial_state = BoxState::new();
    initial_state.lock_id = Some(lock_id);
    runtime
        .box_manager
        .add_box(&config, &initial_state)
        .expect("seed Configured box with lock_id");

    let cached_state = Arc::new(parking_lot::RwLock::new(initial_state));
    let err = BoxliteError::Stopped("sync drop holding transferred op_lock".to_string());
    let err_display = err.to_string();

    let locker = runtime
        .lock_manager
        .retrieve(lock_id)
        .expect("retrieve box locker");
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let op_lock = rt.block_on(crate::lock::OwnedLockGuard::new_async(Arc::clone(&locker)));
    drop(rt);

    let (tx, rx) = mpsc::channel();
    let runtime_clone = runtime.clone();
    let box_id_clone = box_id.clone();
    let cached_state_clone = Arc::clone(&cached_state);
    let locker_clone = Arc::clone(&locker);
    let handle = std::thread::spawn(move || {
        assert!(
            tokio::runtime::Handle::try_current().is_err(),
            "test thread must not have a Tokio runtime"
        );
        assert!(
            crate::lock::LockGuard::try_new(locker_clone.as_ref()).is_none(),
            "op_lock must be held before CleanupGuard::drop"
        );

        let mut guard = CleanupGuard::new(runtime_clone, box_id_clone);
        guard.set_box_state(cached_state_clone);
        guard.set_operation_lock(op_lock);
        guard.set_last_error(&err);

        let drop_start = std::time::Instant::now();
        drop(guard);
        let elapsed = drop_start.elapsed();
        assert!(
            crate::lock::LockGuard::try_new(locker_clone.as_ref()).is_some(),
            "CleanupGuard::drop must release transferred op_lock after synchronous cleanup"
        );
        let _ = tx.send(elapsed);
    });

    let elapsed = rx.recv_timeout(Duration::from_secs(2)).expect(
        "CleanupGuard::drop outside Tokio must not self-deadlock when holding transferred op_lock",
    );
    handle.join().expect("cleanup drop thread panicked");

    assert!(
        elapsed < Duration::from_millis(500),
        "CleanupGuard::drop outside Tokio should return promptly, took {elapsed:?}"
    );
    let cached = cached_state.read();
    assert_eq!(cached.status, BoxStatus::Failed);
    assert!(
        cached
            .error_reason
            .as_deref()
            .is_some_and(|reason| reason.contains(&err_display)),
        "cached error_reason should contain {err_display:?}, got {:?}",
        cached.error_reason
    );
    let persisted = runtime.box_manager.update_box(&box_id).unwrap();
    assert_eq!(persisted.status, BoxStatus::Failed);
    assert_eq!(
        runtime.runtime_metrics.boxes_failed.load(Ordering::Relaxed),
        1
    );
}

#[tokio::test]
async fn cleanup_async_returns_op_lock_until_caller_drops_it() {
    use std::sync::Arc;

    let home = tempfile::tempdir_in("/tmp").unwrap();
    let runtime = crate::runtime::rt_impl::RuntimeImpl::new_for_test(crate::BoxliteOptions {
        home_dir: home.path().into(),
        ..Default::default()
    })
    .unwrap();
    let bx = runtime
        .create(
            crate::BoxOptions {
                detach: true,
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    let id = bx.id().clone();

    let initial_state = runtime.box_manager.update_box(&id).unwrap();
    let lock_id = initial_state.lock_id.expect("box should have lock_id");
    let locker = runtime.lock_manager.retrieve(lock_id).unwrap();
    let op_lock = crate::lock::OwnedLockGuard::new_async(Arc::clone(&locker)).await;

    let mut guard = CleanupGuard::new(runtime.clone(), id.clone());
    guard.set_operation_lock(op_lock);
    guard.set_last_error(&BoxliteError::Internal("explicit build failure".into()));

    let returned_lock = guard.cleanup().await;
    assert!(
        returned_lock.is_some(),
        "cleanup().await must return transferred op_lock to caller"
    );
    assert!(
        crate::lock::LockGuard::try_new(locker.as_ref()).is_none(),
        "per-box op_lock must remain held until caller drops returned guard"
    );

    drop(returned_lock);
    assert!(
        crate::lock::LockGuard::try_new(locker.as_ref()).is_some(),
        "per-box op_lock must be acquirable immediately after caller drops returned guard"
    );
    assert_eq!(
        runtime.box_manager.update_box(&id).unwrap().status,
        crate::litebox::BoxStatus::Failed
    );
}

#[test]
fn cleanup_guard_drop_in_current_thread_block_on_completes_while_runtime_stays_alive() {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    struct MockStopHandler {
        stopped: Arc<AtomicBool>,
    }

    impl crate::vmm::controller::VmmHandler for MockStopHandler {
        fn stop(&mut self) -> BoxliteResult<()> {
            self.stopped.store(true, Ordering::SeqCst);
            Ok(())
        }
        fn metrics(&self) -> BoxliteResult<crate::vmm::controller::VmmMetrics> {
            Ok(crate::vmm::controller::VmmMetrics::default())
        }
        fn is_running(&self) -> bool {
            !self.stopped.load(Ordering::SeqCst)
        }
        fn pid(&self) -> u32 {
            1
        }
    }

    let home = tempfile::tempdir_in("/tmp").unwrap();
    let runtime = crate::runtime::rt_impl::RuntimeImpl::new_for_test(crate::BoxliteOptions {
        home_dir: home.path().into(),
        ..Default::default()
    })
    .unwrap();

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    let stopped = Arc::new(AtomicBool::new(false));
    let (id, cached_state, locker) = rt.block_on(async {
        let bx = runtime
            .create(
                crate::BoxOptions {
                    detach: true,
                    ..Default::default()
                },
                None,
            )
            .await
            .unwrap();
        let id = bx.id().clone();

        let initial_state = runtime.box_manager.update_box(&id).unwrap();
        let lock_id = initial_state.lock_id.expect("box should have lock_id");
        let cached_state = Arc::new(parking_lot::RwLock::new(initial_state));
        let locker = runtime.lock_manager.retrieve(lock_id).unwrap();
        let op_lock = crate::lock::OwnedLockGuard::new_async(Arc::clone(&locker)).await;

        let mut guard = CleanupGuard::new(runtime.clone(), id.clone());
        guard.set_handler(Box::new(MockStopHandler {
            stopped: Arc::clone(&stopped),
        }));
        guard.set_operation_lock(op_lock);
        guard.set_box_state(Arc::clone(&cached_state));
        guard.set_last_error(&BoxliteError::Internal(
            "dropped inside current_thread block_on".into(),
        ));
        drop(guard);

        (id, cached_state, locker)
    });

    // Keep `rt` alive and do NOT call `rt.block_on` again: background cleanup
    // must still finish via `spawn_blocking`.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let handler_stopped = stopped.load(Ordering::SeqCst);
        let lock_released = crate::lock::LockGuard::try_new(locker.as_ref()).is_some();
        let db_failed = runtime
            .box_manager
            .update_box(&id)
            .is_ok_and(|s| s.status == crate::litebox::BoxStatus::Failed);
        if handler_stopped && lock_released && db_failed {
            break;
        }
        if std::time::Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }

    assert!(
        stopped.load(Ordering::SeqCst),
        "handler.stop() must run while current_thread runtime stays alive without further block_on"
    );
    assert!(
        crate::lock::LockGuard::try_new(locker.as_ref()).is_some(),
        "op_lock must be released"
    );
    assert_eq!(
        cached_state.read().status,
        crate::litebox::BoxStatus::Failed
    );
    assert_eq!(
        runtime.box_manager.update_box(&id).unwrap().status,
        crate::litebox::BoxStatus::Failed
    );

    drop(rt);
}

#[tokio::test]
async fn cleanup_with_resources_drops_resources_before_op_lock_even_if_cancelled_after_blocking_done()
 {
    use std::future::Future;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    use std::task::{Context, Poll, Waker};

    struct MockMountResource {
        locker: Arc<dyn crate::lock::Locker>,
        dropped: Arc<AtomicBool>,
        saw_lock_held_on_drop: Arc<AtomicBool>,
    }

    impl Drop for MockMountResource {
        fn drop(&mut self) {
            let lock_still_held = crate::lock::LockGuard::try_new(self.locker.as_ref()).is_none();
            self.saw_lock_held_on_drop
                .store(lock_still_held, Ordering::SeqCst);
            self.dropped.store(true, Ordering::SeqCst);
        }
    }

    let home = tempfile::tempdir_in("/tmp").unwrap();
    let runtime = crate::runtime::rt_impl::RuntimeImpl::new_for_test(crate::BoxliteOptions {
        home_dir: home.path().into(),
        ..Default::default()
    })
    .unwrap();
    let bx = runtime
        .create(
            crate::BoxOptions {
                detach: true,
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    let id = bx.id().clone();

    let initial_state = runtime.box_manager.update_box(&id).unwrap();
    let lock_id = initial_state.lock_id.expect("box should have lock_id");
    let locker = runtime.lock_manager.retrieve(lock_id).unwrap();
    let op_lock = crate::lock::OwnedLockGuard::new_async(Arc::clone(&locker)).await;

    let mut guard = CleanupGuard::new(runtime.clone(), id.clone());
    guard.set_operation_lock(op_lock);
    guard.set_last_error(&BoxliteError::Internal("build failed".into()));

    let dropped = Arc::new(AtomicBool::new(false));
    let saw_lock_held_on_drop = Arc::new(AtomicBool::new(false));
    let resource = MockMountResource {
        locker: Arc::clone(&locker),
        dropped: Arc::clone(&dropped),
        saw_lock_held_on_drop: Arc::clone(&saw_lock_held_on_drop),
    };

    // Poll once to submit `spawn_blocking`, then wait for `finish_blocking`
    // to complete on the blocking pool WITHOUT polling the future to `Ready`,
    // and finally drop the future (simulating cancellation between
    // `spawn_blocking` completion and the caller polling `Ready`).
    let mut fut = Box::pin(guard.cleanup_with_resources(resource));
    let mut cx = Context::from_waker(Waker::noop());
    assert!(
        matches!(fut.as_mut().poll(&mut cx), Poll::Pending),
        "first poll should yield Pending while spawn_blocking runs"
    );

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !(dropped.load(Ordering::SeqCst)
        && crate::lock::LockGuard::try_new(locker.as_ref()).is_some())
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for spawn_blocking cleanup to drop resources and release op_lock"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Cancel the cleanup future before it is polled to Ready.
    drop(fut);
    drop(guard);

    assert!(
        saw_lock_held_on_drop.load(Ordering::SeqCst),
        "attached resources must be dropped strictly before op_lock is released"
    );
    assert!(
        crate::lock::LockGuard::try_new(locker.as_ref()).is_some(),
        "op_lock must be released after resources drop"
    );
    assert_eq!(
        runtime.box_manager.update_box(&id).unwrap().status,
        crate::litebox::BoxStatus::Failed
    );

    // Also verify disarmed guard (e.g. Running adoption holding `op_lock`)
    // drops resources strictly before releasing `op_lock`.
    let op_lock2 = crate::lock::OwnedLockGuard::new_async(Arc::clone(&locker)).await;
    let mut disarmed_guard = CleanupGuard::new(runtime.clone(), id.clone());
    disarmed_guard.set_operation_lock(op_lock2);
    disarmed_guard.disarm();

    let dropped2 = Arc::new(AtomicBool::new(false));
    let saw_lock_held_on_drop2 = Arc::new(AtomicBool::new(false));
    disarmed_guard
        .cleanup_with_resources(MockMountResource {
            locker: Arc::clone(&locker),
            dropped: Arc::clone(&dropped2),
            saw_lock_held_on_drop: Arc::clone(&saw_lock_held_on_drop2),
        })
        .await;

    assert!(dropped2.load(Ordering::SeqCst));
    assert!(
        saw_lock_held_on_drop2.load(Ordering::SeqCst),
        "disarmed guard must drop resources before releasing op_lock"
    );
    assert!(
        crate::lock::LockGuard::try_new(locker.as_ref()).is_some(),
        "disarmed guard must release op_lock after resources drop"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn cleanup_guard_drop_drops_post_stop_resources_after_stop_and_before_op_lock_off_worker_thread()
 {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    struct MockStopHandler {
        stopped: Arc<AtomicBool>,
    }

    impl crate::vmm::controller::VmmHandler for MockStopHandler {
        fn stop(&mut self) -> BoxliteResult<()> {
            self.stopped.store(true, Ordering::SeqCst);
            Ok(())
        }
        fn metrics(&self) -> BoxliteResult<crate::vmm::controller::VmmMetrics> {
            Ok(crate::vmm::controller::VmmMetrics::default())
        }
        fn is_running(&self) -> bool {
            !self.stopped.load(Ordering::SeqCst)
        }
        fn pid(&self) -> u32 {
            u32::MAX
        }
    }

    struct MockMountResource {
        locker: Arc<dyn crate::lock::Locker>,
        stopped: Arc<AtomicBool>,
        worker_thread_id: std::thread::ThreadId,
        dropped: Arc<AtomicBool>,
        saw_stopped_on_drop: Arc<AtomicBool>,
        saw_lock_held_on_drop: Arc<AtomicBool>,
        dropped_off_worker: Arc<AtomicBool>,
    }

    impl Drop for MockMountResource {
        fn drop(&mut self) {
            self.saw_stopped_on_drop
                .store(self.stopped.load(Ordering::SeqCst), Ordering::SeqCst);
            self.saw_lock_held_on_drop.store(
                crate::lock::LockGuard::try_new(self.locker.as_ref()).is_none(),
                Ordering::SeqCst,
            );
            self.dropped_off_worker.store(
                std::thread::current().id() != self.worker_thread_id,
                Ordering::SeqCst,
            );
            self.dropped.store(true, Ordering::SeqCst);
        }
    }

    let worker_thread_id = std::thread::current().id();
    let home = tempfile::tempdir_in("/tmp").unwrap();
    let runtime = crate::runtime::rt_impl::RuntimeImpl::new_for_test(crate::BoxliteOptions {
        home_dir: home.path().into(),
        ..Default::default()
    })
    .unwrap();
    let bx = runtime
        .create(
            crate::BoxOptions {
                detach: true,
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    let id = bx.id().clone();

    let initial_state = runtime.box_manager.update_box(&id).unwrap();
    let lock_id = initial_state.lock_id.expect("box should have lock_id");
    let locker = runtime.lock_manager.retrieve(lock_id).unwrap();
    let op_lock = crate::lock::OwnedLockGuard::new_async(Arc::clone(&locker)).await;

    let stopped = Arc::new(AtomicBool::new(false));
    let dropped = Arc::new(AtomicBool::new(false));
    let saw_stopped_on_drop = Arc::new(AtomicBool::new(false));
    let saw_lock_held_on_drop = Arc::new(AtomicBool::new(false));
    let dropped_off_worker = Arc::new(AtomicBool::new(false));

    let config = crate::litebox::config::BoxConfig {
        id: id.clone(),
        name: None,
        created_at: chrono::Utc::now(),
        container: crate::litebox::config::ContainerRuntimeConfig {
            id: crate::runtime::types::ContainerID::new(),
        },
        options: crate::BoxOptions::default(),
        engine_kind: crate::vmm::VmmKind::Libkrun,
        box_home: runtime.layout.boxes_dir().join(id.as_str()),
    };
    let mut ctx = InitPipelineContext::new(config, runtime.clone(), false, false, None);
    ctx.guard.set_operation_lock(op_lock);
    ctx.guard.set_handler(Box::new(MockStopHandler {
        stopped: Arc::clone(&stopped),
    }));
    ctx.guard
        .set_last_error(&BoxliteError::Internal("direct drop cancellation".into()));
    ctx.guard.set_post_stop_resource(MockMountResource {
        locker: Arc::clone(&locker),
        stopped: Arc::clone(&stopped),
        worker_thread_id,
        dropped: Arc::clone(&dropped),
        saw_stopped_on_drop: Arc::clone(&saw_stopped_on_drop),
        saw_lock_held_on_drop: Arc::clone(&saw_lock_held_on_drop),
        dropped_off_worker: Arc::clone(&dropped_off_worker),
    });

    // Simulate direct cancellation by dropping InitPipelineContext without
    // calling `cleanup_with_resources().await`.
    drop(ctx);

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let done = dropped.load(Ordering::SeqCst)
            && crate::lock::LockGuard::try_new(locker.as_ref()).is_some();
        if done || tokio::time::Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    assert!(
        dropped.load(Ordering::SeqCst),
        "post-stop resource must be dropped during direct guard drop"
    );
    assert!(
        saw_stopped_on_drop.load(Ordering::SeqCst),
        "post-stop resource must not drop before VM handler stops"
    );
    assert!(
        saw_lock_held_on_drop.load(Ordering::SeqCst),
        "post-stop resource must drop strictly before op_lock is released"
    );
    assert!(
        dropped_off_worker.load(Ordering::SeqCst),
        "post-stop resource must not drop synchronously on the Tokio worker thread"
    );
    assert!(
        crate::lock::LockGuard::try_new(locker.as_ref()).is_some(),
        "op_lock must be released after post-stop resource drops"
    );
    assert_eq!(
        runtime.box_manager.update_box(&id).unwrap().status,
        crate::litebox::BoxStatus::Failed
    );
}

#[tokio::test]
async fn shutdown_waits_for_pending_background_rollback_before_returning() {
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    };

    struct BlockingStopHandler {
        entered_tx: Mutex<Option<mpsc::Sender<()>>>,
        release_rx: Mutex<Option<mpsc::Receiver<()>>>,
        finish_done: Arc<AtomicBool>,
    }

    impl crate::vmm::controller::VmmHandler for BlockingStopHandler {
        fn stop(&mut self) -> BoxliteResult<()> {
            if let Some(tx) = self.entered_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            if let Some(rx) = self.release_rx.lock().unwrap().take() {
                let _ = rx.recv_timeout(Duration::from_secs(10));
            }
            self.finish_done.store(true, Ordering::SeqCst);
            Ok(())
        }
        fn metrics(&self) -> BoxliteResult<crate::vmm::controller::VmmMetrics> {
            Ok(crate::vmm::controller::VmmMetrics::default())
        }
        fn is_running(&self) -> bool {
            !self.finish_done.load(Ordering::SeqCst)
        }
        fn pid(&self) -> u32 {
            1
        }
    }

    let home = tempfile::tempdir_in("/tmp").unwrap();
    let runtime = crate::runtime::rt_impl::RuntimeImpl::new_for_test(crate::BoxliteOptions {
        home_dir: home.path().into(),
        ..Default::default()
    })
    .unwrap();
    let bx = runtime
        .create(
            crate::BoxOptions {
                detach: true,
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    let id = bx.id().clone();

    let state = runtime.box_manager.update_box(&id).unwrap();
    let lock_id = state.lock_id.expect("box should have lock_id");
    let locker = runtime.lock_manager.retrieve(lock_id).unwrap();
    let op_lock = crate::lock::OwnedLockGuard::new_async(Arc::clone(&locker)).await;

    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let finish_done = Arc::new(AtomicBool::new(false));

    let mut guard = CleanupGuard::new(runtime.clone(), id.clone());
    guard.set_operation_lock(op_lock);
    guard.set_handler(Box::new(BlockingStopHandler {
        entered_tx: Mutex::new(Some(entered_tx)),
        release_rx: Mutex::new(Some(release_rx)),
        finish_done: Arc::clone(&finish_done),
    }));
    guard.set_last_error(&BoxliteError::Internal("shutdown wait test".into()));

    drop(guard);
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("background rollback must enter stop()");

    let runtime_for_shutdown = runtime.clone();
    let mut shutdown_task =
        tokio::spawn(async move { runtime_for_shutdown.shutdown(Some(5)).await });

    let early_return = tokio::time::timeout(Duration::from_millis(200), &mut shutdown_task).await;
    assert!(
        early_return.is_err(),
        "shutdown(Some(5)) must wait for pending background rollback instead of returning early"
    );

    release_tx.send(()).unwrap();
    let shutdown_res = shutdown_task.await.unwrap();
    assert!(
        shutdown_res.is_ok(),
        "shutdown(Some(5)) must succeed after pending rollback completes: {shutdown_res:?}"
    );
    assert!(
        finish_done.load(Ordering::SeqCst),
        "handler stop() must be completed when shutdown() returns"
    );
    assert_eq!(
        runtime.box_manager.update_box(&id).unwrap().status,
        crate::litebox::BoxStatus::Failed
    );
    assert!(
        crate::lock::LockGuard::try_new(locker.as_ref()).is_some(),
        "op_lock must be released before shutdown() returns"
    );
}

#[tokio::test]
async fn shutdown_returns_error_when_pending_rollback_exceeds_timeout() {
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    };

    struct BlockingStopHandler {
        entered_tx: Mutex<Option<mpsc::Sender<()>>>,
        release_rx: Mutex<Option<mpsc::Receiver<()>>>,
        finish_done: Arc<AtomicBool>,
    }

    impl crate::vmm::controller::VmmHandler for BlockingStopHandler {
        fn stop(&mut self) -> BoxliteResult<()> {
            if let Some(tx) = self.entered_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            if let Some(rx) = self.release_rx.lock().unwrap().take() {
                let _ = rx.recv_timeout(Duration::from_secs(10));
            }
            self.finish_done.store(true, Ordering::SeqCst);
            Ok(())
        }
        fn metrics(&self) -> BoxliteResult<crate::vmm::controller::VmmMetrics> {
            Ok(crate::vmm::controller::VmmMetrics::default())
        }
        fn is_running(&self) -> bool {
            !self.finish_done.load(Ordering::SeqCst)
        }
        fn pid(&self) -> u32 {
            1
        }
    }

    let home = tempfile::tempdir_in("/tmp").unwrap();
    let runtime = crate::runtime::rt_impl::RuntimeImpl::new_for_test(crate::BoxliteOptions {
        home_dir: home.path().into(),
        ..Default::default()
    })
    .unwrap();
    let bx = runtime
        .create(
            crate::BoxOptions {
                detach: true,
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    let id = bx.id().clone();

    let state = runtime.box_manager.update_box(&id).unwrap();
    let lock_id = state.lock_id.expect("box should have lock_id");
    let locker = runtime.lock_manager.retrieve(lock_id).unwrap();
    let op_lock = crate::lock::OwnedLockGuard::new_async(Arc::clone(&locker)).await;

    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let finish_done = Arc::new(AtomicBool::new(false));

    let mut guard = CleanupGuard::new(runtime.clone(), id.clone());
    guard.set_operation_lock(op_lock);
    guard.set_handler(Box::new(BlockingStopHandler {
        entered_tx: Mutex::new(Some(entered_tx)),
        release_rx: Mutex::new(Some(release_rx)),
        finish_done: Arc::clone(&finish_done),
    }));
    guard.set_last_error(&BoxliteError::Internal("shutdown timeout test".into()));

    drop(guard);
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("background rollback must enter stop()");

    let shutdown_res = runtime.shutdown(Some(1)).await;
    let _ = release_tx.send(());

    assert!(
        shutdown_res.is_err(),
        "shutdown(Some(1)) must return Err when pending rollback exceeds timeout, got {shutdown_res:?}"
    );

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !(finish_done.load(Ordering::SeqCst)
        && crate::lock::LockGuard::try_new(locker.as_ref()).is_some())
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        finish_done.load(Ordering::SeqCst),
        "released background rollback should finish cleanly"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_releases_cleanup_runtime_refs_for_immediate_reopen() {
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    };

    struct BlockingStopHandler {
        entered_tx: Mutex<Option<mpsc::Sender<()>>>,
        release_rx: Mutex<Option<mpsc::Receiver<()>>>,
        finish_done: Arc<AtomicBool>,
    }

    impl crate::vmm::controller::VmmHandler for BlockingStopHandler {
        fn stop(&mut self) -> BoxliteResult<()> {
            if let Some(tx) = self.entered_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            if let Some(rx) = self.release_rx.lock().unwrap().take() {
                let _ = rx.recv_timeout(Duration::from_secs(10));
            }
            self.finish_done.store(true, Ordering::SeqCst);
            Ok(())
        }
        fn metrics(&self) -> BoxliteResult<crate::vmm::controller::VmmMetrics> {
            Ok(crate::vmm::controller::VmmMetrics::default())
        }
        fn is_running(&self) -> bool {
            !self.finish_done.load(Ordering::SeqCst)
        }
        fn pid(&self) -> u32 {
            1
        }
    }

    for iter in 0..10 {
        let home = tempfile::tempdir_in("/tmp").unwrap();
        let runtime = crate::runtime::rt_impl::RuntimeImpl::new_for_test(crate::BoxliteOptions {
            home_dir: home.path().into(),
            ..Default::default()
        })
        .unwrap();
        let bx = runtime
            .create(
                crate::BoxOptions {
                    detach: true,
                    ..Default::default()
                },
                None,
            )
            .await
            .unwrap();
        let id = bx.id().clone();
        drop(bx);

        let state = runtime.box_manager.update_box(&id).unwrap();
        let lock_id = state.lock_id.expect("box should have lock_id");
        let locker = runtime.lock_manager.retrieve(lock_id).unwrap();
        let op_lock = crate::lock::OwnedLockGuard::new_async(Arc::clone(&locker)).await;

        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let finish_done = Arc::new(AtomicBool::new(false));

        let mut guard = CleanupGuard::new(runtime.clone(), id.clone());
        guard.set_operation_lock(op_lock);
        guard.set_handler(Box::new(BlockingStopHandler {
            entered_tx: Mutex::new(Some(entered_tx)),
            release_rx: Mutex::new(Some(release_rx)),
            finish_done: Arc::clone(&finish_done),
        }));
        guard.set_last_error(&BoxliteError::Internal("reopen after shutdown test".into()));

        drop(guard);
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("background rollback must enter stop()");

        let _ = release_tx.send(());
        runtime
            .shutdown(Some(5))
            .await
            .expect("shutdown(Some(5)) must succeed");

        assert_eq!(
            Arc::strong_count(&runtime),
            1,
            "iter {iter}: shutdown() returned while CleanupPayload still held RuntimeImpl strong refs"
        );
        let weak = Arc::downgrade(&runtime);
        drop(runtime);
        assert!(
            weak.upgrade().is_none(),
            "iter {iter}: RuntimeImpl must be dropped immediately after drop(runtime)"
        );

        let reopened = crate::runtime::rt_impl::RuntimeImpl::new_for_test(crate::BoxliteOptions {
            home_dir: home.path().into(),
            ..Default::default()
        });
        assert!(
            reopened.is_ok(),
            "iter {iter}: reopening same home_dir immediately after shutdown() + drop(runtime) failed: {:?}",
            reopened.err()
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cleanup_payload_holding_last_runtime_ref_does_not_self_deadlock() {
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    };

    struct BlockingStopHandler {
        entered_tx: Mutex<Option<mpsc::Sender<()>>>,
        release_rx: Mutex<Option<mpsc::Receiver<()>>>,
        finish_done: Arc<AtomicBool>,
    }

    impl crate::vmm::controller::VmmHandler for BlockingStopHandler {
        fn stop(&mut self) -> BoxliteResult<()> {
            if let Some(tx) = self.entered_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            if let Some(rx) = self.release_rx.lock().unwrap().take() {
                let _ = rx.recv_timeout(Duration::from_secs(10));
            }
            self.finish_done.store(true, Ordering::SeqCst);
            Ok(())
        }
        fn metrics(&self) -> BoxliteResult<crate::vmm::controller::VmmMetrics> {
            Ok(crate::vmm::controller::VmmMetrics::default())
        }
        fn is_running(&self) -> bool {
            !self.finish_done.load(Ordering::SeqCst)
        }
        fn pid(&self) -> u32 {
            1
        }
    }

    let home = tempfile::tempdir_in("/tmp").unwrap();
    let runtime = crate::runtime::rt_impl::RuntimeImpl::new_for_test(crate::BoxliteOptions {
        home_dir: home.path().into(),
        ..Default::default()
    })
    .unwrap();
    let bx = runtime
        .create(
            crate::BoxOptions {
                detach: true,
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    let id = bx.id().clone();
    drop(bx);

    let state = runtime.box_manager.update_box(&id).unwrap();
    let lock_id = state.lock_id.expect("box should have lock_id");
    let locker = runtime.lock_manager.retrieve(lock_id).unwrap();
    let op_lock = crate::lock::OwnedLockGuard::new_async(Arc::clone(&locker)).await;
    let box_manager = runtime.box_manager.clone();

    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let finish_done = Arc::new(AtomicBool::new(false));

    let mut guard = CleanupGuard::new(runtime.clone(), id.clone());
    guard.set_operation_lock(op_lock);
    guard.set_handler(Box::new(BlockingStopHandler {
        entered_tx: Mutex::new(Some(entered_tx)),
        release_rx: Mutex::new(Some(release_rx)),
        finish_done: Arc::clone(&finish_done),
    }));
    guard.set_last_error(&BoxliteError::Internal("last ref drop test".into()));

    drop(guard);
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("background rollback must enter stop()");

    // Drop the caller's runtime handle so CleanupPayload holds the last Arc<RuntimeImpl>.
    let weak = Arc::downgrade(&runtime);
    drop(runtime);

    let start = std::time::Instant::now();
    let _ = release_tx.send(());

    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while !(finish_done.load(Ordering::SeqCst)
        && weak.upgrade().is_none()
        && crate::lock::LockGuard::try_new(locker.as_ref()).is_some())
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    assert!(
        finish_done.load(Ordering::SeqCst),
        "handler stop() must complete"
    );
    assert!(
        weak.upgrade().is_none(),
        "RuntimeImpl must be dropped after rollback completes"
    );
    assert!(
        crate::lock::LockGuard::try_new(locker.as_ref()).is_some(),
        "op_lock must be released"
    );
    assert_eq!(
        box_manager.update_box(&id).unwrap().status,
        crate::litebox::BoxStatus::Failed
    );

    let mut reopened = None;
    while tokio::time::Instant::now() < deadline {
        if let Ok(rt) = crate::BoxliteRuntime::new_for_test(crate::BoxliteOptions {
            home_dir: home.path().into(),
            ..Default::default()
        }) {
            reopened = Some(rt);
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let elapsed = start.elapsed();
    assert!(
        reopened.is_some() && elapsed < Duration::from_secs(2),
        "reopening same home_dir after last-ref rollback took too long ({elapsed:?}), possible 5s self-deadlock"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn drain_pending_rollbacks_waits_for_dropped_non_default_runtime_and_prunes_registry() {
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    };

    struct BlockingStopHandler {
        entered_tx: Mutex<Option<mpsc::Sender<()>>>,
        release_rx: Mutex<Option<mpsc::Receiver<()>>>,
        finish_done: Arc<AtomicBool>,
    }

    impl crate::vmm::controller::VmmHandler for BlockingStopHandler {
        fn stop(&mut self) -> BoxliteResult<()> {
            if let Some(tx) = self.entered_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            if let Some(rx) = self.release_rx.lock().unwrap().take() {
                let _ = rx.recv_timeout(Duration::from_secs(10));
            }
            self.finish_done.store(true, Ordering::SeqCst);
            Ok(())
        }
        fn metrics(&self) -> BoxliteResult<crate::vmm::controller::VmmMetrics> {
            Ok(crate::vmm::controller::VmmMetrics::default())
        }
        fn is_running(&self) -> bool {
            !self.finish_done.load(Ordering::SeqCst)
        }
        fn pid(&self) -> u32 {
            1
        }
    }

    let home = tempfile::tempdir_in("/tmp").unwrap();
    let runtime = crate::experimental::RuntimeBuilder::new(crate::BoxliteOptions {
        home_dir: home.path().into(),
        ..Default::default()
    })
    .build_for_test()
    .unwrap();
    let rt_impl = runtime
        .local_impl_for_test()
        .expect("local RuntimeBuilder runtime must have RuntimeImpl");
    let tracker_weak = rt_impl.pending_rollbacks_weak();
    assert!(
        crate::runtime::rt_impl::rollback_registry_contains(&tracker_weak),
        "RuntimeImpl::initialize must register its RollbackTracker in ROLLBACK_REGISTRY"
    );

    let bx = runtime
        .create(
            crate::BoxOptions {
                detach: true,
                auto_delete: Some(0),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    let id = bx.id().clone();
    drop(bx);

    let state = rt_impl.box_manager.update_box(&id).unwrap();
    let lock_id = state.lock_id.expect("box should have lock_id");
    let locker = rt_impl.lock_manager.retrieve(lock_id).unwrap();
    let op_lock = crate::lock::OwnedLockGuard::new_async(Arc::clone(&locker)).await;
    let box_manager = rt_impl.box_manager.clone();

    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let finish_done = Arc::new(AtomicBool::new(false));

    let mut guard = CleanupGuard::new(Arc::clone(&rt_impl), id.clone());
    guard.set_operation_lock(op_lock);
    guard.set_handler(Box::new(BlockingStopHandler {
        entered_tx: Mutex::new(Some(entered_tx)),
        release_rx: Mutex::new(Some(release_rx)),
        finish_done: Arc::clone(&finish_done),
    }));
    guard.set_last_error(&BoxliteError::Internal(
        "dropped non-default runtime drain test".into(),
    ));

    drop(guard);
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("background rollback must enter stop()");

    // Drop every caller-owned runtime handle before draining to verify
    // PendingRollbackGuard keeps RollbackTracker alive through rollback.
    drop(rt_impl);
    drop(runtime);
    assert!(
        tracker_weak.upgrade().is_some(),
        "PendingRollbackGuard must keep RollbackTracker alive after BoxliteRuntime is dropped"
    );

    let drain_task =
        tokio::spawn(async { crate::BoxliteRuntime::drain_pending_rollbacks(Some(5)).await });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        !drain_task.is_finished(),
        "drain_pending_rollbacks must not return before in-flight rollback finishes"
    );

    let _ = release_tx.send(());
    drain_task
        .await
        .expect("drain task must not panic")
        .expect("drain_pending_rollbacks must succeed once rollback completes");

    assert!(
        finish_done.load(Ordering::SeqCst),
        "handler stop() must complete before drain_pending_rollbacks returns"
    );
    assert_eq!(
        box_manager.update_box(&id).unwrap().status,
        crate::litebox::BoxStatus::Failed
    );
    assert!(
        crate::lock::LockGuard::try_new(locker.as_ref()).is_some(),
        "op_lock must be released"
    );

    let reopened = crate::experimental::RuntimeBuilder::new(crate::BoxliteOptions {
        home_dir: home.path().into(),
        ..Default::default()
    })
    .build_for_test();
    assert!(
        reopened.is_ok(),
        "home_dir lock must be released after drain_pending_rollbacks: {:?}",
        reopened.err()
    );

    // Wait briefly for PendingRollbackGuard::drop to finish releasing its Arc<RollbackTracker>,
    // then ensure the dead Weak is pruned from ROLLBACK_REGISTRY.
    let prune_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tracker_weak.upgrade().is_some() && tokio::time::Instant::now() < prune_deadline {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(
        tracker_weak.upgrade().is_none(),
        "RollbackTracker strong count must drop to 0 after rollback completes"
    );
    if crate::runtime::rt_impl::rollback_registry_contains(&tracker_weak) {
        crate::BoxliteRuntime::drain_pending_rollbacks(Some(5))
            .await
            .unwrap();
    }
    assert!(
        !crate::runtime::rt_impl::rollback_registry_contains(&tracker_weak),
        "dead RollbackTracker entry must be pruned from ROLLBACK_REGISTRY"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn drain_pending_rollbacks_times_out_when_blocked_then_succeeds_after_release() {
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    };

    struct BlockingStopHandler {
        entered_tx: Mutex<Option<mpsc::Sender<()>>>,
        release_rx: Mutex<Option<mpsc::Receiver<()>>>,
        finish_done: Arc<AtomicBool>,
    }

    impl crate::vmm::controller::VmmHandler for BlockingStopHandler {
        fn stop(&mut self) -> BoxliteResult<()> {
            if let Some(tx) = self.entered_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            if let Some(rx) = self.release_rx.lock().unwrap().take() {
                let _ = rx.recv_timeout(Duration::from_secs(10));
            }
            self.finish_done.store(true, Ordering::SeqCst);
            Ok(())
        }
        fn metrics(&self) -> BoxliteResult<crate::vmm::controller::VmmMetrics> {
            Ok(crate::vmm::controller::VmmMetrics::default())
        }
        fn is_running(&self) -> bool {
            !self.finish_done.load(Ordering::SeqCst)
        }
        fn pid(&self) -> u32 {
            1
        }
    }

    let home = tempfile::tempdir_in("/tmp").unwrap();
    let runtime = crate::experimental::RuntimeBuilder::new(crate::BoxliteOptions {
        home_dir: home.path().into(),
        ..Default::default()
    })
    .build_for_test()
    .unwrap();
    let rt_impl = runtime
        .local_impl_for_test()
        .expect("local RuntimeBuilder runtime must have RuntimeImpl");

    let bx = runtime
        .create(
            crate::BoxOptions {
                detach: true,
                auto_delete: Some(0),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    let id = bx.id().clone();
    drop(bx);

    let state = rt_impl.box_manager.update_box(&id).unwrap();
    let lock_id = state.lock_id.expect("box should have lock_id");
    let locker = rt_impl.lock_manager.retrieve(lock_id).unwrap();
    let op_lock = crate::lock::OwnedLockGuard::new_async(Arc::clone(&locker)).await;
    let box_manager = rt_impl.box_manager.clone();

    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let finish_done = Arc::new(AtomicBool::new(false));

    let mut guard = CleanupGuard::new(Arc::clone(&rt_impl), id.clone());
    guard.set_operation_lock(op_lock);
    guard.set_handler(Box::new(BlockingStopHandler {
        entered_tx: Mutex::new(Some(entered_tx)),
        release_rx: Mutex::new(Some(release_rx)),
        finish_done: Arc::clone(&finish_done),
    }));
    guard.set_last_error(&BoxliteError::Internal("drain timeout test".into()));

    drop(guard);
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("background rollback must enter stop()");

    drop(rt_impl);
    drop(runtime);

    let start = std::time::Instant::now();
    let err = crate::runtime::rt_impl::wait_all_pending_rollbacks_with_deadline(Some(
        tokio::time::Instant::now() + Duration::from_millis(80),
    ))
    .await
    .expect_err("drain must time out while rollback is blocked");
    assert!(
        err.to_string().contains("timed out"),
        "expected timeout error, got: {err}"
    );
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "short-deadline drain should return promptly instead of hanging"
    );
    assert!(
        !finish_done.load(Ordering::SeqCst),
        "rollback should still be blocked when timeout fires"
    );

    let _ = release_tx.send(());
    crate::BoxliteRuntime::drain_pending_rollbacks(Some(5))
        .await
        .expect("drain_pending_rollbacks must succeed after releasing gate");

    assert!(finish_done.load(Ordering::SeqCst));
    assert_eq!(
        box_manager.update_box(&id).unwrap().status,
        crate::litebox::BoxStatus::Failed
    );
    assert!(
        crate::lock::LockGuard::try_new(locker.as_ref()).is_some(),
        "op_lock must be released"
    );
    let reopened = crate::experimental::RuntimeBuilder::new(crate::BoxliteOptions {
        home_dir: home.path().into(),
        ..Default::default()
    })
    .build_for_test();
    assert!(
        reopened.is_ok(),
        "home_dir lock must be released after drain completes: {:?}",
        reopened.err()
    );
}
