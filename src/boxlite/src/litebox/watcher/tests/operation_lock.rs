use super::*;
use crate::lock::LockGuard;
use crate::runtime::options::{BoxOptions, BoxliteOptions};
use crate::runtime::types::BoxStatus;

async fn watched_box() -> (tempfile::TempDir, Arc<BoxImpl>, BoxWatcher) {
    watched_box_with_policy(false).await
}

async fn watched_box_with_policy(removes: bool) -> (tempfile::TempDir, Arc<BoxImpl>, BoxWatcher) {
    let home = tempfile::tempdir_in("/tmp").unwrap();
    let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: home.path().to_owned(),
        ..Default::default()
    })
    .unwrap();
    let handle = runtime
        .create(
            BoxOptions {
                detach: true,
                auto_delete: Some(u32::from(removes)),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    let bx = handle
        .box_backend
        .clone()
        .as_any_arc()
        .downcast::<BoxImpl>()
        .ok()
        .unwrap();
    // This process has really exited before the watcher's exit callback runs.
    let mut process = std::process::Command::new("true").spawn().unwrap();
    let pid = process.id();
    process.wait().unwrap();
    let started_at = {
        let mut state = bx.state.write();
        state.mark_started();
        state.status = BoxStatus::Running;
        state.pid = Some(pid);
        runtime.box_manager.save_box(bx.id(), &state).unwrap();
        state.started_at
    };
    let locker = runtime
        .lock_manager
        .retain(bx.state.read().lock_id.unwrap())
        .unwrap();
    let watcher = BoxWatcher::new(&bx, BoxRun { pid, started_at }, None, locker, None);
    (home, bx, watcher)
}

#[tokio::test]
async fn watcher_registration_on_a_closed_scheduler_returns_and_clears_the_entry() {
    let (_home, bx, _) = watched_box().await;
    let (done, finished) = tokio::sync::oneshot::channel();
    let caller = bx.clone();
    let worker = std::thread::spawn(move || {
        let scheduler = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let closed = scheduler.handle().clone();
        drop(scheduler);
        let _entered = closed.enter();
        caller.watch_running_box().unwrap();
        done.send(()).unwrap();
    });

    timeout(Duration::from_secs(5), finished)
        .await
        .expect("watcher registration deadlocked on the closed scheduler")
        .expect("registration thread exited before reporting");
    worker.join().unwrap();
    timeout(Duration::from_secs(5), async {
        while !bx.runtime.watchers.registry.lock().runs.is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the exited shim must release the watcher entry");
    assert_eq!(
        bx.runtime.box_manager.update_box(bx.id()).unwrap().status,
        BoxStatus::Stopped
    );
}

#[tokio::test]
async fn watcher_executor_shuts_down_with_the_native_runtime() {
    let (_home, bx, _) = watched_box().await;
    bx.watch_running_box().unwrap();
    let executor = bx
        .runtime
        .watchers
        .registry
        .lock()
        .executor
        .clone()
        .unwrap();
    let parked = executor.spawn(std::future::pending::<()>());
    bx.runtime.shutdown(None).await.unwrap();
    let stopped = timeout(Duration::from_secs(5), parked)
        .await
        .expect("watcher worker is still running");
    assert!(stopped.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn cached_health_observation_reads_only_admission_state() {
    let (_home, bx, watcher) = watched_box().await;
    let store = bx.runtime.box_manager.store();
    store.reset_read_counts();

    let health = bx
        .runtime
        .apply_box_observation(
            bx.id(),
            watcher.run,
            BoxEvent::Health {
                healthy: true,
                retries: 0,
            },
        )
        .await
        .unwrap();

    assert!(health.is_some());
    assert_eq!(store.read_counts(), (0, 1));
}

#[tokio::test]
async fn cached_health_observation_retries_missing_lock() {
    let (_home, bx, watcher) = watched_box().await;
    let lock_id = bx.state.read().lock_id.unwrap();
    bx.runtime.lock_manager.free(lock_id).unwrap();

    let result = bx
        .runtime
        .apply_box_observation(
            bx.id(),
            watcher.run,
            BoxEvent::Health {
                healthy: true,
                retries: 3,
            },
        )
        .await;
    let row_still_exists = bx.runtime.box_manager.box_by_id(bx.id()).unwrap().is_some();
    bx.runtime
        .lock_manager
        .allocate_and_retrieve(lock_id)
        .unwrap();

    assert!(row_still_exists);
    assert!(
        matches!(&result, Err(BoxliteError::NotFound(message)) if message == &format!("lock {lock_id}")),
        "missing lock must remain retryable: {result:?}"
    );

    let health = bx
        .runtime
        .apply_box_observation(
            bx.id(),
            watcher.run,
            BoxEvent::Health {
                healthy: true,
                retries: 3,
            },
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(health.state, HealthState::Healthy);
    assert_eq!(
        bx.runtime
            .box_manager
            .update_box(bx.id())
            .unwrap()
            .health_status
            .state,
        HealthState::Healthy
    );
}

#[tokio::test(start_paused = true)]
async fn watcher_health_ticks_resume_after_missing_lock() {
    let (_home, bx, mut watcher) = watched_box().await;
    // Keep the real process monitor alive while exercising the health arm.
    watcher.shim.pid = std::process::id();
    watcher.run.pid = watcher.shim.pid;
    let lock_id = {
        let mut state = bx.state.write();
        state.pid = Some(watcher.shim.pid);
        state.init_health_status();
        bx.runtime.box_manager.save_box(bx.id(), &state).unwrap();
        state.lock_id.unwrap()
    };
    // A listening socket with no server cannot answer Ping; the production
    // probe's timeout supplies a failed check without a VM or a fake report.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let interval = Duration::from_secs(1);
    let check_timeout = Duration::from_millis(10);
    watcher.health = Some(HealthProbe::new(
        BoxTransport::tcp(listener.local_addr().unwrap().port()),
        HealthCheckOptions {
            interval,
            timeout: check_timeout,
            retries: 1,
            start_period: Duration::ZERO,
        },
    ));
    let shutdown = watcher.shutdown.clone();
    bx.runtime.lock_manager.free(lock_id).unwrap();
    let store = bx.runtime.box_manager.store();
    store.reset_read_counts();

    // Poll the actual run loop at its timer boundaries, not a test-owned
    // reporting loop. Virtual time makes both health ticks deterministic.
    let mut watching = Box::pin(watcher.run());
    assert!(futures::poll!(&mut watching).is_pending());
    tokio::time::advance(interval).await;
    assert!(futures::poll!(&mut watching).is_pending());
    tokio::time::advance(check_timeout).await;
    assert!(futures::poll!(&mut watching).is_pending());
    let missing_lock_reads = store.read_counts();
    let unchanged = bx.runtime.box_manager.update_box(bx.id()).unwrap();
    assert_eq!(unchanged.health_status.state, HealthState::Starting);
    assert_eq!(unchanged.health_status.failures, 0);

    bx.runtime
        .lock_manager
        .allocate_and_retrieve(lock_id)
        .unwrap();
    tokio::time::advance(interval).await;
    assert!(futures::poll!(&mut watching).is_pending());
    tokio::time::advance(check_timeout).await;
    assert!(futures::poll!(&mut watching).is_pending());
    let reported = bx.runtime.box_manager.update_box(bx.id()).unwrap();
    assert_eq!(reported.health_status.state, HealthState::Unhealthy);
    assert_eq!(reported.health_status.failures, 1);
    assert_eq!(reported.status, BoxStatus::Running);
    assert_eq!(
        missing_lock_reads,
        (1, 1),
        "missing lock must check the row"
    );

    shutdown.cancel();
    watching.await;
}

#[tokio::test]
async fn uncached_health_observation_loads_facade_and_admission_state() {
    let (_home, bx, watcher) = watched_box().await;
    bx.runtime
        .invalidate_box_impl(bx.id(), bx.config.name.as_deref());
    let store = bx.runtime.box_manager.store();
    store.reset_read_counts();

    let health = bx
        .runtime
        .apply_box_observation(
            bx.id(),
            watcher.run,
            BoxEvent::Health {
                healthy: true,
                retries: 0,
            },
        )
        .await
        .unwrap();

    assert!(health.is_some());
    assert_eq!(store.read_counts(), (1, 2));
}

#[tokio::test]
async fn cached_health_observation_drops_deleted_box() {
    let (_home, bx, watcher) = watched_box().await;
    // Delete only the row, leaving the facade cached and its entity lock intact.
    bx.runtime.box_manager.remove_box(bx.id()).unwrap();
    let store = bx.runtime.box_manager.store();
    store.reset_read_counts();

    let health = bx
        .runtime
        .apply_box_observation(
            bx.id(),
            watcher.run,
            BoxEvent::Health {
                healthy: true,
                retries: 0,
            },
        )
        .await
        .unwrap();

    assert!(health.is_none());
    // After admission fails, confirm the row is gone before dropping the event.
    assert_eq!(store.read_counts(), (1, 2));
}

#[tokio::test]
async fn watcher_leaves_child_waitable_while_stop_owns_admission() {
    let (_home, bx, mut watcher) = watched_box().await;
    let mut child = std::process::Command::new("true").spawn().unwrap();
    let pid = child.id();
    let lock = bx
        .runtime
        .lock_manager
        .retrieve(bx.state.read().lock_id.unwrap())
        .unwrap();
    let admission = LockGuard::new_async(lock.as_ref()).await;
    {
        let mut state = bx.state.write();
        state.pid = Some(pid);
        bx.runtime.box_manager.save_box(bx.id(), &state).unwrap();
    }
    watcher.shim.pid = pid;
    watcher.run.pid = pid;
    // Wait until the child is waitable, leaving the exit status for its owner.
    // SAFETY: the OS fills info for this test's own child.
    let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::uninit();
    let result = unsafe {
        libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            info.as_mut_ptr(),
            libc::WEXITED | libc::WNOWAIT,
        )
    };
    assert_eq!(result, 0, "{}", std::io::Error::last_os_error());
    let mut watching = Box::pin(watcher.run());
    assert!(futures::poll!(&mut watching).is_pending());
    let status = child
        .try_wait()
        .expect("watcher reaped the child while stop owned admission");
    assert!(status.unwrap().success());
    drop(admission);
    watching.await;
}

#[tokio::test]
async fn watcher_exit_waits_for_entity_lock() {
    let (_home, bx, mut watcher) = watched_box().await;
    let locker = bx
        .runtime
        .lock_manager
        .retrieve(bx.state.read().lock_id.unwrap())
        .unwrap();
    let guard = LockGuard::new(locker.as_ref());
    let exit = watcher.on_shim_exit();
    tokio::pin!(exit);
    let waiting = futures::poll!(&mut exit).is_pending();
    let persisted = bx.runtime.box_manager.update_box(bx.id()).unwrap();
    drop(guard);
    assert!(waiting, "watcher bypassed the entity lock");
    exit.await;
    assert_eq!(persisted.status, BoxStatus::Running);
    assert_eq!(
        bx.runtime.box_manager.update_box(bx.id()).unwrap().status,
        BoxStatus::Stopped
    );
}

#[tokio::test]
async fn watcher_exit_preserves_a_newer_run() {
    let (_home, bx, mut watcher) = watched_box().await;
    let mut newer = bx.runtime.box_manager.update_box(bx.id()).unwrap();
    newer.mark_started();
    newer.started_at = newer.started_at.map(|at| at + chrono::Duration::seconds(1));
    newer.pid = Some(std::process::id());
    bx.runtime.box_manager.save_box(bx.id(), &newer).unwrap();
    watcher.on_shim_exit().await;
    let persisted = bx.runtime.box_manager.update_box(bx.id()).unwrap();
    assert_eq!(
        persisted.status,
        BoxStatus::Running,
        "old watcher overwrote the newer run"
    );
    assert_eq!(persisted.pid, newer.pid);
    assert_eq!(persisted.started_at, newer.started_at);
}

#[tokio::test]
async fn exit_cleanup_survives_dropping_all_box_handles() {
    let (_home, bx, mut watcher) = watched_box_with_policy(true).await;
    let runtime = bx.runtime.clone();
    let id = bx.id().clone();
    let weak = Arc::downgrade(&bx);
    drop(bx);
    assert!(weak.upgrade().is_none(), "watcher retained the box facade");
    watcher.on_shim_exit().await;
    assert!(runtime.box_manager.box_by_id(&id).unwrap().is_none());
    assert_eq!(
        runtime
            .runtime_metrics
            .boxes_stopped
            .load(std::sync::atomic::Ordering::Relaxed),
        0
    );
}

#[tokio::test]
async fn health_delivery_and_repeated_exit_use_the_box_facade() {
    let (_home, bx, mut watcher) = watched_box().await;
    let runtime = bx.runtime.clone();
    let id = bx.id().clone();
    let run = watcher.run;
    drop(bx);
    let health = runtime
        .apply_box_observation(
            &id,
            run,
            BoxEvent::Health {
                healthy: false,
                retries: 2,
            },
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(health.failures, 1);
    assert_eq!(
        runtime.box_manager.update_box(&id).unwrap().status,
        BoxStatus::Running
    );
    // A user handle can arrive between reports; repeated exit delivery is idempotent.
    let handle = runtime.get(id.as_str()).await.unwrap().unwrap();
    watcher.on_shim_exit().await;
    let stopped = runtime.box_manager.update_box(&id).unwrap();
    assert_eq!(stopped.status, BoxStatus::Stopped);
    runtime
        .apply_box_observation(
            &id,
            run,
            BoxEvent::Exited {
                health_checked: false,
                admission: watcher.locker.acquire().await,
            },
        )
        .await
        .unwrap();
    let repeated = runtime.box_manager.update_box(&id).unwrap();
    assert_eq!(repeated.status, stopped.status);
    assert_eq!(repeated.exit_code, stopped.exit_code);
    assert_eq!(
        runtime
            .runtime_metrics
            .boxes_stopped
            .load(std::sync::atomic::Ordering::Relaxed),
        0
    );
    drop(handle);
}

#[tokio::test]
async fn retained_handle_stop_is_idempotent_after_natural_auto_removal() {
    let (_home, bx, watcher) = watched_box_with_policy(true).await;
    watcher.spawn().await.expect("watcher task");
    assert!(
        bx.runtime.box_manager.box_by_id(bx.id()).unwrap().is_none(),
        "the production watcher must complete automatic removal first"
    );

    bx.stop()
        .await
        .expect("stop must remain idempotent after natural automatic removal");
}

#[tokio::test]
async fn retained_handle_stop_preserves_unrelated_missing_state() {
    let (_home, bx, watcher) = watched_box_with_policy(false).await;
    watcher.spawn().await.expect("watcher task");
    assert_eq!(
        bx.runtime.box_manager.update_box(bx.id()).unwrap().status,
        BoxStatus::Stopped
    );
    assert!(!bx.shutdown_token.is_cancelled());
    bx.runtime.remove_box(bx.id(), false).unwrap();

    assert!(
        matches!(bx.stop().await, Err(BoxliteError::NotFound(_))),
        "separate removal without completed auto-removal must remain visible"
    );
}

#[tokio::test]
async fn watcher_waits_for_rebuilt_lock_before_committing_exit() {
    let (_home, bx, mut watcher) = watched_box_with_policy(true).await;
    std::fs::create_dir_all(&bx.config.box_home).unwrap();
    let id = watcher.locker.id();
    bx.runtime.lock_manager.free(id).unwrap();
    let replacement = bx.runtime.lock_manager.allocate_and_retrieve(id).unwrap();
    // Blocking acquisition exercises flock independently of the runtime's local queue.
    let held = LockGuard::new(replacement.as_ref());
    let path = bx.runtime.layout.locks_dir().join(id.to_string());
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o400)).unwrap();
    let mut exit = Box::pin(watcher.on_shim_exit());

    assert!(
        futures::poll!(&mut exit).is_pending(),
        "exit bypassed the rebuilt lock"
    );
    assert_eq!(
        bx.runtime.box_manager.update_box(bx.id()).unwrap().status,
        BoxStatus::Running
    );
    assert!(bx.config.box_home.is_dir());
    drop(held);
    timeout(Duration::from_secs(5), exit).await.unwrap();
    assert!(bx.runtime.box_manager.box_by_id(bx.id()).unwrap().is_none());
    assert!(!bx.config.box_home.exists());
}

#[tokio::test]
async fn watcher_rechecks_rebuilt_lock_after_waiting_for_disk() {
    let (_home, bx, mut watcher) = watched_box_with_policy(true).await;
    std::fs::create_dir_all(&bx.config.box_home).unwrap();
    let disk = bx.disk_locker().unwrap();
    let held_disk = LockGuard::new_async(disk.as_ref()).await;
    let id = watcher.locker.id();
    let mut exit = Box::pin(watcher.on_shim_exit());
    assert!(futures::poll!(&mut exit).is_pending());
    assert_eq!(
        bx.runtime.box_manager.update_box(bx.id()).unwrap().status,
        BoxStatus::Stopped
    );

    bx.runtime.lock_manager.free(id).unwrap();
    assert_eq!(bx.runtime.lock_manager.allocate().unwrap(), id);
    let replacement = bx.runtime.lock_manager.retrieve(id).unwrap();
    let held = LockGuard::new_async(replacement.as_ref()).await;
    drop(held_disk);
    assert!(
        futures::poll!(&mut exit).is_pending(),
        "cleanup bypassed the rebuilt lock"
    );
    assert!(bx.runtime.box_manager.box_by_id(bx.id()).unwrap().is_some());
    assert!(bx.config.box_home.is_dir());
    drop(held);
    timeout(Duration::from_secs(5), exit).await.unwrap();
    assert!(bx.runtime.box_manager.box_by_id(bx.id()).unwrap().is_none());
    assert!(!bx.config.box_home.exists());
}
