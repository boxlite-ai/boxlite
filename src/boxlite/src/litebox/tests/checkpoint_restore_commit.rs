use super::*;
use crate::disk::{Disk, DiskFormat, Qcow2Helper};
use crate::litebox::archive::{GUEST_ROOTFS_FILENAME, MEMORY_FILENAME, STATE_FILENAME};
use crate::litebox::checkpoint::LaunchDisks;
use crate::litebox::init::{BuiltBox, InitPipelineContext, deliver_restore_permit};
use crate::metrics::BoxMetricsStorage;
use crate::portal::GuestSession;
use crate::runtime::options::{BoxOptions, BoxliteOptions, RootfsSpec};
use crate::runtime::rt_impl::RuntimeImpl;
use crate::runtime::types::{BoxStatus, ContainerID};
use crate::util::{is_process_alive, process_start_time};
use crate::vmm::VmmKind;
use std::fs;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self(Some(child))
    }

    fn pid(&self) -> u32 {
        self.0.as_ref().expect("child present").id()
    }

    fn kill_and_wait(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.kill_and_wait();
    }
}

struct StartedListener {
    calls: Arc<AtomicUsize>,
}

impl EventListener for StartedListener {
    fn on_box_started(&self, _: &BoxID) {
        self.calls.fetch_add(1, Ordering::SeqCst);
    }

    fn on_box_stopped(&self, _: &BoxID, _: Option<i32>) {}
    fn on_box_removed(&self, _: &BoxID) {}
    fn on_exec_started(&self, _: &BoxID, _: &str, _: &[String]) {}
}

fn test_runtime(home: &Path) -> SharedRuntimeImpl {
    RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: home.to_path_buf(),
        ..Default::default()
    })
    .unwrap()
}

fn write_staged_checkpoint(checkpoint_dir: &Path) {
    fs::create_dir_all(checkpoint_dir).unwrap();
    fs::write(checkpoint_dir.join(STATE_FILENAME), b"state-bytes").unwrap();
    fs::write(checkpoint_dir.join(MEMORY_FILENAME), b"memory-bytes").unwrap();
    fs::write(checkpoint_dir.join(GUEST_ROOTFS_FILENAME), b"guest-bytes").unwrap();
}

fn spawn_sleeper() -> ChildGuard {
    let child = Command::new("sleep")
        .arg("60")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    ChildGuard::new(child)
}

fn write_mismatched_pid_file(path: &Path, pid: u32) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let start_time = process_start_time(pid).unwrap().saturating_add(54_321);
    fs::write(path, format!("{pid}\n{start_time}\n")).unwrap();
}

fn wait_until_dead(pid: u32) {
    let deadline = Instant::now() + Duration::from_secs(3);
    while is_process_alive(pid) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(!is_process_alive(pid), "process {pid} should have exited");
}

async fn create_restore_box(
    runtime: &SharedRuntimeImpl,
    mut options: BoxOptions,
) -> (SharedBoxImpl, Arc<AtomicUsize>) {
    if options.auto_delete.is_none() {
        options.auto_delete = Some(0);
    }
    let staging = tempfile::tempdir_in(runtime.layout.temp_dir()).unwrap();
    let handle = runtime
        .provision_box_with_restore(
            staging.path().to_owned(),
            None,
            options,
            None,
            None,
            None,
            None,
            Some(ContainerID::new()),
            None,
            Some(true),
        )
        .await
        .unwrap();
    let (config, mut state) = runtime.box_manager.box_by_id(handle.id()).unwrap().unwrap();
    state.rootfs_initialized = Some(true);
    runtime.box_manager.save_box(handle.id(), &state).unwrap();

    let started_calls = Arc::new(AtomicUsize::new(0));
    let mut bx = BoxImpl::new(
        config,
        state,
        Arc::clone(runtime),
        runtime.shutdown_token.child_token(),
    );
    bx.event_listeners.push(Arc::new(StartedListener {
        calls: Arc::clone(&started_calls),
    }));
    fs::create_dir_all(bx.layout.disks_dir()).unwrap();
    let _ = Qcow2Helper::create_disk(&bx.layout.disk_path(), true)
        .unwrap()
        .leak();
    write_staged_checkpoint(&bx.layout.checkpoint_dir());
    (Arc::new(bx), started_calls)
}

fn build_delivered_restore_box(bx: &SharedBoxImpl, deliver_db: bool) -> (ChildGuard, BuiltBox) {
    let (child, vm) =
        crate::vmm::controller::stand_in_shim(&bx.layout, bx.id(), bx.config.engine_kind);
    let pid = child.id();
    let guest = bx.layout.checkpoint_dir().join(GUEST_ROOTFS_FILENAME);
    let disks = LaunchDisks::open(&bx.layout, &bx.runtime.layout.bases_dir(), &guest).unwrap();

    let mut ctx =
        InitPipelineContext::new(bx.config.clone(), Arc::clone(&bx.runtime), true, true, None);
    ctx.guard.set_layout(bx.layout.clone());
    ctx.guard.set_vm(vm);
    ctx.guest_session = Some(GuestSession::new(bx.config.transport()));
    ctx.container_disk = Some(Disk::new(bx.layout.disk_path(), DiskFormat::Qcow2, true));
    ctx.guest_disk = Some(Disk::new(guest, DiskFormat::Ext4, true));

    if deliver_db {
        deliver_restore_permit(&bx.runtime, bx.id(), &bx.layout, disks, pid, &mut ctx.guard)
            .unwrap();
    } else {
        let running = disks.bind(&bx.layout, pid).unwrap();
        ctx.guard.mark_checkpoint_restore_spawned();
        ctx.guard.checkpoint_disks = Some(running);
    }

    let built = BuiltBox::from_context(
        &mut ctx,
        BoxStatus::Configured,
        BoxMetricsStorage::new(),
        false,
    )
    .unwrap();
    (ChildGuard::new(child), built)
}

async fn make_paused_checkpoint_box(runtime: &SharedRuntimeImpl) -> SharedBoxImpl {
    let options = BoxOptions {
        rootfs: RootfsSpec::Image("alpine:latest".into()),
        detach: true,
        ..Default::default()
    };
    let (bx, _) = create_restore_box(runtime, options).await;
    let mut state = runtime.box_manager.update_box(bx.id()).unwrap();
    state.status = BoxStatus::Paused;
    state.pending_memory_restore = false;
    state.started_at = None;
    runtime.box_manager.save_box(bx.id(), &state).unwrap();
    *bx.state.write() = state;
    bx
}

#[tokio::test]
async fn commit_restore_clears_state_and_memory_keeps_guest_rootfs_until_stop() {
    let home = tempfile::tempdir().unwrap();
    let runtime = test_runtime(home.path());
    let options = BoxOptions {
        rootfs: RootfsSpec::Image("alpine:latest".into()),
        detach: true,
        ..Default::default()
    };
    let (bx, started_calls) = create_restore_box(&runtime, options).await;
    let checkpoint_dir = bx.layout.checkpoint_dir();
    let (mut child, built) = build_delivered_restore_box(&bx, true);
    let pid = child.pid();

    let (live, container_started, _op_lock) =
        bx.commit_built_box(built, false, true).await.unwrap();
    assert!(!container_started);
    assert!(bx.container_start.initialized());
    assert_eq!(started_calls.load(Ordering::SeqCst), 1);

    let saved = runtime.box_manager.update_box(bx.id()).unwrap();
    assert_eq!(saved.status, BoxStatus::Running);
    assert_eq!(saved.pid, Some(pid));
    assert!(saved.started_at.is_some());
    assert!(!saved.pending_memory_restore);

    assert!(!checkpoint_dir.join(STATE_FILENAME).exists());
    assert!(!checkpoint_dir.join(MEMORY_FILENAME).exists());
    assert!(checkpoint_dir.join(GUEST_ROOTFS_FILENAME).is_file());

    // Simulate stop() after commit: removes entire checkpoint/ directory and shim.pid.
    let _ = bx.live.set(live);
    bx.stop_inner(None).await.unwrap();
    wait_until_dead(pid);
    child.kill_and_wait();

    let stopped = runtime.box_manager.update_box(bx.id()).unwrap();
    assert_eq!(stopped.status, BoxStatus::Stopped);
    assert_eq!(stopped.pid, None);
    assert!(!stopped.pending_memory_restore);
    assert!(!checkpoint_dir.exists());
    assert!(!bx.layout.pid_file_path().exists());
}

#[tokio::test]
async fn commit_restore_rejects_unconsumed_or_mismatched_db_row() {
    let home = tempfile::tempdir().unwrap();
    let runtime = test_runtime(home.path());
    let options = BoxOptions {
        rootfs: RootfsSpec::Image("alpine:latest".into()),
        detach: true,
        ..Default::default()
    };

    // Case 1: DB row still has pending_memory_restore=true and pid=None.
    let (bx, started_calls) = create_restore_box(&runtime, options.clone()).await;
    let (mut child, built) = build_delivered_restore_box(&bx, false);
    let pid = child.pid();
    let result = bx.commit_built_box(built, false, true).await;
    assert!(matches!(result, Err(BoxliteError::InvalidState(_))));
    assert_eq!(started_calls.load(Ordering::SeqCst), 0);
    assert!(!bx.container_start.initialized());
    wait_until_dead(pid);
    child.kill_and_wait();

    // Case 2: DB row consumed by a different PID.
    let (bx2, started_calls2) = create_restore_box(&runtime, options).await;
    let (mut child2, built2) = build_delivered_restore_box(&bx2, true);
    let pid2 = child2.pid();
    let mut tampered = runtime.box_manager.update_box(bx2.id()).unwrap();
    tampered.pid = Some(pid2.saturating_add(999));
    runtime.box_manager.save_box(bx2.id(), &tampered).unwrap();
    let result2 = bx2.commit_built_box(built2, false, true).await;
    assert!(matches!(result2, Err(BoxliteError::InvalidState(_))));
    assert_eq!(started_calls2.load(Ordering::SeqCst), 0);
    wait_until_dead(pid2);
    child2.kill_and_wait();
}

#[tokio::test]
async fn commit_restore_cancellation_rolls_back_before_save_and_before_disarm() {
    let home = tempfile::tempdir().unwrap();
    let runtime = test_runtime(home.path());

    // Cancel before DB save.
    let options = BoxOptions {
        rootfs: RootfsSpec::Image("alpine:latest".into()),
        detach: false,
        ..Default::default()
    };
    let (bx, started_calls) = create_restore_box(&runtime, options.clone()).await;
    let mut bx_mut = Arc::try_unwrap(bx).unwrap_or_else(|_| panic!("unique arc"));
    let shutdown = bx_mut.shutdown_token.clone();
    bx_mut.commit_before_save_hook = Some(Arc::new(move || shutdown.cancel()));
    let bx = Arc::new(bx_mut);
    let (mut child, built) = build_delivered_restore_box(&bx, true);
    let pid = child.pid();
    let err = bx.commit_built_box(built, false, true).await;
    assert!(matches!(err, Err(BoxliteError::Stopped(_))));
    assert_eq!(started_calls.load(Ordering::SeqCst), 0);
    wait_until_dead(pid);
    child.kill_and_wait();
    let after = runtime.box_manager.update_box(bx.id()).unwrap();
    assert_eq!(after.status, BoxStatus::Failed);
    assert_eq!(after.pid, None);
    assert!(!after.pending_memory_restore);
    assert!(!bx.layout.checkpoint_dir().exists());

    // Cancel after DB save and before guard disarm.
    let (bx2, started_calls2) = create_restore_box(&runtime, options).await;
    let mut bx2_mut = Arc::try_unwrap(bx2).unwrap_or_else(|_| panic!("unique arc"));
    let shutdown2 = bx2_mut.shutdown_token.clone();
    bx2_mut.commit_before_disarm_hook = Some(Arc::new(move || shutdown2.cancel()));
    let bx2 = Arc::new(bx2_mut);
    let (mut child2, built2) = build_delivered_restore_box(&bx2, true);
    let pid2 = child2.pid();
    let err2 = bx2.commit_built_box(built2, false, true).await;
    assert!(matches!(err2, Err(BoxliteError::Stopped(_))));
    assert_eq!(started_calls2.load(Ordering::SeqCst), 0);
    wait_until_dead(pid2);
    child2.kill_and_wait();
    let after2 = runtime.box_manager.update_box(bx2.id()).unwrap();
    assert_eq!(after2.status, BoxStatus::Failed);
    assert_eq!(after2.pid, None);
    assert!(!after2.pending_memory_restore);
    assert!(!bx2.layout.checkpoint_dir().exists());
}

#[tokio::test]
async fn stop_configured_pending_restore_preserves_checkpoint() {
    let home = tempfile::tempdir().unwrap();
    let runtime = test_runtime(home.path());
    let options = BoxOptions {
        rootfs: RootfsSpec::Image("alpine:latest".into()),
        detach: true,
        ..Default::default()
    };
    let (bx, _) = create_restore_box(&runtime, options).await;
    let checkpoint_dir = bx.layout.checkpoint_dir();

    bx.stop_inner(None).await.unwrap();

    let after = runtime.box_manager.update_box(bx.id()).unwrap();
    assert_eq!(after.status, BoxStatus::Configured);
    assert!(after.pending_memory_restore);
    assert!(checkpoint_dir.join(STATE_FILENAME).is_file());
    assert!(checkpoint_dir.join(MEMORY_FILENAME).is_file());
    assert!(checkpoint_dir.join(GUEST_ROOTFS_FILENAME).is_file());
}

#[tokio::test]
async fn stop_paused_restore_four_quadrants() {
    let home = tempfile::tempdir().unwrap();
    let runtime = test_runtime(home.path());

    // 1. Live shim with matching start_time -> stopped via VmHandle and cleaned.
    let live_bx = make_paused_checkpoint_box(&runtime).await;
    let (mut live_child, _vm) = crate::vmm::controller::stand_in_shim(
        &live_bx.layout,
        live_bx.id(),
        live_bx.config.engine_kind,
    );
    let live_pid = live_child.id();
    let mut state = live_bx.state.read().clone();
    state.set_pid(Some(live_pid));
    runtime.box_manager.save_box(live_bx.id(), &state).unwrap();
    *live_bx.state.write() = state;
    live_bx.stop_inner(None).await.unwrap();
    wait_until_dead(live_pid);
    live_child.kill().ok();
    live_child.wait().ok();
    let after = runtime.box_manager.update_box(live_bx.id()).unwrap();
    assert_eq!(after.status, BoxStatus::Stopped);
    assert_eq!(after.pid, None);
    assert!(!live_bx.layout.checkpoint_dir().exists());
    assert!(!live_bx.layout.pid_file_path().exists());

    // 2. Dead shim with start_time -> settles cleanly.
    let dead_bx = make_paused_checkpoint_box(&runtime).await;
    let mut state = dead_bx.state.read().clone();
    state.set_pid(Some(999_999));
    fs::write(dead_bx.layout.pid_file_path(), "999999\n1\n").unwrap();
    runtime.box_manager.save_box(dead_bx.id(), &state).unwrap();
    *dead_bx.state.write() = state;
    dead_bx.stop_inner(None).await.unwrap();
    assert_eq!(
        runtime.box_manager.update_box(dead_bx.id()).unwrap().status,
        BoxStatus::Stopped
    );
    assert!(!dead_bx.layout.checkpoint_dir().exists());
    assert!(!dead_bx.layout.pid_file_path().exists());

    // 3. Reused PID (start_time mismatch) -> #3482: cleans without killing unrelated process.
    let reused_bx = make_paused_checkpoint_box(&runtime).await;
    let mut unrelated = spawn_sleeper();
    let reused_pid = unrelated.pid();
    write_mismatched_pid_file(&reused_bx.layout.pid_file_path(), reused_pid);
    let mut state = reused_bx.state.read().clone();
    state.set_pid(Some(reused_pid));
    runtime
        .box_manager
        .save_box(reused_bx.id(), &state)
        .unwrap();
    *reused_bx.state.write() = state;
    reused_bx.stop_inner(None).await.unwrap();
    assert!(
        is_process_alive(reused_pid),
        "unrelated reused PID must stay alive"
    );
    assert_eq!(
        runtime
            .box_manager
            .update_box(reused_bx.id())
            .unwrap()
            .status,
        BoxStatus::Stopped
    );
    assert!(!reused_bx.layout.checkpoint_dir().exists());
    assert!(!reused_bx.layout.pid_file_path().exists());
    unrelated.kill_and_wait();

    // 4. Missing shim.pid + live state.pid -> refuses safely without cancelling tokens or deleting checkpoint.
    let missing_bx = make_paused_checkpoint_box(&runtime).await;
    let mut alive = spawn_sleeper();
    let alive_pid = alive.pid();
    let mut state = missing_bx.state.read().clone();
    state.set_pid(Some(alive_pid));
    runtime
        .box_manager
        .save_box(missing_bx.id(), &state)
        .unwrap();
    *missing_bx.state.write() = state;
    let result = missing_bx.stop_inner(None).await;
    assert!(matches!(result, Err(BoxliteError::InvalidState(_))));
    assert!(is_process_alive(alive_pid));
    assert!(!missing_bx.shutdown_token.is_cancelled());
    assert!(!missing_bx.exec_shutdown_token.is_cancelled());
    assert!(
        missing_bx
            .layout
            .checkpoint_dir()
            .join(STATE_FILENAME)
            .is_file()
    );
    alive.kill_and_wait();
}

#[tokio::test]
async fn remove_force_paused_restore_four_quadrants_db_and_in_memory() {
    let home = tempfile::tempdir().unwrap();
    let runtime = test_runtime(home.path());

    // 1. Live shim with matching start_time (DB-backed) -> stopped and removed.
    let live_bx = make_paused_checkpoint_box(&runtime).await;
    let (mut live_child, _vm) = crate::vmm::controller::stand_in_shim(
        &live_bx.layout,
        live_bx.id(),
        live_bx.config.engine_kind,
    );
    let live_pid = live_child.id();
    let mut state = live_bx.state.read().clone();
    state.set_pid(Some(live_pid));
    runtime.box_manager.save_box(live_bx.id(), &state).unwrap();
    *live_bx.state.write() = state;
    // Non-force remove must fail.
    assert!(matches!(
        runtime.remove_box(live_bx.id(), false),
        Err(BoxliteError::InvalidState(_))
    ));
    runtime.remove_box(live_bx.id(), true).unwrap();
    wait_until_dead(live_pid);
    live_child.kill().ok();
    live_child.wait().ok();
    assert!(
        runtime
            .box_manager
            .box_by_id(live_bx.id())
            .unwrap()
            .is_none()
    );
    assert!(!live_bx.config.box_home.exists());

    // 2. Dead shim with start_time (DB-backed) -> removed cleanly.
    let dead_bx = make_paused_checkpoint_box(&runtime).await;
    let mut state = dead_bx.state.read().clone();
    state.set_pid(Some(999_999));
    fs::write(dead_bx.layout.pid_file_path(), "999999\n1\n").unwrap();
    runtime.box_manager.save_box(dead_bx.id(), &state).unwrap();
    runtime.remove_box(dead_bx.id(), true).unwrap();
    assert!(
        runtime
            .box_manager
            .box_by_id(dead_bx.id())
            .unwrap()
            .is_none()
    );
    assert!(!dead_bx.config.box_home.exists());

    // 3. Reused PID (DB-backed) -> #3482: removed cleanly without killing unrelated process.
    let reused_bx = make_paused_checkpoint_box(&runtime).await;
    let mut unrelated = spawn_sleeper();
    let reused_pid = unrelated.pid();
    write_mismatched_pid_file(&reused_bx.layout.pid_file_path(), reused_pid);
    let mut state = reused_bx.state.read().clone();
    state.set_pid(Some(reused_pid));
    runtime
        .box_manager
        .save_box(reused_bx.id(), &state)
        .unwrap();
    runtime.remove_box(reused_bx.id(), true).unwrap();
    assert!(
        is_process_alive(reused_pid),
        "unrelated reused PID must stay alive"
    );
    assert!(
        runtime
            .box_manager
            .box_by_id(reused_bx.id())
            .unwrap()
            .is_none()
    );
    assert!(!reused_bx.config.box_home.exists());
    unrelated.kill_and_wait();

    // 4. Missing shim.pid + live state.pid (DB-backed) -> refused without polluting cache or exec token.
    let missing_bx = make_paused_checkpoint_box(&runtime).await;
    let mut alive = spawn_sleeper();
    let alive_pid = alive.pid();
    let mut state = missing_bx.state.read().clone();
    state.set_pid(Some(alive_pid));
    runtime
        .box_manager
        .save_box(missing_bx.id(), &state)
        .unwrap();
    let exec_token = CancellationToken::new();
    runtime.insert_cached_box_for_test(&missing_bx, Some(exec_token.clone()));
    let result = runtime.remove_box(missing_bx.id(), true);
    assert!(matches!(result, Err(BoxliteError::InvalidState(_))));
    assert!(is_process_alive(alive_pid));
    assert!(!exec_token.is_cancelled());
    assert!(runtime.cached_box_impl(missing_bx.id()).is_some());
    assert!(
        missing_bx
            .layout
            .checkpoint_dir()
            .join(STATE_FILENAME)
            .is_file()
    );
    alive.kill_and_wait();

    // 5. In-memory-only Paused box: missing shim.pid refused, reused PID allowed, live shim stopped.
    let mem_id = crate::runtime::id::BoxIDMint::mint();
    let mem_config = BoxConfig {
        network_policy: None,
        box_home: runtime.layout.boxes_dir().join(mem_id.as_str()),
        id: mem_id,
        name: None,
        created_at: chrono::Utc::now(),
        container: crate::litebox::config::ContainerRuntimeConfig {
            id: ContainerID::new(),
        },
        options: BoxOptions {
            rootfs: RootfsSpec::Image("alpine:latest".into()),
            auto_delete: Some(0),
            ..Default::default()
        },
        engine_kind: VmmKind::default(),
    };
    let mut mem_state = BoxState::new();
    mem_state.status = BoxStatus::Paused;
    let mut mem_alive = spawn_sleeper();
    mem_state.pid = Some(mem_alive.pid());
    let mem_bx = Arc::new(BoxImpl::new(
        mem_config,
        mem_state,
        Arc::clone(&runtime),
        runtime.shutdown_token.child_token(),
    ));
    write_staged_checkpoint(&mem_bx.layout.checkpoint_dir());
    let mem_exec_token = CancellationToken::new();
    runtime.insert_cached_box_for_test(&mem_bx, Some(mem_exec_token.clone()));
    // Missing shim.pid -> refused without evicting cache or cancelling exec token.
    assert!(matches!(
        runtime.remove_box(mem_bx.id(), true),
        Err(BoxliteError::InvalidState(_))
    ));
    assert!(!mem_exec_token.is_cancelled());
    assert!(runtime.cached_box_impl(mem_bx.id()).is_some());
    assert!(mem_bx.layout.checkpoint_dir().exists());

    // Mismatched shim.pid (PID reuse) -> removed without killing unrelated process.
    write_mismatched_pid_file(&mem_bx.layout.pid_file_path(), mem_alive.pid());
    runtime.remove_box(mem_bx.id(), true).unwrap();
    assert!(is_process_alive(mem_alive.pid()));
    assert!(!mem_bx.config.box_home.exists());
    mem_alive.kill_and_wait();

    // Live shim (in-memory-only) -> stopped via VmHandle and removed.
    let mem_live_id = crate::runtime::id::BoxIDMint::mint();
    let mem_live_config = BoxConfig {
        network_policy: None,
        box_home: runtime.layout.boxes_dir().join(mem_live_id.as_str()),
        id: mem_live_id,
        name: None,
        created_at: chrono::Utc::now(),
        container: crate::litebox::config::ContainerRuntimeConfig {
            id: ContainerID::new(),
        },
        options: BoxOptions {
            rootfs: RootfsSpec::Image("alpine:latest".into()),
            auto_delete: Some(0),
            ..Default::default()
        },
        engine_kind: VmmKind::default(),
    };
    let mut mem_live_state = BoxState::new();
    mem_live_state.status = BoxStatus::Paused;
    let mem_live_bx = Arc::new(BoxImpl::new(
        mem_live_config,
        mem_live_state,
        Arc::clone(&runtime),
        runtime.shutdown_token.child_token(),
    ));
    let (mut mem_live_child, _vm) = crate::vmm::controller::stand_in_shim(
        &mem_live_bx.layout,
        mem_live_bx.id(),
        mem_live_bx.config.engine_kind,
    );
    let mem_live_pid = mem_live_child.id();
    mem_live_bx.state.write().pid = Some(mem_live_pid);
    write_staged_checkpoint(&mem_live_bx.layout.checkpoint_dir());
    runtime.insert_cached_box_for_test(&mem_live_bx, None);
    runtime.remove_box(mem_live_bx.id(), true).unwrap();
    wait_until_dead(mem_live_pid);
    mem_live_child.kill().ok();
    mem_live_child.wait().ok();
    assert!(!mem_live_bx.config.box_home.exists());
}

#[tokio::test]
async fn implicit_exec_allows_pending_memory_restore_with_user_main_command() {
    let home = tempfile::tempdir().unwrap();
    let runtime = test_runtime(home.path());
    let options = BoxOptions {
        rootfs: RootfsSpec::Image("alpine:latest".into()),
        cmd: Some(vec!["/bin/sh".into(), "-c".into(), "echo once".into()]),
        ..Default::default()
    };
    let (bx, _) = create_restore_box(&runtime, options).await;

    assert!(bx.ensure_usable_without_rerunning_main("exec").is_ok());

    bx.state.write().pending_memory_restore = false;
    assert!(matches!(
        bx.ensure_usable_without_rerunning_main("exec"),
        Err(BoxliteError::InvalidState(_))
    ));
}

#[tokio::test]
async fn remove_force_paused_without_checkpoint_dir_refuses_unverified_live_pid() {
    let home = tempfile::tempdir().unwrap();
    let runtime = test_runtime(home.path());

    // DB-backed Paused box: no checkpoint/ dir, no shim.pid, live state.pid.
    let db_bx = make_paused_checkpoint_box(&runtime).await;
    fs::remove_dir_all(db_bx.layout.checkpoint_dir()).unwrap();
    assert!(!db_bx.layout.checkpoint_dir().exists());
    assert!(!db_bx.layout.pid_file_path().exists());
    let mut db_alive = spawn_sleeper();
    let db_pid = db_alive.pid();
    let mut state = db_bx.state.read().clone();
    state.set_pid(Some(db_pid));
    runtime.box_manager.save_box(db_bx.id(), &state).unwrap();
    *db_bx.state.write() = state;
    let db_exec_token = CancellationToken::new();
    runtime.insert_cached_box_for_test(&db_bx, Some(db_exec_token.clone()));

    let err = runtime.remove_box(db_bx.id(), true);
    assert!(matches!(err, Err(BoxliteError::InvalidState(_))));
    assert!(
        is_process_alive(db_pid),
        "DB-backed remove(force=true) must not signal unverified live PID without checkpoint/"
    );
    assert!(!db_exec_token.is_cancelled());
    assert!(runtime.cached_box_impl(db_bx.id()).is_some());
    assert!(runtime.box_manager.box_by_id(db_bx.id()).unwrap().is_some());
    db_alive.kill_and_wait();

    // In-memory-only Paused box: no checkpoint/ dir, no shim.pid, live state.pid.
    let mem_id = crate::runtime::id::BoxIDMint::mint();
    let mem_config = BoxConfig {
        network_policy: None,
        box_home: runtime.layout.boxes_dir().join(mem_id.as_str()),
        id: mem_id,
        name: None,
        created_at: chrono::Utc::now(),
        container: crate::litebox::config::ContainerRuntimeConfig {
            id: ContainerID::new(),
        },
        options: BoxOptions {
            rootfs: RootfsSpec::Image("alpine:latest".into()),
            auto_delete: Some(0),
            ..Default::default()
        },
        engine_kind: VmmKind::default(),
    };
    let mut mem_alive = spawn_sleeper();
    let mem_pid = mem_alive.pid();
    let mut mem_state = BoxState::new();
    mem_state.status = BoxStatus::Paused;
    mem_state.pid = Some(mem_pid);
    let mem_bx = Arc::new(BoxImpl::new(
        mem_config,
        mem_state,
        Arc::clone(&runtime),
        runtime.shutdown_token.child_token(),
    ));
    assert!(!mem_bx.layout.checkpoint_dir().exists());
    assert!(!mem_bx.layout.pid_file_path().exists());
    let mem_exec_token = CancellationToken::new();
    runtime.insert_cached_box_for_test(&mem_bx, Some(mem_exec_token.clone()));

    let err = runtime.remove_box(mem_bx.id(), true);
    assert!(matches!(err, Err(BoxliteError::InvalidState(_))));
    assert!(
        is_process_alive(mem_pid),
        "in-memory remove(force=true) must not signal unverified live PID without checkpoint/"
    );
    assert!(!mem_exec_token.is_cancelled());
    assert!(runtime.cached_box_impl(mem_bx.id()).is_some());
    mem_alive.kill_and_wait();
}

#[tokio::test]
async fn paused_stop_and_remove_refuse_live_db_pid_when_shim_pid_is_dead() {
    let home = tempfile::tempdir().unwrap();
    let runtime = test_runtime(home.path());

    // Live DB PID A paired with a dead PID B (with start_time) in shim.pid.
    let bx = make_paused_checkpoint_box(&runtime).await;
    let mut alive_a = spawn_sleeper();
    let pid_a = alive_a.pid();
    let dead_pid_b = 999_999u32;
    assert_ne!(pid_a, dead_pid_b);
    assert!(!is_process_alive(dead_pid_b));
    fs::write(bx.layout.pid_file_path(), format!("{dead_pid_b}\n1\n")).unwrap();
    let mut state = bx.state.read().clone();
    state.set_pid(Some(pid_a));
    runtime.box_manager.save_box(bx.id(), &state).unwrap();
    *bx.state.write() = state;

    // stop() must refuse as UnverifiedLive without mutating state or checkpoint/.
    let stop_err = bx.stop_inner(None).await;
    assert!(matches!(stop_err, Err(BoxliteError::InvalidState(_))));
    assert!(is_process_alive(pid_a));
    assert!(!bx.shutdown_token.is_cancelled());
    assert!(!bx.exec_shutdown_token.is_cancelled());
    assert!(bx.layout.checkpoint_dir().join(STATE_FILENAME).is_file());
    let after_stop = runtime.box_manager.update_box(bx.id()).unwrap();
    assert_eq!(after_stop.status, BoxStatus::Paused);
    assert_eq!(after_stop.pid, Some(pid_a));

    // remove(force=true) must also refuse as UnverifiedLive without mutating cache or checkpoint/.
    let exec_token = CancellationToken::new();
    runtime.insert_cached_box_for_test(&bx, Some(exec_token.clone()));
    let remove_err = runtime.remove_box(bx.id(), true);
    assert!(matches!(remove_err, Err(BoxliteError::InvalidState(_))));
    assert!(is_process_alive(pid_a));
    assert!(!exec_token.is_cancelled());
    assert!(runtime.cached_box_impl(bx.id()).is_some());
    assert!(bx.layout.checkpoint_dir().join(STATE_FILENAME).is_file());
    let after_remove = runtime.box_manager.update_box(bx.id()).unwrap();
    assert_eq!(after_remove.status, BoxStatus::Paused);
    assert_eq!(after_remove.pid, Some(pid_a));

    alive_a.kill_and_wait();
}

#[tokio::test]
async fn confirm_restore_rejects_replaced_guest_disk_path_after_bind() {
    let home = tempfile::tempdir().unwrap();
    let runtime = test_runtime(home.path());
    let options = BoxOptions {
        rootfs: RootfsSpec::Image("alpine:latest".into()),
        detach: true,
        ..Default::default()
    };
    let (bx, _) = create_restore_box(&runtime, options).await;
    let (mut child, built) = build_delivered_restore_box(&bx, true);
    let pid = child.pid();
    let guest = bx.layout.checkpoint_dir().join(GUEST_ROOTFS_FILENAME);
    let original_bytes = fs::read(&guest).unwrap();

    // Replace the guest-rootfs path with a new inode of the same length;
    // the already-pinned descriptor retains its original size and mtime.
    fs::remove_file(&guest).unwrap();
    fs::write(&guest, vec![b'x'; original_bytes.len()]).unwrap();

    let result = built.confirm_restore(&bx.layout, pid);
    drop(built);
    wait_until_dead(pid);
    child.kill_and_wait();

    assert!(
        matches!(
            result,
            Err(BoxliteError::InvalidState(ref message))
                if message.contains("unverified VM checkpoint generation")
        ),
        "expected InvalidState for replaced guest disk path, got: {result:?}"
    );
}
