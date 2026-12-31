use super::tests::{StartGate, running_box_for_start_test};
use super::*;
use crate::litebox::archive::{
    FullCheckpointManifest, GUEST_ROOTFS_FILENAME, MEMORY_FILENAME, STATE_FILENAME,
    extract_with_manifest_precheck, sha256_file, sparse_sha256_file,
};
use crate::litebox::clone_export::do_export_full_finalize;
use crate::runtime::options::{
    BoxOptions, BoxliteOptions, ExportOptions, NetworkMode, OutboundNetworkConfig, Secret,
};
use crate::runtime::rt_impl::RuntimeImpl;
use crate::vmm::VmmKind;
use crate::vmm::checkpoint::{
    capture_checkpoint, checkpoint_capture_dir, checkpoint_capture_files,
};
use crate::vmm::vmm_socket::{self, ControlError, ControlOp, ControlReply, VmCommand, VmReply};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicUsize},
        mpsc,
    },
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum BackendState {
    Running,
    Paused,
    Terminated,
}

struct Backend {
    entered: tokio::sync::mpsc::UnboundedSender<PathBuf>,
    release: mpsc::Receiver<()>,
    disk: PathBuf,
    tmp_dir: PathBuf,
    resumed: Arc<AtomicBool>,
    pause_count: Arc<AtomicUsize>,
    save_error: Option<ControlError>,
    on_resume: fn(&Path),
    state: BackendState,
}

impl Backend {
    fn execute(&mut self, command: VmCommand) -> Result<VmReply, ControlError> {
        let rejected = || ControlError::InvalidInput("stale or out-of-order VM operation".into());
        match (self.state, command) {
            (BackendState::Terminated, _) => Err(rejected()),
            (BackendState::Running, VmCommand::Pause) => {
                self.pause_count.fetch_add(1, Ordering::SeqCst);
                self.state = BackendState::Paused;
                Ok(VmReply::Paused)
            }
            (BackendState::Paused, VmCommand::Save) => {
                let result = capture_checkpoint(
                    &self.tmp_dir,
                    |target| {
                        let parent = target.state_path.parent().unwrap().to_path_buf();
                        self.entered.send(parent).unwrap();
                        self.release.recv_timeout(Duration::from_secs(10)).unwrap();
                        if let Some(err) = self.save_error.take() {
                            return Err(err);
                        }
                        fs::write(&target.state_path, b"state-bytes").unwrap();
                        fs::write(&target.memory_path, b"memory-bytes").unwrap();
                        Ok(())
                    },
                    || false,
                );
                if matches!(result, Err(ControlError::ShimShutdown(_))) {
                    self.state = BackendState::Terminated;
                }
                result.map(|()| VmReply::Saved)
            }
            (BackendState::Paused, VmCommand::Resume) => {
                self.resumed.store(true, Ordering::SeqCst);
                let slot_dir = checkpoint_capture_dir(&self.tmp_dir);
                (self.on_resume)(&slot_dir);
                // Any flatten that reopens the top after resume will read garbage.
                fs::write(&self.disk, b"guest wrote after resume").unwrap();
                self.state = BackendState::Running;
                Ok(VmReply::Resumed)
            }
            _ => Err(rejected()),
        }
    }
}

struct InstalledVm {
    entered: tokio::sync::mpsc::UnboundedReceiver<PathBuf>,
    release: mpsc::Sender<()>,
    resumed: Arc<AtomicBool>,
    pause_count: Arc<AtomicUsize>,
}

fn prepare_checkpoint_disks(bx: &BoxImpl) -> PathBuf {
    use crate::disk::{BackingFormat, Qcow2Helper};
    use crate::util::{PidFileWriter, ShimPidRecord};

    let pid = std::process::id();
    let mut state = bx.state.read().clone();
    state.set_pid(Some(pid));
    state.active_guest_rootfs = Some(true);
    bx.runtime.box_manager.save_box(bx.id(), &state).unwrap();
    *bx.state.write() = state;
    bx.layout.prepare().unwrap();
    bx.layout.sockets().ensure().unwrap();
    PidFileWriter::at(&bx.layout.pid_file_path())
        .unwrap()
        .write_shim(&ShimPidRecord::current())
        .unwrap();
    let bases = bx.runtime.layout.bases_dir();
    fs::create_dir_all(&bases).unwrap();
    let base = bases.join("test.raw");
    fs::write(&base, vec![17u8; 262144]).unwrap();
    let ckpt_dir = bx.layout.checkpoint_dir();
    fs::create_dir_all(&ckpt_dir).unwrap();
    let root = ckpt_dir.join(GUEST_ROOTFS_FILENAME);
    fs::write(&root, b"guest disk").unwrap();
    let top = bx.layout.disk_path();
    Qcow2Helper::create_cow_child_disk(&base, BackingFormat::Raw, &top, 262144)
        .unwrap()
        .leak();
    top
}

fn install_vm(bx: &BoxImpl) -> InstalledVm {
    install_vm_with(bx, None, |_| {})
}

fn install_vm_with(
    bx: &BoxImpl,
    save_error: Option<ControlError>,
    on_resume: fn(&Path),
) -> InstalledVm {
    let top = prepare_checkpoint_disks(bx);
    install_vm_server(bx, top, save_error, on_resume)
}

fn install_vm_server(
    bx: &BoxImpl,
    top: PathBuf,
    save_error: Option<ControlError>,
    on_resume: fn(&Path),
) -> InstalledVm {
    let (entered, receiver) = tokio::sync::mpsc::unbounded_channel();
    let (sender, release) = mpsc::channel();
    let resumed = Arc::new(AtomicBool::new(false));
    let pause_count = Arc::new(AtomicUsize::new(0));
    let mut backend = Backend {
        entered,
        release,
        disk: top,
        tmp_dir: bx.layout.tmp_dir(),
        resumed: Arc::clone(&resumed),
        pause_count: Arc::clone(&pause_count),
        save_error,
        on_resume,
        state: BackendState::Running,
    };
    vmm_socket::serve(&bx.layout.sockets().vmm_sock(), move |op, _| {
        let ControlOp::Vm { command } = op else {
            panic!()
        };
        let reply = backend.execute(command)?;
        Ok(ControlReply::Vm(reply))
    })
    .unwrap();
    InstalledVm {
        entered: receiver,
        release: sender,
        resumed,
        pause_count,
    }
}

#[tokio::test]
async fn checkpoint_resume_cannot_substitute_a_different_save_slot_generation() {
    let gate = Arc::new(StartGate::default());
    gate.release.add_permits(1);
    let fixture = running_box_for_start_test(gate).await;
    let bx = &fixture.box_impl;
    let mut vm = install_vm_with(bx, None, |slot_dir| {
        if slot_dir.exists() {
            fs::remove_dir_all(slot_dir).unwrap();
        }
        fs::create_dir_all(slot_dir).unwrap();
        fs::write(slot_dir.join(STATE_FILENAME), b"other-state").unwrap();
        fs::write(slot_dir.join(MEMORY_FILENAME), b"other-memory").unwrap();
    });
    vm.release.send(()).unwrap();
    let captured = bx
        .capture_full_checkpoint_with_platform("linux-x86_64-kvm")
        .await
        .unwrap();
    assert!(vm.entered.try_recv().is_ok());
    assert!(!checkpoint_capture_dir(&bx.layout.tmp_dir()).exists());
    assert_eq!(fs::read(&captured.state_path).unwrap(), b"state-bytes");
    assert_eq!(fs::read(&captured.memory_path).unwrap(), b"memory-bytes");
    assert_eq!(captured.state_size_bytes, 11);
    assert_eq!(captured.memory_size_bytes, 12);
}

#[tokio::test]
async fn checkpoint_capture_accepts_image_overlay_and_guest_from_distinct_stores() {
    use crate::disk::{BackingFormat, Qcow2Helper};
    use crate::util::{PidFileWriter, ShimPidRecord};
    let gate = Arc::new(StartGate::default());
    gate.release.add_permits(1);
    let fixture = running_box_for_start_test(gate).await;
    let bx = &fixture.box_impl;
    let pid = std::process::id();
    let mut state = bx.state.read().clone();
    state.set_pid(Some(pid));
    state.active_guest_rootfs = Some(true);
    bx.runtime.box_manager.save_box(bx.id(), &state).unwrap();
    *bx.state.write() = state;
    bx.layout.prepare().unwrap();
    bx.layout.sockets().ensure().unwrap();
    PidFileWriter::at(&bx.layout.pid_file_path())
        .unwrap()
        .write_shim(&ShimPidRecord::current())
        .unwrap();
    let images = bx.runtime.layout.image_layout().disk_images_dir();
    fs::create_dir_all(&images).unwrap();
    let base = images.join("sha256-abc123def456-r0.ext4");
    fs::write(&base, vec![17u8; 262144]).unwrap();
    let ckpt_dir = bx.layout.checkpoint_dir();
    fs::create_dir_all(&ckpt_dir).unwrap();
    fs::write(ckpt_dir.join(GUEST_ROOTFS_FILENAME), b"guest disk").unwrap();
    let top = bx.layout.disk_path();
    Qcow2Helper::create_cow_child_disk(&base, BackingFormat::Raw, &top, 262144)
        .unwrap()
        .leak();
    let vm = install_vm_server(bx, top, None, |_| {});
    vm.release.send(()).unwrap();
    let captured = bx
        .capture_full_checkpoint_with_platform("linux-x86_64-kvm")
        .await
        .expect("managed image-backed export must succeed");
    assert_eq!(
        fs::read(captured.guest_rootfs_path.as_ref().unwrap()).unwrap(),
        b"guest disk"
    );
    assert!(
        crate::disk::read_backing_file_path(&captured.disk_path)
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn checkpoint_resume_cannot_substitute_backing_files() {
    let gate = Arc::new(StartGate::default());
    gate.release.add_permits(1);
    let fixture = running_box_for_start_test(gate).await;
    let bx = &fixture.box_impl;
    let bases = bx.runtime.layout.bases_dir();
    let top = prepare_checkpoint_disks(bx);
    // Use a static holder so the `fn(&Path)` hook can locate `bases_dir`.
    static BASES_PATH: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);
    *BASES_PATH.lock().unwrap() = Some(bases);
    let vm = install_vm_server(bx, top, None, |_| {
        let bases = BASES_PATH.lock().unwrap().take().unwrap();
        let moved = bases.with_extension("moved");
        fs::rename(&bases, &moved).unwrap();
        fs::create_dir_all(&bases).unwrap();
        fs::write(bases.join("test.raw"), vec![99u8; 262144]).unwrap();
    });
    vm.release.send(()).unwrap();
    let captured = bx
        .capture_full_checkpoint_with_platform("linux-x86_64-kvm")
        .await
        .expect("export must flatten using backing fds validated while paused");
    assert!(
        crate::disk::read_backing_file_path(&captured.disk_path)
            .unwrap()
            .is_none()
    );
    assert!(
        fs::read(&captured.disk_path)
            .unwrap()
            .windows(4096)
            .any(|w| w == [17u8; 4096]),
        "flattened disk must contain data from the pre-resume backing fd"
    );
    assert!(
        !fs::read(&captured.disk_path)
            .unwrap()
            .windows(4096)
            .any(|w| w == [99u8; 4096]),
        "flattened disk must not read the post-resume replacement backing"
    );
}

#[tokio::test]
async fn checkpoint_capture_rejects_missing_or_mismatched_guest_rootfs_topology() {
    // Part A: active_guest_rootfs = None fails closed before Pause.
    let gate = Arc::new(StartGate::default());
    gate.release.add_permits(1);
    let fixture = running_box_for_start_test(gate).await;
    let bx = &fixture.box_impl;
    let mut vm = install_vm(bx);
    {
        let mut state = bx.state.read().clone();
        state.active_guest_rootfs = None;
        bx.runtime.box_manager.save_box(bx.id(), &state).unwrap();
        *bx.state.write() = state;
    }
    let err = bx
        .capture_full_checkpoint_with_platform("linux-x86_64-kvm")
        .await
        .err()
        .expect("missing active_guest_rootfs must fail closed");
    assert!(err.to_string().contains("topology"), "{err}");
    assert_eq!(vm.pause_count.load(Ordering::SeqCst), 0);
    assert!(vm.entered.try_recv().is_err());

    // Part B: active_guest_rootfs = Some(true) with missing guest-rootfs.ext4 fails before Pause.
    {
        let mut state = bx.state.read().clone();
        state.active_guest_rootfs = Some(true);
        bx.runtime.box_manager.save_box(bx.id(), &state).unwrap();
        *bx.state.write() = state;
    }
    fs::remove_file(bx.layout.checkpoint_dir().join(GUEST_ROOTFS_FILENAME)).unwrap();
    let err = bx
        .capture_full_checkpoint_with_platform("linux-x86_64-kvm")
        .await
        .err()
        .expect("active_guest_rootfs=true with missing file must fail");
    assert!(err.to_string().contains("guest rootfs"), "{err}");
    assert_eq!(vm.pause_count.load(Ordering::SeqCst), 0);
    assert!(vm.entered.try_recv().is_err());

    // Part C: active_guest_rootfs = Some(false) with leftover guest-rootfs.ext4 fails before Pause.
    {
        let mut state = bx.state.read().clone();
        state.active_guest_rootfs = Some(false);
        bx.runtime.box_manager.save_box(bx.id(), &state).unwrap();
        *bx.state.write() = state;
    }
    fs::write(
        bx.layout.checkpoint_dir().join(GUEST_ROOTFS_FILENAME),
        b"stale-guest",
    )
    .unwrap();
    let err = bx
        .capture_full_checkpoint_with_platform("linux-x86_64-kvm")
        .await
        .err()
        .expect("active_guest_rootfs=false with leftover file must fail");
    assert!(
        err.to_string()
            .contains("unexpected checkpoint guest rootfs"),
        "{err}"
    );
    assert_eq!(vm.pause_count.load(Ordering::SeqCst), 0);
    assert!(vm.entered.try_recv().is_err());
}

#[tokio::test]
async fn checkpoint_capture_accepts_app_snapshot_backing_with_default_and_custom_dir() {
    use crate::disk::{BackingFormat, Qcow2Helper};
    use crate::litebox::init::tasks::snapshot_template::{
        TEMPLATE_ROOT_QCOW2_FILE, TEMPLATE_ROOTS_DIR,
    };
    use crate::runtime::app_snapshot::{AppSnapshotConfig, AppSnapshotProfile};
    use crate::util::{PidFileWriter, ShimPidRecord};

    // Part A: default <home>/app-snapshots is always allowed even when app snapshots are disabled.
    let gate = Arc::new(StartGate::default());
    gate.release.add_permits(1);
    let fixture = running_box_for_start_test(gate).await;
    let bx = &fixture.box_impl;
    let pid = std::process::id();
    let mut state = bx.state.read().clone();
    state.set_pid(Some(pid));
    state.active_guest_rootfs = Some(false);
    bx.runtime.box_manager.save_box(bx.id(), &state).unwrap();
    *bx.state.write() = state;
    bx.layout.prepare().unwrap();
    bx.layout.sockets().ensure().unwrap();
    PidFileWriter::at(&bx.layout.pid_file_path())
        .unwrap()
        .write_shim(&ShimPidRecord::current())
        .unwrap();
    let bases = bx.runtime.layout.bases_dir();
    fs::create_dir_all(&bases).unwrap();
    let base = bases.join("base.ext4");
    fs::write(&base, vec![23u8; 262144]).unwrap();
    use std::os::unix::fs::PermissionsExt;
    let gen_dir = bx
        .runtime
        .layout
        .app_snapshots_dir()
        .join(TEMPLATE_ROOTS_DIR)
        .join("app-v1-default-gen");
    fs::create_dir_all(&gen_dir).unwrap();
    fs::set_permissions(
        bx.runtime.layout.app_snapshots_dir(),
        fs::Permissions::from_mode(0o700),
    )
    .unwrap();
    fs::set_permissions(
        bx.runtime
            .layout
            .app_snapshots_dir()
            .join(TEMPLATE_ROOTS_DIR),
        fs::Permissions::from_mode(0o700),
    )
    .unwrap();
    fs::set_permissions(&gen_dir, fs::Permissions::from_mode(0o700)).unwrap();
    let root_qcow2 = gen_dir.join(TEMPLATE_ROOT_QCOW2_FILE);
    Qcow2Helper::create_cow_child_disk(&base, BackingFormat::Raw, &root_qcow2, 262144)
        .unwrap()
        .leak();
    fs::set_permissions(&root_qcow2, fs::Permissions::from_mode(0o400)).unwrap();
    let top = bx.layout.disk_path();
    Qcow2Helper::create_cow_child_disk(&root_qcow2, BackingFormat::Qcow2, &top, 262144)
        .unwrap()
        .leak();
    let vm = install_vm_server(bx, top, None, |_| {});
    vm.release.send(()).unwrap();
    let captured = bx
        .capture_full_checkpoint_with_platform("linux-x86_64-kvm")
        .await
        .expect("default app-snapshots backing must export without app_snapshots enabled");
    assert!(captured.guest_rootfs_path.is_none());
    assert!(
        crate::disk::read_backing_file_path(&captured.disk_path)
            .unwrap()
            .is_none()
    );

    // Part B: execute full export through a runtime configured with a custom AppSnapshotConfig.dir.
    let custom_dir = tempfile::tempdir_in("/tmp").unwrap();
    let custom_canonical = custom_dir.path().canonicalize().unwrap();
    let runtime_home = tempfile::tempdir_in("/tmp").unwrap();
    let custom_cfg = AppSnapshotConfig {
        enabled: true,
        dir: Some(custom_canonical.clone()),
        kernel: None,
        security_enabled: false,
        profiles: vec![AppSnapshotProfile {
            image: "alpine:latest".into(),
            cpus: 1.0,
            memory_mib: 512,
            disk_size_gb: None,
            max_cpus: None,
            boot_memory_limit_mib: None,
            network_enabled: false,
            nested_virtualization: false,
            warmup_cmd: None,
            warmup_timeout_secs: None,
        }],
    };
    let custom_runtime = RuntimeImpl::new_for_test_with_app_snapshots(
        BoxliteOptions {
            home_dir: runtime_home.path().to_path_buf(),
            image_registries: vec![],
            ..Default::default()
        },
        Some(custom_cfg),
    )
    .unwrap();
    let mut custom_config = bx.config.clone();
    let custom_id = crate::BoxIDMint::mint();
    custom_config.id = custom_id.clone();
    custom_config.box_home = custom_runtime.layout.boxes_dir().join(custom_id.as_str());
    custom_config.options.network = crate::runtime::options::NetworkSpec::Disabled;
    let mut custom_state = crate::litebox::state::BoxState::new();
    custom_state.status = BoxStatus::Running;
    custom_state.set_pid(Some(pid));
    custom_state.active_guest_rootfs = Some(false);
    custom_state.mark_started();
    let lock_id = custom_runtime.lock_manager.allocate().unwrap();
    custom_runtime
        .disk_lock_manager
        .allocate_and_retrieve(lock_id)
        .unwrap();
    custom_state.set_lock_id(lock_id);
    custom_runtime
        .box_manager
        .add_box(&custom_config, &custom_state)
        .unwrap();
    let custom_bx = BoxImpl::new(
        custom_config,
        custom_state,
        custom_runtime.clone(),
        custom_runtime.shutdown_token.child_token(),
    );
    custom_bx.layout.prepare().unwrap();
    custom_bx.layout.sockets().ensure().unwrap();
    PidFileWriter::at(&custom_bx.layout.pid_file_path())
        .unwrap()
        .write_shim(&ShimPidRecord::current())
        .unwrap();
    let custom_bases = custom_runtime.layout.bases_dir();
    fs::create_dir_all(&custom_bases).unwrap();
    let custom_base = custom_bases.join("base.ext4");
    fs::write(&custom_base, vec![29u8; 262144]).unwrap();
    let custom_gen = custom_canonical
        .join(TEMPLATE_ROOTS_DIR)
        .join("app-v1-custom-gen");
    fs::create_dir_all(&custom_gen).unwrap();
    fs::set_permissions(&custom_canonical, fs::Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(
        custom_canonical.join(TEMPLATE_ROOTS_DIR),
        fs::Permissions::from_mode(0o700),
    )
    .unwrap();
    fs::set_permissions(&custom_gen, fs::Permissions::from_mode(0o700)).unwrap();
    let custom_root_qcow2 = custom_gen.join(TEMPLATE_ROOT_QCOW2_FILE);
    Qcow2Helper::create_cow_child_disk(
        &custom_base,
        BackingFormat::Raw,
        &custom_root_qcow2,
        262144,
    )
    .unwrap()
    .leak();
    fs::set_permissions(&custom_root_qcow2, fs::Permissions::from_mode(0o400)).unwrap();
    let custom_top = custom_bx.layout.disk_path();
    Qcow2Helper::create_cow_child_disk(
        &custom_root_qcow2,
        BackingFormat::Qcow2,
        &custom_top,
        262144,
    )
    .unwrap()
    .leak();
    let _server = spawn_attach_stub_guest(&custom_bx.layout.sockets().box_sock()).await;
    let custom_vm = install_vm_server(&custom_bx, custom_top, None, |_| {});
    custom_vm.release.send(()).unwrap();
    let custom_captured = tokio::time::timeout(
        Duration::from_secs(10),
        custom_bx.capture_full_checkpoint_with_platform("linux-x86_64-kvm"),
    )
    .await
    .expect("custom app-snapshots export timed out")
    .expect("custom app-snapshots backing must export");
    assert!(custom_captured.guest_rootfs_path.is_none());
    assert!(
        crate::disk::read_backing_file_path(&custom_captured.disk_path)
            .unwrap()
            .is_none()
    );
    assert!(
        fs::read(&custom_captured.disk_path)
            .unwrap()
            .windows(4096)
            .any(|w| w == [29u8; 4096])
    );
}

struct AttachStubGuest;

#[tonic::async_trait]
impl boxlite_shared::Guest for AttachStubGuest {
    async fn init(
        &self,
        _: tonic::Request<boxlite_shared::GuestInitRequest>,
    ) -> Result<tonic::Response<boxlite_shared::GuestInitResponse>, tonic::Status> {
        Err(tonic::Status::unimplemented("not used"))
    }

    async fn bootstrap(
        &self,
        _: tonic::Request<boxlite_shared::GuestBootstrapRequest>,
    ) -> Result<tonic::Response<boxlite_shared::GuestBootstrapResponse>, tonic::Status> {
        Err(tonic::Status::unimplemented("not used"))
    }

    async fn ping(
        &self,
        _: tonic::Request<boxlite_shared::PingRequest>,
    ) -> Result<tonic::Response<boxlite_shared::PingResponse>, tonic::Status> {
        Ok(tonic::Response::new(boxlite_shared::PingResponse {
            version: "0.14.0".to_string(),
            safe_managed_volume_sub_path: true,
            records_boot_mounts: true,
            ipv6: None,
        }))
    }

    async fn sync_clock(
        &self,
        _: tonic::Request<boxlite_shared::SyncClockRequest>,
    ) -> Result<tonic::Response<boxlite_shared::SyncClockResponse>, tonic::Status> {
        Err(tonic::Status::unimplemented("not used"))
    }

    async fn shutdown(
        &self,
        _: tonic::Request<boxlite_shared::ShutdownRequest>,
    ) -> Result<tonic::Response<boxlite_shared::ShutdownResponse>, tonic::Status> {
        Ok(tonic::Response::new(boxlite_shared::ShutdownResponse {}))
    }

    async fn quiesce(
        &self,
        _: tonic::Request<boxlite_shared::QuiesceRequest>,
    ) -> Result<tonic::Response<boxlite_shared::QuiesceResponse>, tonic::Status> {
        Err(tonic::Status::unimplemented("not used"))
    }

    async fn thaw(
        &self,
        _: tonic::Request<boxlite_shared::ThawRequest>,
    ) -> Result<tonic::Response<boxlite_shared::ThawResponse>, tonic::Status> {
        Err(tonic::Status::unimplemented("not used"))
    }

    async fn cpu_resources(
        &self,
        _: tonic::Request<boxlite_shared::CpuResourcesRequest>,
    ) -> Result<tonic::Response<boxlite_shared::CpuResourcesResponse>, tonic::Status> {
        Err(tonic::Status::unimplemented("not used"))
    }

    async fn set_online_cpus(
        &self,
        _: tonic::Request<boxlite_shared::SetOnlineCpusRequest>,
    ) -> Result<tonic::Response<boxlite_shared::SetOnlineCpusResponse>, tonic::Status> {
        Err(tonic::Status::unimplemented("not used"))
    }

    async fn memory_observation(
        &self,
        _: tonic::Request<boxlite_shared::MemoryObservationRequest>,
    ) -> Result<tonic::Response<boxlite_shared::MemoryObservationResponse>, tonic::Status> {
        Err(tonic::Status::unimplemented("not used"))
    }

    async fn set_container_memory_limit(
        &self,
        _: tonic::Request<boxlite_shared::SetContainerMemoryLimitRequest>,
    ) -> Result<tonic::Response<boxlite_shared::SetContainerMemoryLimitResponse>, tonic::Status>
    {
        Err(tonic::Status::unimplemented("not used"))
    }

    async fn resize_filesystem(
        &self,
        _: tonic::Request<boxlite_shared::ResizeFilesystemRequest>,
    ) -> Result<tonic::Response<boxlite_shared::ResizeFilesystemResponse>, tonic::Status> {
        Err(tonic::Status::unimplemented("not used"))
    }

    async fn get_metrics(
        &self,
        _: tonic::Request<boxlite_shared::GetMetricsRequest>,
    ) -> Result<tonic::Response<boxlite_shared::GetMetricsResponse>, tonic::Status> {
        Err(tonic::Status::unimplemented("not used"))
    }
}

#[tonic::async_trait]
impl boxlite_shared::Container for AttachStubGuest {
    async fn init(
        &self,
        _: tonic::Request<boxlite_shared::ContainerInitRequest>,
    ) -> Result<tonic::Response<boxlite_shared::ContainerInitResponse>, tonic::Status> {
        Err(tonic::Status::unimplemented("not used"))
    }

    async fn start(
        &self,
        request: tonic::Request<boxlite_shared::ContainerStartRequest>,
    ) -> Result<tonic::Response<boxlite_shared::ContainerStartResponse>, tonic::Status> {
        let container_id = request.into_inner().container_id;
        Ok(tonic::Response::new(
            boxlite_shared::ContainerStartResponse {
                result: Some(boxlite_shared::container_start_response::Result::Success(
                    boxlite_shared::ContainerStartSuccess { container_id },
                )),
            },
        ))
    }

    async fn mount(
        &self,
        _: tonic::Request<boxlite_shared::ContainerMountRequest>,
    ) -> Result<tonic::Response<boxlite_shared::ContainerMountResponse>, tonic::Status> {
        Err(tonic::Status::unimplemented("not used"))
    }

    async fn detach(
        &self,
        _: tonic::Request<boxlite_shared::ContainerDetachRequest>,
    ) -> Result<tonic::Response<boxlite_shared::ContainerDetachResponse>, tonic::Status> {
        Err(tonic::Status::unimplemented("not used"))
    }

    async fn post_restore(
        &self,
        _: tonic::Request<boxlite_shared::ContainerPostRestoreRequest>,
    ) -> Result<tonic::Response<boxlite_shared::ContainerPostRestoreResponse>, tonic::Status> {
        Err(tonic::Status::unimplemented("not used"))
    }
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);
impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn spawn_attach_stub_guest(sock_path: &Path) -> AbortOnDrop {
    let _ = fs::remove_file(sock_path);
    let listener = tokio::net::UnixListener::bind(sock_path).expect("bind attach stub guest");
    let incoming = tokio_stream::wrappers::UnixListenerStream::new(listener);
    let handle = tokio::spawn(async move {
        let _ = tonic::transport::Server::builder()
            .add_service(boxlite_shared::GuestServer::new(AttachStubGuest))
            .add_service(boxlite_shared::ContainerServer::new(AttachStubGuest))
            .serve_with_incoming(incoming)
            .await;
    });
    AbortOnDrop(handle)
}

#[tokio::test]
async fn checkpoint_capture_uses_existing_live_state_locked_when_live_empty() {
    let gate = Arc::new(StartGate::default());
    gate.release.add_permits(1);
    let fixture = running_box_for_start_test(gate).await;
    let bx = &fixture.box_impl;
    let top = prepare_checkpoint_disks(bx);
    let _guest_server = spawn_attach_stub_guest(&bx.layout.sockets().box_sock()).await;
    let vm = install_vm_server(bx, top, None, |_| {});
    vm.release.send(()).unwrap();

    // Construct a fresh detached handle whose `live` OnceCell is empty.
    let mut detached_config = bx.config.clone();
    detached_config.options.network = crate::runtime::options::NetworkSpec::Disabled;
    let detached = BoxImpl::new(
        detached_config,
        bx.state.read().clone(),
        bx.runtime.clone(),
        bx.runtime.shutdown_token.child_token(),
    );
    assert!(!detached.live.initialized());

    let captured = tokio::time::timeout(
        Duration::from_secs(10),
        detached.capture_full_checkpoint_with_platform("linux-x86_64-kvm"),
    )
    .await
    .expect("reattached capture must not deadlock on op_lock/disk_lock")
    .expect("reattached detached handle must attach and capture successfully");
    assert!(detached.live.initialized());
    assert!(
        crate::disk::read_backing_file_path(&captured.disk_path)
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn checkpoint_rejects_redirected_box_disk_directory() {
    let gate = Arc::new(StartGate::default());
    gate.release.add_permits(1);
    let fixture = running_box_for_start_test(gate).await;
    let bx = &fixture.box_impl;
    let mut vm = install_vm(bx);
    let other = bx.runtime.layout.boxes_dir().join("other");
    fs::rename(bx.layout.disks_dir(), &other).unwrap();
    std::os::unix::fs::symlink(other, bx.layout.disks_dir()).unwrap();
    assert!(
        bx.capture_full_checkpoint_with_platform("linux-x86_64-kvm")
            .await
            .is_err()
    );
    assert_eq!(vm.pause_count.load(Ordering::SeqCst), 0);
    assert!(vm.entered.try_recv().is_err());
}

#[tokio::test]
async fn checkpoint_uses_frozen_chain_and_cleans_capture_dir() {
    let gate = Arc::new(StartGate::default());
    gate.release.add_permits(1);
    let fixture = running_box_for_start_test(gate.clone()).await;
    let bx = &fixture.box_impl;
    let mut vm = install_vm(bx);
    vm.release.send(()).unwrap();
    let captured = bx
        .capture_full_checkpoint_with_platform("linux-x86_64-kvm")
        .await
        .unwrap();
    assert!(vm.entered.try_recv().is_ok());
    assert!(vm.resumed.load(Ordering::SeqCst));
    assert!(!checkpoint_capture_dir(&bx.layout.tmp_dir()).exists());
    assert_eq!(gate.calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        fs::read(captured.guest_rootfs_path.as_ref().unwrap()).unwrap(),
        b"guest disk"
    );
    assert_eq!(fs::read(&captured.state_path).unwrap(), b"state-bytes");
    assert_eq!(fs::read(&captured.memory_path).unwrap(), b"memory-bytes");
    assert_eq!(captured.state_size_bytes, 11);
    assert_eq!(captured.memory_size_bytes, 12);
    assert_eq!(captured.platform, "linux-x86_64-kvm");
    assert_eq!(
        captured.engine,
        bx.config.engine_kind.as_checkpoint_engine_id()
    );
    assert_eq!(captured.container_id, bx.config.container.id.as_str());
    assert!(!captured.outbound_disabled);
    assert!(
        crate::disk::read_backing_file_path(&captured.disk_path)
            .unwrap()
            .is_none()
    );
    assert!(
        fs::read(&captured.disk_path)
            .unwrap()
            .windows(4096)
            .any(|w| w == [17u8; 4096])
    );
    assert!(!captured._staging_dir.path().starts_with(bx.layout.root()));
}

#[tokio::test]
async fn cancelled_capture_retains_locks_resumes_vm_and_resets_guest_session() {
    let gate = Arc::new(StartGate::default());
    gate.release.add_permits(1);
    let mut fixture = running_box_for_start_test(gate).await;
    let bx = Arc::clone(&fixture.box_impl);
    let mut vm = install_vm(&bx);
    bx.live.get().unwrap().guest_session.guest().await.unwrap();
    let task = bx.clone();
    let capture = tokio::spawn(async move {
        task.capture_full_checkpoint_with_platform("linux-x86_64-kvm")
            .await
    });
    tokio::time::timeout(Duration::from_secs(5), vm.entered.recv())
        .await
        .unwrap()
        .unwrap();
    fixture.server.abort();
    let _ = (&mut fixture.server).await;
    capture.abort();
    assert!(capture.await.err().unwrap().is_cancelled());
    let task = bx.clone();
    let op = tokio::spawn(async move { task.with_operation(async { Ok(()) }).await });
    let task = bx.clone();
    let disk = tokio::spawn(async move { task.with_disk_admission(async { Ok(()) }).await });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!op.is_finished() && !disk.is_finished());
    vm.release.send(()).unwrap();
    for waiter in [op, disk] {
        tokio::time::timeout(Duration::from_secs(5), waiter)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
    assert!(vm.resumed.load(Ordering::SeqCst));
    assert!(!checkpoint_capture_dir(&bx.layout.tmp_dir()).exists());
    assert!(bx.live.get().unwrap().guest_session.guest().await.is_err());
}

#[tokio::test]
async fn checkpoint_cancel_last_handle_keeps_handler_through_save() {
    let gate = Arc::new(StartGate::default());
    gate.release.add_permits(1);
    let mut fixture = running_box_for_start_test(gate).await;
    let bx = &fixture.box_impl;
    let mut vm = install_vm(bx);
    let vm_retained = bx.live.get().unwrap().vm.retention_probe();
    // Keep the fixture's tempdir and server, but give the task the sole live handle.
    let fresh = BoxImpl::new(
        bx.config.clone(),
        bx.state.read().clone(),
        bx.runtime.clone(),
        bx.runtime.shutdown_token.child_token(),
    );
    let task = std::mem::replace(&mut fixture.box_impl, Arc::new(fresh));
    let capture = tokio::spawn(async move {
        task.capture_full_checkpoint_with_platform("linux-x86_64-kvm")
            .await
    });
    tokio::time::timeout(Duration::from_secs(5), vm.entered.recv())
        .await
        .unwrap()
        .unwrap();
    capture.abort();
    assert!(capture.await.err().unwrap().is_cancelled());
    let retained = vm_retained();
    vm.release.send(()).unwrap();
    fixture
        .box_impl
        .with_operation(async { Ok(()) })
        .await
        .unwrap();
    assert!(retained, "handler dropped while Save still owned the pause");
    assert!(vm.resumed.load(Ordering::SeqCst));
}

#[tokio::test]
async fn checkpoint_rejects_cancelled_shutdown_token_before_capture() {
    let gate = Arc::new(StartGate::default());
    gate.release.add_permits(1);
    let fixture = running_box_for_start_test(gate).await;
    let bx = &fixture.box_impl;
    let mut vm = install_vm(bx);
    bx.shutdown_token.cancel();

    let error = bx
        .capture_full_checkpoint_with_platform("linux-x86_64-kvm")
        .await
        .err()
        .expect("pre-cancelled shutdown token must reject capture");
    assert!(
        matches!(&error, BoxliteError::Stopped(message)
            if message == "Handle invalidated after stop(). Use runtime.get() to get a new handle."),
        "unexpected error: {error:?}"
    );
    assert!(vm.entered.try_recv().is_err());
    assert_eq!(vm.pause_count.load(Ordering::SeqCst), 0);
    assert!(!vm.resumed.load(Ordering::SeqCst));
}

#[tokio::test]
async fn checkpoint_rejects_replaced_vda_before_pause() {
    use crate::disk::{BackingFormat, Qcow2Helper};
    let gate = Arc::new(StartGate::default());
    gate.release.add_permits(1);
    let fixture = running_box_for_start_test(gate).await;
    let bx = &fixture.box_impl;
    let mut vm = install_vm(bx);

    // Replace vda with a valid QCOW2 backed by an unmanaged file outside managed roots.
    let outside = bx.runtime.layout.temp_dir().join("outside-base.ext4");
    fs::create_dir_all(outside.parent().unwrap()).unwrap();
    fs::write(&outside, vec![42u8; 262144]).unwrap();
    fs::remove_file(bx.layout.disk_path()).unwrap();
    Qcow2Helper::create_cow_child_disk(
        &outside,
        BackingFormat::Raw,
        &bx.layout.disk_path(),
        262144,
    )
    .unwrap()
    .leak();
    let err = bx
        .capture_full_checkpoint_with_platform("linux-x86_64-kvm")
        .await
        .err()
        .expect("valid QCOW2 backed by unmanaged file must fail before Pause");
    assert!(err.to_string().contains("unmanaged"), "{err}");
    assert_eq!(vm.pause_count.load(Ordering::SeqCst), 0);
    assert!(vm.entered.try_recv().is_err());

    // Corrupt non-QCOW2 replacement must also fail before Pause.
    fs::remove_file(bx.layout.disk_path()).unwrap();
    fs::write(bx.layout.disk_path(), b"replacement").unwrap();
    assert!(
        bx.capture_full_checkpoint_with_platform("linux-x86_64-kvm")
            .await
            .is_err()
    );
    assert_eq!(vm.pause_count.load(Ordering::SeqCst), 0);
    assert!(vm.entered.try_recv().is_err());
}

#[derive(Clone, Copy)]
enum InvalidSlotCase {
    SlotDirSymlink,
    StateSymlink,
    MemorySymlink,
    StateDirectory,
    MemoryDirectory,
    EmptyState,
    EmptyMemory,
    SameInodeAlias,
}

#[tokio::test]
async fn checkpoint_rejects_invalid_capture_slot_and_resumes() {
    let cases = [
        InvalidSlotCase::SlotDirSymlink,
        InvalidSlotCase::StateSymlink,
        InvalidSlotCase::MemorySymlink,
        InvalidSlotCase::StateDirectory,
        InvalidSlotCase::MemoryDirectory,
        InvalidSlotCase::EmptyState,
        InvalidSlotCase::EmptyMemory,
        InvalidSlotCase::SameInodeAlias,
    ];
    for case in cases {
        let gate = Arc::new(StartGate::default());
        gate.release.add_permits(1);
        let fixture = running_box_for_start_test(gate).await;
        let bx = &fixture.box_impl;
        prepare_checkpoint_disks(bx);
        let tmp_dir = bx.layout.tmp_dir();
        let target_dir = tmp_dir.join("real-dir");
        let target_state = tmp_dir.join("real-state");
        let target_memory = tmp_dir.join("real-memory");
        fs::create_dir_all(&target_dir).unwrap();
        fs::write(&target_state, b"state").unwrap();
        fs::write(&target_memory, b"memory").unwrap();
        fs::write(target_dir.join(STATE_FILENAME), b"state").unwrap();
        fs::write(target_dir.join(MEMORY_FILENAME), b"memory").unwrap();
        let resumes = Arc::new(AtomicUsize::new(0));
        let resumes_server = Arc::clone(&resumes);
        vmm_socket::serve(&bx.layout.sockets().vmm_sock(), move |op, _| {
            let ControlOp::Vm { command } = op else {
                panic!()
            };
            match command {
                VmCommand::Pause => Ok(ControlReply::Vm(VmReply::Paused)),
                VmCommand::Save => {
                    let slot_dir = checkpoint_capture_dir(&tmp_dir);
                    let files = checkpoint_capture_files(&tmp_dir);
                    match case {
                        InvalidSlotCase::SlotDirSymlink => {
                            std::os::unix::fs::symlink(&target_dir, &slot_dir).unwrap();
                        }
                        InvalidSlotCase::StateSymlink => {
                            fs::create_dir_all(&slot_dir).unwrap();
                            std::os::unix::fs::symlink(&target_state, &files.state_path).unwrap();
                            fs::write(&files.memory_path, b"memory").unwrap();
                        }
                        InvalidSlotCase::MemorySymlink => {
                            fs::create_dir_all(&slot_dir).unwrap();
                            fs::write(&files.state_path, b"state").unwrap();
                            std::os::unix::fs::symlink(&target_memory, &files.memory_path).unwrap();
                        }
                        InvalidSlotCase::StateDirectory => {
                            fs::create_dir_all(&files.state_path).unwrap();
                            fs::write(&files.memory_path, b"memory").unwrap();
                        }
                        InvalidSlotCase::MemoryDirectory => {
                            fs::create_dir_all(&files.memory_path).unwrap();
                            fs::write(&files.state_path, b"state").unwrap();
                        }
                        InvalidSlotCase::EmptyState => {
                            fs::create_dir_all(&slot_dir).unwrap();
                            fs::write(&files.state_path, b"").unwrap();
                            fs::write(&files.memory_path, b"memory").unwrap();
                        }
                        InvalidSlotCase::EmptyMemory => {
                            fs::create_dir_all(&slot_dir).unwrap();
                            fs::write(&files.state_path, b"state").unwrap();
                            fs::write(&files.memory_path, b"").unwrap();
                        }
                        InvalidSlotCase::SameInodeAlias => {
                            fs::create_dir_all(&slot_dir).unwrap();
                            fs::write(&files.state_path, b"shared").unwrap();
                            fs::hard_link(&files.state_path, &files.memory_path).unwrap();
                        }
                    }
                    Ok(ControlReply::Vm(VmReply::Saved))
                }
                VmCommand::Resume => {
                    resumes_server.fetch_add(1, Ordering::SeqCst);
                    Ok(ControlReply::Vm(VmReply::Resumed))
                }
                VmCommand::Stop => panic!("unexpected stop command"),
            }
        })
        .unwrap();
        let result = bx
            .capture_full_checkpoint_with_platform("linux-x86_64-kvm")
            .await;
        assert!(result.is_err(), "expected failure for invalid slot case");
        assert_eq!(resumes.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn checkpoint_propagates_shim_shutdown_error() {
    let gate = Arc::new(StartGate::default());
    gate.release.add_permits(1);
    let fixture = running_box_for_start_test(gate).await;
    let bx = &fixture.box_impl;
    let top = prepare_checkpoint_disks(bx);
    let (entered, _receiver) = tokio::sync::mpsc::unbounded_channel();
    let (sender, release) = mpsc::channel();
    let resumed = Arc::new(AtomicBool::new(false));
    let saw_shim_shutdown = Arc::new(AtomicBool::new(false));
    let saw_shim_shutdown_server = Arc::clone(&saw_shim_shutdown);
    let mut backend = Backend {
        entered,
        release,
        disk: top,
        tmp_dir: bx.layout.tmp_dir(),
        resumed: Arc::clone(&resumed),
        pause_count: Arc::new(AtomicUsize::new(0)),
        save_error: Some(ControlError::ShimShutdown(
            "shim terminated during save".into(),
        )),
        on_resume: |_| {},
        state: BackendState::Running,
    };
    vmm_socket::serve(&bx.layout.sockets().vmm_sock(), move |op, _| {
        let ControlOp::Vm { command } = op else {
            panic!()
        };
        match backend.execute(command) {
            Ok(reply) => Ok(ControlReply::Vm(reply)),
            // Mirror vmm_socket's wire translation without terminating the in-process test runner.
            Err(ControlError::ShimShutdown(message)) => {
                saw_shim_shutdown_server.store(true, Ordering::SeqCst);
                Err(ControlError::Failed(message))
            }
            Err(err) => Err(err),
        }
    })
    .unwrap();
    sender.send(()).unwrap();
    let error = bx
        .capture_full_checkpoint_with_platform("linux-x86_64-kvm")
        .await
        .err()
        .unwrap();
    assert!(saw_shim_shutdown.load(Ordering::SeqCst));
    assert!(!resumed.load(Ordering::SeqCst));
    assert!(
        matches!(error, BoxliteError::Engine(ref message) if message.contains("shim terminated during save")),
        "{error:?}"
    );
}

#[tokio::test]
async fn full_checkpoint_capture_rejects_pending_outbound_revision() {
    let fixture = running_box_for_start_test(Arc::new(StartGate::default())).await;
    {
        let mut state = fixture.box_impl.state.write();
        state.set_pid(Some(std::process::id()));
        fixture
            .box_impl
            .runtime
            .box_manager
            .save_box(fixture.box_impl.id(), &state)
            .unwrap();
    }
    let pending_control = serde_json::json!({
        "revision": "initial",
        "pending": {
            "expected": "initial",
            "candidate": {
                "revision": "pending-rev-1",
                "policy": {
                    "mode": "disabled",
                    "allow_net": []
                }
            }
        }
    });
    rusqlite::Connection::open(fixture.box_impl.runtime.layout.db_dir().join("boxlite.db"))
        .unwrap()
        .execute(
            "UPDATE box_state SET json=json_set(json,'$.outbound_control',json(?1)) WHERE id=?2",
            rusqlite::params![pending_control.to_string(), fixture.box_impl.id().as_str()],
        )
        .unwrap();
    let error = fixture
        .box_impl
        .capture_full_checkpoint_with_platform("linux-x86_64-kvm")
        .await
        .err()
        .unwrap();
    assert!(
        matches!(error, BoxliteError::InvalidState(ref message) if message.contains("unresolved outbound update")),
        "{error:?}"
    );
}

#[tokio::test]
async fn full_checkpoint_export_requires_running_box() {
    let fixture = running_box_for_start_test(Arc::new(StartGate::default())).await;
    let mut state = fixture.box_impl.state.read().clone();
    state.status = BoxStatus::Stopped;
    fixture
        .box_impl
        .runtime
        .box_manager
        .save_box(fixture.box_impl.id(), &state)
        .unwrap();
    *fixture.box_impl.state.write() = state;
    let error = fixture
        .box_impl
        .capture_full_checkpoint_with_platform("linux-x86_64-kvm")
        .await
        .err()
        .unwrap();
    assert!(
        matches!(error, BoxliteError::InvalidState(ref message) if message.contains("full memory checkpoint export requires a running box")),
        "{error:?}"
    );
}

#[tokio::test]
async fn full_checkpoint_export_fails_closed_when_engine_or_platform_unsupported() {
    let fixture = running_box_for_start_test(Arc::new(StartGate::default())).await;
    let out_dir = tempfile::tempdir().unwrap();
    let error = fixture
        .box_impl
        .export_box(ExportOptions::full(), out_dir.path())
        .await
        .unwrap_err();
    assert!(
        matches!(error, BoxliteError::Unsupported(ref message) if message == "full memory checkpoint export is not supported by the libkrun engine"),
        "{error:?}"
    );
    if cfg!(all(
        feature = "native",
        target_os = "linux",
        target_arch = "x86_64"
    )) {
        assert_eq!(
            VmmKind::Native
                .validate_memory_checkpoint("export", false)
                .unwrap(),
            "linux-x86_64-kvm"
        );
        assert_eq!(
            VmmKind::Native
                .validate_memory_checkpoint("export", true)
                .unwrap(),
            "linux-x86_64-kvm"
        );
    } else {
        for nested in [false, true] {
            let native_err = VmmKind::Native
                .validate_memory_checkpoint("export", nested)
                .unwrap_err();
            assert!(
                matches!(native_err, BoxliteError::Unsupported(ref message) if message == "full memory checkpoint export is not supported by the native engine"),
                "{native_err:?}"
            );
        }
    }
}

#[tokio::test]
async fn full_export_rejects_boxes_with_secrets_before_capture() {
    let home = tempfile::tempdir().unwrap();
    let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: home.path().join("runtime"),
        ..Default::default()
    })
    .unwrap();
    let mut options = BoxOptions::default();
    options.secrets.push(Secret {
        name: "test".into(),
        hosts: vec!["example.com".into()],
        placeholder: "dummy".into(),
        value: "test-value".into(),
        headers: Some([("x-test".into(), "{value}".into())].into()),
    });
    let handle = runtime.create(options, None).await.unwrap();
    let error = handle
        .export(ExportOptions::full(), home.path())
        .await
        .unwrap_err();
    assert!(
        matches!(error, BoxliteError::Unsupported(ref message) if message == "full memory checkpoint export is not supported for boxes with secrets"),
        "{error:?}"
    );
}

#[tokio::test]
async fn do_export_full_finalize_and_import_round_trip() {
    let staging_dir = tempfile::tempdir().unwrap();
    let disk_path = staging_dir.path().join("disk.qcow2");
    let state_path = staging_dir.path().join(STATE_FILENAME);
    let memory_path = staging_dir.path().join(MEMORY_FILENAME);
    let guest_rootfs_path = staging_dir.path().join(GUEST_ROOTFS_FILENAME);
    crate::disk::qcow2::write_test_qcow2(&disk_path, None);
    let state_bytes = b"state-payload-data";
    let memory_bytes = b"memory-payload-sparse-data";
    let rootfs_bytes = b"guest-rootfs-payload";
    fs::write(&state_path, state_bytes).unwrap();
    fs::write(&memory_path, memory_bytes).unwrap();
    fs::write(&guest_rootfs_path, rootfs_bytes).unwrap();
    let expected_disk = sha256_file(&disk_path).unwrap();
    let expected_state = sha256_file(&state_path).unwrap();
    let expected_memory = sparse_sha256_file(&memory_path).unwrap();
    let expected_rootfs = sha256_file(&guest_rootfs_path).unwrap();

    let mut config_options = BoxOptions {
        rootfs: crate::runtime::options::RootfsSpec::Image("alpine:latest".into()),
        ..Default::default()
    };
    config_options.advanced.vmm = Some(VmmKind::Native);

    let container_id = "a".repeat(64);
    let captured = CapturedFullCheckpoint {
        _staging_dir: staging_dir,
        disk_path,
        state_path,
        memory_path,
        guest_rootfs_path: Some(guest_rootfs_path),
        state_size_bytes: state_bytes.len() as u64,
        memory_size_bytes: memory_bytes.len() as u64,
        container_id: container_id.clone(),
        outbound_disabled: true,
        engine: "native",
        options: config_options.clone(),
        platform: "linux-x86_64-kvm",
        outbound_policy: Some(OutboundNetworkConfig {
            mode: NetworkMode::Disabled,
            allow_net: Vec::new(),
            deny_net: None,
        }),
    };
    let out_dir = tempfile::tempdir().unwrap();
    let pending = do_export_full_finalize(
        captured,
        Some("ckpt-box"),
        &config_options,
        "box-1",
        out_dir.path(),
    )
    .unwrap();
    assert!(!out_dir.path().join("ckpt-box.boxlite").exists());
    let archive = pending.publish().unwrap();
    assert_eq!(archive.path(), out_dir.path().join("ckpt-box.boxlite"));

    let extract_dir = tempfile::tempdir().unwrap();
    let (manifest, extracted) =
        extract_with_manifest_precheck(archive.path(), extract_dir.path(), |raw| {
            let m = FullCheckpointManifest::from_json_slice(raw)?;
            assert_eq!(m.format_version, FullCheckpointManifest::FORMAT_VERSION);
            assert_eq!(m.container_disk_checksum, expected_disk);
            let ckpt = &m.memory_checkpoint;
            assert_eq!(ckpt.state_checksum, expected_state);
            assert_eq!(ckpt.state_size_bytes, state_bytes.len() as u64);
            assert_eq!(ckpt.memory_checksum, expected_memory);
            assert_eq!(ckpt.memory_size_bytes, memory_bytes.len() as u64);
            assert_eq!(
                ckpt.guest_rootfs_checksum.as_deref(),
                Some(expected_rootfs.as_str())
            );
            assert_eq!(ckpt.engine, "native");
            assert_eq!(ckpt.platform, "linux-x86_64-kvm");
            assert_eq!(ckpt.container_id, container_id);
            assert!(ckpt.outbound_disabled);
            Ok(m)
        })
        .unwrap();
    assert_eq!(manifest.box_name.as_deref(), Some("ckpt-box"));
    assert_eq!(
        fs::read(extracted.path().join(STATE_FILENAME)).unwrap(),
        state_bytes
    );
    assert_eq!(
        fs::read(extracted.path().join(MEMORY_FILENAME)).unwrap(),
        memory_bytes
    );
    assert_eq!(
        fs::read(extracted.path().join(GUEST_ROOTFS_FILENAME)).unwrap(),
        rootfs_bytes
    );

    // Real export -> import round trip through the DB restore latch.
    let home = tempfile::tempdir().unwrap();
    let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: home.path().join("runtime"),
        ..Default::default()
    })
    .unwrap();
    let imported = crate::runtime::import_box_with_platform(
        &runtime,
        archive,
        Some("imported-ckpt".into()),
        "linux-x86_64-kvm",
    )
    .await
    .unwrap();
    let (config, saved) = runtime
        .box_manager
        .box_by_id(imported.id())
        .unwrap()
        .expect("imported box persisted in SQLite");
    assert_eq!(saved.status, BoxStatus::Configured);
    assert!(saved.pending_memory_restore);
    assert_eq!(saved.rootfs_initialized, Some(true));
    assert_eq!(saved.pid, None);
    let ckpt_dir = BoxFilesystemLayout::checkpoint_dir_for(&config.box_home);
    assert_eq!(
        fs::read(ckpt_dir.join(STATE_FILENAME)).unwrap(),
        state_bytes
    );
    assert_eq!(
        fs::read(ckpt_dir.join(MEMORY_FILENAME)).unwrap(),
        memory_bytes
    );
    assert_eq!(
        fs::read(ckpt_dir.join(GUEST_ROOTFS_FILENAME)).unwrap(),
        rootfs_bytes
    );
    let mut entries: Vec<_> = fs::read_dir(&ckpt_dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    entries.sort();
    assert_eq!(
        entries,
        vec![GUEST_ROOTFS_FILENAME, MEMORY_FILENAME, STATE_FILENAME]
    );
}

#[tokio::test]
async fn checkpoint_pause_transport_failure_resumes_and_explicit_rejection_does_not() {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixListener;

    // Part A: transport disconnect after Pause request must leave ResumeGuard armed and send Resume.
    let gate = Arc::new(StartGate::default());
    gate.release.add_permits(1);
    let fixture = running_box_for_start_test(gate).await;
    let bx = &fixture.box_impl;
    prepare_checkpoint_disks(bx);
    let sock = bx.layout.sockets().vmm_sock();
    let _ = fs::remove_file(&sock);
    let listener = UnixListener::bind(&sock).unwrap();
    listener.set_nonblocking(true).unwrap();
    let saw_resume = Arc::new(AtomicBool::new(false));
    let saw_resume_server = Arc::clone(&saw_resume);
    let done = Arc::new(AtomicBool::new(false));
    let done_server = Arc::clone(&done);
    let server = std::thread::spawn(move || {
        let mut handled_pause = false;
        while !done_server.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    stream
                        .set_read_timeout(Some(Duration::from_secs(2)))
                        .unwrap();
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    if !handled_pause && req.contains("pause") {
                        handled_pause = true;
                        // Drop connection immediately without HTTP response to simulate disconnect.
                        drop(stream);
                    } else if req.contains("resume") {
                        saw_resume_server.store(true, Ordering::SeqCst);
                        let body = serde_json::to_vec(&vmm_socket::ControlResponse::Ok(
                            ControlReply::Vm(VmReply::Resumed),
                        ))
                        .unwrap();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(resp.as_bytes());
                        let _ = stream.write_all(&body);
                        break;
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });

    let result = bx
        .capture_full_checkpoint_with_platform("linux-x86_64-kvm")
        .await;
    done.store(true, Ordering::SeqCst);
    server.join().unwrap();
    assert!(result.is_err());
    assert!(
        saw_resume.load(Ordering::SeqCst),
        "expected ResumeGuard to send Resume after Pause transport disconnect"
    );

    // Part B: explicit shim rejection (Unsupported) must disarm ResumeGuard and not send Resume.
    let gate = Arc::new(StartGate::default());
    gate.release.add_permits(1);
    let fixture = running_box_for_start_test(gate).await;
    let bx = &fixture.box_impl;
    prepare_checkpoint_disks(bx);
    let resumes = Arc::new(AtomicUsize::new(0));
    let resumes_server = Arc::clone(&resumes);
    vmm_socket::serve(&bx.layout.sockets().vmm_sock(), move |op, _| {
        let ControlOp::Vm { command } = op else {
            panic!()
        };
        match command {
            VmCommand::Pause => Err(ControlError::Unsupported("pause unsupported".into())),
            VmCommand::Save => Ok(ControlReply::Vm(VmReply::Saved)),
            VmCommand::Resume => {
                resumes_server.fetch_add(1, Ordering::SeqCst);
                Ok(ControlReply::Vm(VmReply::Resumed))
            }
            VmCommand::Stop => panic!("unexpected stop command"),
        }
    })
    .unwrap();
    let result = bx
        .capture_full_checkpoint_with_platform("linux-x86_64-kvm")
        .await;
    assert!(result.is_err());
    assert_eq!(resumes.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn checkpoint_resume_guard_drops_slot_after_resume() {
    let gate = Arc::new(StartGate::default());
    gate.release.add_permits(1);
    let fixture = running_box_for_start_test(gate).await;
    let bx = &fixture.box_impl;
    prepare_checkpoint_disks(bx);
    let tmp_dir = bx.layout.tmp_dir();
    let slot_dir = checkpoint_capture_dir(&tmp_dir);
    let resumes = Arc::new(AtomicUsize::new(0));
    let resumes_server = Arc::clone(&resumes);
    vmm_socket::serve(&bx.layout.sockets().vmm_sock(), move |op, _| {
        let ControlOp::Vm { command } = op else {
            panic!()
        };
        match command {
            VmCommand::Pause => Ok(ControlReply::Vm(VmReply::Paused)),
            VmCommand::Save => Err(ControlError::Failed("save timed out".into())),
            VmCommand::Resume => {
                // Simulate shim's serial control loop finishing the directory publish before Resume completes.
                let dir = checkpoint_capture_dir(&tmp_dir);
                fs::create_dir_all(&dir).unwrap();
                fs::write(dir.join(STATE_FILENAME), b"late-state").unwrap();
                fs::write(dir.join(MEMORY_FILENAME), b"late-memory").unwrap();
                resumes_server.fetch_add(1, Ordering::SeqCst);
                Ok(ControlReply::Vm(VmReply::Resumed))
            }
            VmCommand::Stop => panic!("unexpected stop command"),
        }
    })
    .unwrap();
    let result = bx
        .capture_full_checkpoint_with_platform("linux-x86_64-kvm")
        .await;
    assert!(result.is_err());
    assert_eq!(resumes.load(Ordering::SeqCst), 1);
    assert!(
        !slot_dir.exists(),
        "capture directory must be removed after Resume completes"
    );
    assert_eq!(bx.state.read().status, BoxStatus::Running);
}

#[tokio::test]
async fn checkpoint_pause_failed_error_resumes_via_guard() {
    let gate = Arc::new(StartGate::default());
    gate.release.add_permits(1);
    let fixture = running_box_for_start_test(gate).await;
    let bx = &fixture.box_impl;
    prepare_checkpoint_disks(bx);
    let resumes = Arc::new(AtomicUsize::new(0));
    let resumes_server = Arc::clone(&resumes);
    vmm_socket::serve(&bx.layout.sockets().vmm_sock(), move |op, _| {
        let ControlOp::Vm { command } = op else {
            panic!()
        };
        match command {
            VmCommand::Pause => Err(ControlError::Failed("pause outcome ambiguous".into())),
            VmCommand::Save => Ok(ControlReply::Vm(VmReply::Saved)),
            VmCommand::Resume => {
                resumes_server.fetch_add(1, Ordering::SeqCst);
                Ok(ControlReply::Vm(VmReply::Resumed))
            }
            VmCommand::Stop => panic!("unexpected stop command"),
        }
    })
    .unwrap();

    let error = bx
        .capture_full_checkpoint_with_platform("linux-x86_64-kvm")
        .await
        .err()
        .expect("Pause failure must return an error");
    assert!(
        matches!(error, BoxliteError::Engine(ref message) if message.contains("pause outcome ambiguous")),
        "unexpected error: {error:?}"
    );
    assert_eq!(
        resumes.load(Ordering::SeqCst),
        1,
        "ambiguous Pause failure must keep ResumeGuard armed and send Resume"
    );
}

#[tokio::test]
async fn checkpoint_pause_timeout_and_invalid_state_keep_resume_guard_armed() {
    for (pause_err, expect_invalid_state) in [
        (ControlError::TimedOut("pause timed out".into()), false),
        (ControlError::InvalidState("already pausing".into()), true),
    ] {
        let gate = Arc::new(StartGate::default());
        gate.release.add_permits(1);
        let fixture = running_box_for_start_test(gate).await;
        let bx = &fixture.box_impl;
        prepare_checkpoint_disks(bx);
        let resumes = Arc::new(AtomicUsize::new(0));
        let resumes_server = Arc::clone(&resumes);
        vmm_socket::serve(&bx.layout.sockets().vmm_sock(), move |op, _| {
            let ControlOp::Vm { command } = op else {
                panic!()
            };
            match command {
                VmCommand::Pause => Err(pause_err.clone()),
                VmCommand::Save => Ok(ControlReply::Vm(VmReply::Saved)),
                VmCommand::Resume => {
                    resumes_server.fetch_add(1, Ordering::SeqCst);
                    Ok(ControlReply::Vm(VmReply::Resumed))
                }
                VmCommand::Stop => panic!("unexpected stop command"),
            }
        })
        .unwrap();

        let error = bx
            .capture_full_checkpoint_with_platform("linux-x86_64-kvm")
            .await
            .err()
            .expect("Pause error must fail capture");
        if expect_invalid_state {
            assert!(
                matches!(error, BoxliteError::InvalidState(ref msg) if msg == "already pausing"),
                "unexpected error: {error:?}"
            );
        } else {
            assert!(
                matches!(error, BoxliteError::Engine(ref msg) if msg.contains("pause timed out")),
                "unexpected error: {error:?}"
            );
        }
        assert_eq!(resumes.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn checkpoint_pause_cancelled_disarms_resume_guard_and_timeout_resume_failure_fences() {
    // Part A: PauseCancelled means Park was cancelled before taking effect;
    // ResumeGuard must be disarmed (no Resume, no Paused fence).
    let gate = Arc::new(StartGate::default());
    gate.release.add_permits(1);
    let fixture = running_box_for_start_test(gate).await;
    let bx = &fixture.box_impl;
    prepare_checkpoint_disks(bx);
    let resumes = Arc::new(AtomicUsize::new(0));
    let resumes_server = Arc::clone(&resumes);
    vmm_socket::serve(&bx.layout.sockets().vmm_sock(), move |op, _| {
        let ControlOp::Vm { command } = op else {
            panic!()
        };
        match command {
            VmCommand::Pause => Err(ControlError::PauseCancelled(
                "pause: timed out before taking effect and was cancelled".into(),
            )),
            VmCommand::Save => Ok(ControlReply::Vm(VmReply::Saved)),
            VmCommand::Resume => {
                resumes_server.fetch_add(1, Ordering::SeqCst);
                Ok(ControlReply::Vm(VmReply::Resumed))
            }
            VmCommand::Stop => panic!("unexpected stop command"),
        }
    })
    .unwrap();

    let error = bx
        .capture_full_checkpoint_with_platform("linux-x86_64-kvm")
        .await
        .err()
        .expect("PauseCancelled must fail capture");
    assert!(
        matches!(error, BoxliteError::Engine(ref msg)
            if msg.contains("pause") && msg.contains("cancelled") && !msg.contains("paused")),
        "unexpected error: {error:?}"
    );
    assert_eq!(resumes.load(Ordering::SeqCst), 0);
    assert_eq!(bx.state.read().status, BoxStatus::Running);

    // Part B: TimedOut keeps ResumeGuard armed; if Resume then fails, box is fenced Paused.
    let gate = Arc::new(StartGate::default());
    gate.release.add_permits(1);
    let fixture = running_box_for_start_test(gate).await;
    let bx = &fixture.box_impl;
    prepare_checkpoint_disks(bx);
    let resumes = Arc::new(AtomicUsize::new(0));
    let resumes_server = Arc::clone(&resumes);
    vmm_socket::serve(&bx.layout.sockets().vmm_sock(), move |op, _| {
        let ControlOp::Vm { command } = op else {
            panic!()
        };
        match command {
            VmCommand::Pause => Err(ControlError::TimedOut("pause deadline".into())),
            VmCommand::Save => Ok(ControlReply::Vm(VmReply::Saved)),
            VmCommand::Resume => {
                resumes_server.fetch_add(1, Ordering::SeqCst);
                Err(ControlError::InvalidState("not paused".into()))
            }
            VmCommand::Stop => panic!("unexpected stop command"),
        }
    })
    .unwrap();

    let error = bx
        .capture_full_checkpoint_with_platform("linux-x86_64-kvm")
        .await
        .err()
        .expect("TimedOut with failed Resume must fail capture");
    assert!(
        matches!(error, BoxliteError::Engine(ref msg)
            if msg.contains("pause deadline") && msg.contains("paused")),
        "unexpected error: {error:?}"
    );
    assert_eq!(resumes.load(Ordering::SeqCst), 1);
    assert_eq!(bx.state.read().status, BoxStatus::Paused);
}

#[test]
fn ensure_no_active_mounts_handles_all_four_outcomes() {
    use crate::vmm::{ControlMount, VmmError};

    let active = vec![ControlMount {
        export: "vol0".into(),
        source: "/host/src".into(),
        target: "/guest/mnt".into(),
        read_only: false,
    }];
    let err = ensure_no_active_mounts(Ok(active)).unwrap_err();
    assert!(
        matches!(err, BoxliteError::Unsupported(ref msg) if msg.contains("1 active hot mount")),
        "unexpected error: {err:?}"
    );

    ensure_no_active_mounts(Ok(Vec::new())).unwrap();
    ensure_no_active_mounts(Err(VmmError::Unsupported("list_mounts"))).unwrap();

    let io_err = std::io::Error::new(std::io::ErrorKind::ConnectionReset, "socket dropped");
    let err = ensure_no_active_mounts(Err(VmmError::Unavailable(io_err))).unwrap_err();
    assert!(
        err.to_string().contains("socket dropped"),
        "expected fail-closed transport error, got: {err:?}"
    );
}

#[tokio::test]
async fn checkpoint_save_failure_with_failed_resume_fences_paused_without_stop() {
    let gate = Arc::new(StartGate::default());
    gate.release.add_permits(1);
    let fixture = running_box_for_start_test(gate).await;
    let bx = &fixture.box_impl;
    prepare_checkpoint_disks(bx);
    let tmp_dir = bx.layout.tmp_dir();
    let slot_dir = checkpoint_capture_dir(&tmp_dir);
    let resumes = Arc::new(AtomicUsize::new(0));
    let resumes_server = Arc::clone(&resumes);
    let saw_stop = Arc::new(AtomicBool::new(false));
    let saw_stop_server = Arc::clone(&saw_stop);
    vmm_socket::serve(&bx.layout.sockets().vmm_sock(), move |op, _| {
        let ControlOp::Vm { command } = op else {
            panic!()
        };
        match command {
            VmCommand::Pause => Ok(ControlReply::Vm(VmReply::Paused)),
            VmCommand::Save => {
                let dir = checkpoint_capture_dir(&tmp_dir);
                fs::create_dir_all(&dir).unwrap();
                fs::write(dir.join(STATE_FILENAME), b"partial-state").unwrap();
                Err(ControlError::Failed("save timed out".into()))
            }
            VmCommand::Resume => {
                resumes_server.fetch_add(1, Ordering::SeqCst);
                Err(ControlError::Failed("resume failed".into()))
            }
            VmCommand::Stop => {
                saw_stop_server.store(true, Ordering::SeqCst);
                Ok(ControlReply::Vm(VmReply::StopRequested))
            }
        }
    })
    .unwrap();

    let error = bx
        .capture_full_checkpoint_with_platform("linux-x86_64-kvm")
        .await
        .err()
        .expect("Save failure with failed Resume must return an error");
    assert!(
        matches!(error, BoxliteError::Engine(ref msg)
            if msg.contains("save timed out") && msg.contains("paused") && msg.contains("stop()")),
        "unexpected error: {error:?}"
    );
    assert_eq!(resumes.load(Ordering::SeqCst), 1);
    assert!(!saw_stop.load(Ordering::SeqCst), "must not send Stop to VM");
    assert!(!slot_dir.exists(), "slot dir must be cleaned best-effort");
    assert_eq!(bx.state.read().status, BoxStatus::Paused);
    let (_, persisted) = bx
        .runtime
        .box_manager
        .box_by_id(bx.id())
        .unwrap()
        .expect("box persisted in DB");
    assert_eq!(persisted.status, BoxStatus::Paused);

    // Subsequent export and exec must be fenced while Paused.
    let export_err = bx
        .capture_full_checkpoint_with_platform("linux-x86_64-kvm")
        .await
        .err()
        .expect("Paused box must reject subsequent export");
    assert!(
        matches!(export_err, BoxliteError::InvalidState(ref msg) if msg.contains("is paused")),
        "unexpected export error: {export_err:?}"
    );
    let exec_err = bx
        .ensure_usable_without_rerunning_main("exec")
        .expect_err("Paused box must reject exec");
    assert!(
        matches!(exec_err, BoxliteError::InvalidState(ref msg) if msg.contains("is paused")),
        "unexpected exec error: {exec_err:?}"
    );

    // Swap shim.pid to a stand-in child so explicit stop() cleans up without
    // signalling the test runner process.
    let (mut child, _vm) =
        crate::vmm::controller::stand_in_shim(&bx.layout, bx.id(), bx.config.engine_kind);
    let mut state = bx.state.read().clone();
    state.set_pid(Some(child.id()));
    bx.runtime.box_manager.save_box(bx.id(), &state).unwrap();
    *bx.state.write() = state;

    bx.stop().await.unwrap();
    let _ = child.kill();
    let _ = child.wait();
    let (_, after_stop) = bx
        .runtime
        .box_manager
        .box_by_id(bx.id())
        .unwrap()
        .expect("stopped box persisted in DB");
    assert_eq!(after_stop.status, BoxStatus::Stopped);
    assert_eq!(after_stop.pid, None);
}

#[tokio::test]
async fn checkpoint_explicit_resume_failure_after_save_fences_paused_without_duplicate_resume() {
    let gate = Arc::new(StartGate::default());
    gate.release.add_permits(1);
    let fixture = running_box_for_start_test(gate).await;
    let bx = &fixture.box_impl;
    prepare_checkpoint_disks(bx);
    let tmp_dir = bx.layout.tmp_dir();
    let slot_dir = checkpoint_capture_dir(&tmp_dir);
    let resumes = Arc::new(AtomicUsize::new(0));
    let resumes_server = Arc::clone(&resumes);
    let saw_stop = Arc::new(AtomicBool::new(false));
    let saw_stop_server = Arc::clone(&saw_stop);
    vmm_socket::serve(&bx.layout.sockets().vmm_sock(), move |op, _| {
        let ControlOp::Vm { command } = op else {
            panic!()
        };
        match command {
            VmCommand::Pause => Ok(ControlReply::Vm(VmReply::Paused)),
            VmCommand::Save => {
                let files = checkpoint_capture_files(&tmp_dir);
                fs::create_dir_all(files.state_path.parent().unwrap()).unwrap();
                fs::write(&files.state_path, b"state-bytes").unwrap();
                fs::write(&files.memory_path, b"memory-bytes").unwrap();
                Ok(ControlReply::Vm(VmReply::Saved))
            }
            VmCommand::Resume => {
                resumes_server.fetch_add(1, Ordering::SeqCst);
                Err(ControlError::Failed("resume rpc failed".into()))
            }
            VmCommand::Stop => {
                saw_stop_server.store(true, Ordering::SeqCst);
                Ok(ControlReply::Vm(VmReply::StopRequested))
            }
        }
    })
    .unwrap();

    let error = bx
        .capture_full_checkpoint_with_platform("linux-x86_64-kvm")
        .await
        .err()
        .expect("explicit Resume failure must return an error");
    assert!(
        matches!(error, BoxliteError::Engine(ref msg)
            if msg.contains("resume rpc failed") && msg.contains("paused") && msg.contains("stop()")),
        "unexpected error: {error:?}"
    );
    assert_eq!(
        resumes.load(Ordering::SeqCst),
        1,
        "Drop must not send a duplicate Resume after explicit Resume fails"
    );
    assert!(!saw_stop.load(Ordering::SeqCst), "must not send Stop to VM");
    assert!(!slot_dir.exists(), "slot dir must be cleaned best-effort");
    assert_eq!(bx.state.read().status, BoxStatus::Paused);
    let (_, persisted) = bx
        .runtime
        .box_manager
        .box_by_id(bx.id())
        .unwrap()
        .expect("box persisted in DB");
    assert_eq!(persisted.status, BoxStatus::Paused);
}

#[tokio::test]
async fn checkpoint_wrong_resume_reply_fences_paused() {
    let gate = Arc::new(StartGate::default());
    gate.release.add_permits(1);
    let fixture = running_box_for_start_test(gate).await;
    let bx = &fixture.box_impl;
    prepare_checkpoint_disks(bx);
    vmm_socket::serve(&bx.layout.sockets().vmm_sock(), move |op, _| {
        let ControlOp::Vm { command } = op else {
            panic!()
        };
        match command {
            VmCommand::Pause => Ok(ControlReply::Vm(VmReply::Paused)),
            VmCommand::Save => Err(ControlError::Failed("save failed".into())),
            VmCommand::Resume => Ok(ControlReply::Vm(VmReply::Paused)),
            VmCommand::Stop => panic!("unexpected stop command"),
        }
    })
    .unwrap();

    let error = bx
        .capture_full_checkpoint_with_platform("linux-x86_64-kvm")
        .await
        .err()
        .expect("mismatched Resume reply must fail capture");
    assert!(
        matches!(error, BoxliteError::Engine(ref msg)
            if msg.contains("save failed") && msg.contains("paused")),
        "unexpected error: {error:?}"
    );
    assert_eq!(bx.state.read().status, BoxStatus::Paused);
    let (_, persisted) = bx
        .runtime
        .box_manager
        .box_by_id(bx.id())
        .unwrap()
        .expect("box persisted in DB");
    assert_eq!(persisted.status, BoxStatus::Paused);
}
