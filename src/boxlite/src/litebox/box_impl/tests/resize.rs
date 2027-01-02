use super::*;
use crate::disk::constants::filenames::CONTAINER_DISK;
use crate::disk::{BackingFormat, Qcow2Helper};
use crate::litebox::archive::{ArchiveManifest, MANIFEST_FILENAME, extract_archive};
use crate::litebox::config::ContainerRuntimeConfig;
use crate::runtime::id::BoxIDMint;
use crate::runtime::options::{BoxOptions, BoxliteOptions, NetworkMode, OutboundNetworkConfig};
use crate::runtime::rt_impl::RuntimeImpl;
use crate::runtime::types::ContainerID;
use crate::vmm::VmmKind;
use crate::vmm::vmm_socket::{self, ControlError, ControlOp, ControlReply};
use boxlite_shared::*;
use chrono::Utc;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock, Weak};
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;
use tonic::{Request, Response, Status};

struct MemoryGate {
    status: Mutex<vmm_socket::MemoryObservation>,
    get_error: Mutex<Option<ControlError>>,
    managed_bytes: std::sync::atomic::AtomicU64,
    drop_once: AtomicBool,
    retain_empty_once: AtomicBool,
    wrong_get_reply: AtomicBool,
    wrong_set_reply: AtomicBool,
    set_calls: AtomicUsize,
}

const BOOT_MEMORY: u32 = 512;
const MAX_MEMORY: u32 = 4096;
const GUEST_BASELINE: u64 = 500 << 20;

impl MemoryGate {
    fn new(drop_once: bool) -> Arc<Self> {
        Arc::new(Self {
            status: Mutex::new(vmm_socket::MemoryObservation {
                requested_mib: 0,
                plugged_mib: 0,
                mapped_mib: 0,
                retained_empty_mib: 0,
            }),
            get_error: Mutex::new(None),
            managed_bytes: std::sync::atomic::AtomicU64::new(GUEST_BASELINE),
            drop_once: AtomicBool::new(drop_once),
            retain_empty_once: AtomicBool::new(false),
            wrong_get_reply: AtomicBool::new(false),
            wrong_set_reply: AtomicBool::new(false),
            set_calls: AtomicUsize::new(0),
        })
    }
}

struct GuestGate {
    memory: Option<Arc<MemoryGate>>,
    legacy_memory_rpc: AtomicBool,
    hang_memory_observation: AtomicBool,
    memory_observation_calls: AtomicUsize,
    memory_observation_qualify: Mutex<Vec<bool>>,
    observation_entered: Arc<tokio::sync::Notify>,
    observation_version: AtomicU32,
    limit_calls: Mutex<Vec<(String, u64)>>,
    fail_limit_once: AtomicBool,
    cpu: parking_lot::Mutex<CpuFixture>,
    fail: AtomicBool,
    control_refuses: AtomicBool,
    control_fails: AtomicBool,
    control_reports_wrong_size: AtomicBool,
    control_calls: AtomicUsize,
    calls: AtomicUsize,
    entered: Semaphore,
    release: Semaphore,
    completed: Semaphore,
    disk_replacement_on_thaw: OnceLock<(PathBuf, Weak<BoxImpl>)>,
}

struct CpuFixture {
    granted: u32,
    online: u32,
    writes: Vec<(&'static str, u64)>,
    fail_quota: Option<tonic::Code>,
}

impl GuestGate {
    fn new() -> Arc<Self> {
        Self::with_memory(None)
    }

    fn with_memory(memory: Option<Arc<MemoryGate>>) -> Arc<Self> {
        Arc::new(Self {
            memory,
            legacy_memory_rpc: AtomicBool::new(false),
            hang_memory_observation: AtomicBool::new(false),
            memory_observation_calls: AtomicUsize::new(0),
            memory_observation_qualify: Mutex::new(Vec::new()),
            observation_entered: Arc::new(tokio::sync::Notify::new()),
            observation_version: AtomicU32::new(2),
            limit_calls: Mutex::new(Vec::new()),
            fail_limit_once: AtomicBool::new(false),
            cpu: parking_lot::Mutex::new(CpuFixture {
                granted: 2,
                online: 2,
                writes: vec![],
                fail_quota: None,
            }),
            fail: AtomicBool::new(true),
            control_refuses: AtomicBool::new(false),
            control_fails: AtomicBool::new(false),
            control_reports_wrong_size: AtomicBool::new(false),
            control_calls: AtomicUsize::new(0),
            calls: AtomicUsize::new(0),
            entered: Semaphore::new(0),
            release: Semaphore::new(0),
            completed: Semaphore::new(0),
            disk_replacement_on_thaw: OnceLock::new(),
        })
    }

    async fn entered(&self) {
        tokio::time::timeout(Duration::from_secs(5), self.entered.acquire())
            .await
            .expect("filesystem request reached the guest")
            .unwrap()
            .forget();
    }
}

struct ResizeGuest(Arc<GuestGate>);

#[tonic::async_trait]
impl Guest for ResizeGuest {
    async fn bootstrap(
        &self,
        _: Request<GuestBootstrapRequest>,
    ) -> Result<Response<GuestBootstrapResponse>, Status> {
        Err(Status::unimplemented("fixture is already initialized"))
    }

    async fn init(
        &self,
        _: Request<GuestInitRequest>,
    ) -> Result<Response<GuestInitResponse>, Status> {
        Err(Status::unimplemented("fixture is already initialized"))
    }
    async fn ping(&self, _: Request<PingRequest>) -> Result<Response<PingResponse>, Status> {
        Ok(Response::new(PingResponse {
            version: "0.13.1".into(),
            ..Default::default()
        }))
    }
    async fn shutdown(
        &self,
        _: Request<ShutdownRequest>,
    ) -> Result<Response<ShutdownResponse>, Status> {
        Ok(Response::new(ShutdownResponse {}))
    }
    async fn quiesce(
        &self,
        _: Request<QuiesceRequest>,
    ) -> Result<Response<QuiesceResponse>, Status> {
        Ok(Response::new(QuiesceResponse { frozen_count: 0 }))
    }
    async fn thaw(&self, _: Request<ThawRequest>) -> Result<Response<ThawResponse>, Status> {
        if let Some((replacement, source)) = self.0.disk_replacement_on_thaw.get() {
            let source = source
                .upgrade()
                .ok_or_else(|| Status::internal("copy source fixture was dropped"))?;
            tokio::fs::rename(replacement, source.layout.disk_path())
                .await
                .map_err(|error| Status::internal(error.to_string()))?;
            let policy = OutboundNetworkConfig {
                mode: NetworkMode::Disabled,
                ..Default::default()
            };
            source
                .runtime
                .box_manager
                .save_outbound(source.id(), &policy)
                .map_err(|error| Status::internal(error.to_string()))?;
        }
        Ok(Response::new(ThawResponse { thawed_count: 0 }))
    }
    async fn sync_clock(
        &self,
        _: Request<SyncClockRequest>,
    ) -> Result<Response<SyncClockResponse>, Status> {
        Err(Status::unimplemented("unused"))
    }
    async fn cpu_resources(
        &self,
        req: Request<CpuResourcesRequest>,
    ) -> Result<Response<CpuResourcesResponse>, Status> {
        let mut cpu = self.0.cpu.lock();
        let req = req.into_inner();
        cpu.writes.push(("quota", req.quota_us));
        if let Some(code) = cpu.fail_quota.take() {
            return Err(Status::new(code, "injected quota failure"));
        }
        assert!(req.online_count <= cpu.granted);
        cpu.writes.push(("online", req.online_count.into()));
        cpu.online = req.online_count;
        Ok(Response::new(CpuResourcesResponse {
            online: (0..cpu.online).collect(),
        }))
    }

    async fn set_online_cpus(
        &self,
        _: Request<SetOnlineCpusRequest>,
    ) -> Result<Response<SetOnlineCpusResponse>, Status> {
        Err(Status::unimplemented("unused"))
    }
    async fn memory_observation(
        &self,
        request: tonic::Request<boxlite_shared::MemoryObservationRequest>,
    ) -> Result<tonic::Response<boxlite_shared::MemoryObservationResponse>, tonic::Status> {
        self.0
            .memory_observation_calls
            .fetch_add(1, Ordering::SeqCst);
        self.0
            .memory_observation_qualify
            .lock()
            .unwrap()
            .push(request.into_inner().qualify);
        if self.0.hang_memory_observation.load(Ordering::SeqCst) {
            self.0.observation_entered.notify_one();
            std::future::pending::<()>().await;
        }
        if self.0.legacy_memory_rpc.load(Ordering::SeqCst) {
            return Err(Status::unimplemented("memory observation"));
        }
        let memory = self
            .0
            .memory
            .as_ref()
            .ok_or_else(|| Status::unimplemented("memory observation"))?;
        Ok(Response::new(MemoryObservationResponse {
            version: self.0.observation_version.load(Ordering::SeqCst),
            managed_bytes: memory.managed_bytes.load(Ordering::SeqCst),
        }))
    }

    async fn set_container_memory_limit(
        &self,
        request: tonic::Request<boxlite_shared::SetContainerMemoryLimitRequest>,
    ) -> Result<tonic::Response<boxlite_shared::SetContainerMemoryLimitResponse>, tonic::Status>
    {
        let req = request.into_inner();
        self.0
            .limit_calls
            .lock()
            .unwrap()
            .push((req.container_id, req.memory_limit_bytes));
        if self.0.fail_limit_once.swap(false, Ordering::SeqCst) {
            return Err(Status::internal("injected cgroup limit failure"));
        }
        Ok(Response::new(
            boxlite_shared::SetContainerMemoryLimitResponse {},
        ))
    }
    async fn resize_filesystem(
        &self,
        request: Request<ResizeFilesystemRequest>,
    ) -> Result<Response<ResizeFilesystemResponse>, Status> {
        let request = request.into_inner();
        assert_eq!(request.device, "/dev/vda");
        assert_eq!(request.minimum_bytes, 20_u64 << 30);
        let gate = Arc::clone(&self.0);
        // The guest keeps resizing after the RPC caller stops waiting.
        tokio::spawn(async move {
            gate.calls.fetch_add(1, Ordering::SeqCst);
            gate.entered.add_permits(1);
            gate.release.acquire().await.unwrap().forget();
            if gate.fail.load(Ordering::SeqCst) {
                return Err(Status::unimplemented("injected old guest"));
            }
            gate.completed.add_permits(1);
            Ok(Response::new(ResizeFilesystemResponse {}))
        })
        .await
        .unwrap()
    }
    async fn get_metrics(
        &self,
        _: Request<boxlite_shared::GetMetricsRequest>,
    ) -> Result<Response<boxlite_shared::GetMetricsResponse>, Status> {
        Err(Status::unimplemented("unused"))
    }
}

struct Fixture {
    bx: Arc<crate::LiteBox>,
    inner: Arc<BoxImpl>,
    home: tempfile::TempDir,
    server: JoinHandle<()>,
    _shim: ChildGuard,
}

impl Fixture {
    fn completed_disk_size_gb(&self) -> Option<i64> {
        self.inner
            .runtime
            .box_manager
            .db()
            .conn()
            .query_row(
                "SELECT json_extract(json, '$.disk_size_gb') FROM box_state WHERE id = ?1",
                [self.inner.id().as_str()],
                |row| row.get(0),
            )
            .unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

async fn fixture(gate: Arc<GuestGate>, kind: VmmKind) -> Fixture {
    let memory_mib = gate.memory.as_ref().map(|_| BOOT_MEMORY);
    fixture_with_memory_mib(gate, kind, memory_mib).await
}

async fn fixture_with_memory_mib(
    gate: Arc<GuestGate>,
    kind: VmmKind,
    memory_mib: Option<u32>,
) -> Fixture {
    resource_fixture(
        gate,
        kind,
        BoxOptions {
            memory_mib,
            ..Default::default()
        },
    )
    .await
}

async fn resource_fixture(gate: Arc<GuestGate>, kind: VmmKind, options: BoxOptions) -> Fixture {
    let (fixture, live) = staged_resources(gate, kind, options).await;
    assert!(fixture.inner.live.set(live).is_ok());
    fixture
}

async fn staged_resources(
    gate: Arc<GuestGate>,
    kind: VmmKind,
    options: BoxOptions,
) -> (Fixture, LiveState) {
    let memory_mib = options.memory_mib;
    let home = tempfile::tempdir_in("/tmp").unwrap();
    let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: home.path().to_path_buf(),
        image_registries: vec![],
        ..Default::default()
    })
    .unwrap();
    let id = BoxIDMint::mint();
    let mut config = BoxConfig {
        id: id.clone(),
        name: None,
        created_at: Utc::now(),
        container: ContainerRuntimeConfig {
            id: ContainerID::new(),
        },
        options: BoxOptions {
            disk_size_gb: Some(10),
            memory_mib,
            auto_delete: Some(0),
            detach: true,
            ..options
        },
        engine_kind: kind,
        box_home: runtime.layout.boxes_dir().join(id.as_str()),
    };
    config.options.advanced.vmm = Some(kind);
    let mut state = BoxState::new();
    state.status = BoxStatus::Running;
    let lock_id = runtime.lock_manager.allocate().unwrap();
    runtime
        .disk_lock_manager
        .allocate_and_retrieve(lock_id)
        .unwrap();
    state.set_lock_id(lock_id);
    runtime.box_manager.add_box(&config, &state).unwrap();
    let inner = BoxImpl::new(
        config,
        state,
        runtime.clone(),
        runtime.shutdown_token.child_token(),
    );
    let disk = Qcow2Helper::create_disk(&inner.layout.disk_path(), true).unwrap();
    let base = Qcow2Helper::create_disk(&home.path().join("base.qcow2"), true).unwrap();
    std::fs::create_dir_all(inner.layout.sockets_dir()).unwrap();
    inner.layout.sockets().ensure().unwrap();
    let path = inner.layout.disk_path();
    let control_gate = gate.clone();
    vmm_socket::serve(&inner.layout.sockets().vmm_sock(), move |op, directory| {
        assert!(directory.is_none());
        let (block_id, bytes) = match op {
            ControlOp::Vcpus { target: None } => {
                return Ok(ControlReply::Vcpus(crate::vmm::VcpuStatus {
                    target: control_gate.cpu.lock().granted,
                    online: None,
                }));
            }
            ControlOp::Vcpus {
                target: Some(target),
            } => {
                let mut cpu = control_gate.cpu.lock();
                assert!(target >= cpu.online);
                cpu.writes.push(("grant", target.into()));
                cpu.granted = target;
                return Ok(ControlReply::VcpusUpdated);
            }
            ControlOp::ResizeDisk { block_id, bytes } => (block_id, bytes),
            // No engine answers a stop here; the signal path ends the stand-in.
            ControlOp::Vm { .. } => return Err(ControlError::Unsupported("no engine".into())),
            ControlOp::Memory { target_mib } => {
                let Some(memory) = control_gate.memory.as_ref() else {
                    return Err(ControlError::Unsupported("no memory engine".into()));
                };
                let mut status = memory.status.lock().unwrap();
                if let Some(target) = target_mib {
                    memory.set_calls.fetch_add(1, Ordering::SeqCst);
                    if memory.wrong_set_reply.swap(false, Ordering::SeqCst) {
                        return Ok(ControlReply::DiskSize(0));
                    }
                    if memory.drop_once.swap(false, Ordering::SeqCst) {
                        return Err(ControlError::Failed(
                            "command dropped before submission".into(),
                        ));
                    }
                    let retained_empty_mib =
                        if memory.retain_empty_once.swap(false, Ordering::SeqCst) {
                            128
                        } else {
                            0
                        };
                    *status = vmm_socket::MemoryObservation {
                        requested_mib: target,
                        plugged_mib: target,
                        mapped_mib: target + retained_empty_mib,
                        retained_empty_mib,
                    };
                    memory
                        .managed_bytes
                        .store(GUEST_BASELINE + (u64::from(target) << 20), Ordering::SeqCst);
                    return Ok(ControlReply::MemoryTargetPublished);
                }
                if let Some(err) = memory.get_error.lock().unwrap().clone() {
                    return Err(err);
                }
                if memory.wrong_get_reply.swap(false, Ordering::SeqCst) {
                    return Ok(ControlReply::DiskSize(0));
                }
                return Ok(ControlReply::Memory(*status));
            }
            #[cfg(feature = "native")]
            _ => panic!("expected a disk resize request"),
        };
        assert_eq!(block_id, "vda");
        control_gate.control_calls.fetch_add(1, Ordering::SeqCst);
        if control_gate.control_refuses.load(Ordering::SeqCst) {
            return Err(ControlError::InvalidInput("injected resize refusal".into()));
        }
        if control_gate.control_fails.load(Ordering::SeqCst) {
            return Err(ControlError::Failed("device timed out".into()));
        }
        if Qcow2Helper::qcow2_virtual_size(&path).unwrap() < bytes {
            // Fake the device boundary with a real image made by production code.
            // The native acceptance test covers imago's in-place grow separately.
            let replacement = path.with_extension("replacement");
            let image = Qcow2Helper::create_cow_child_disk(
                base.path(),
                BackingFormat::Qcow2,
                &replacement,
                bytes,
            )
            .unwrap();
            std::fs::rename(image.path(), &path).unwrap();
        }
        let actual = Qcow2Helper::qcow2_virtual_size(&path).unwrap();
        if control_gate
            .control_reports_wrong_size
            .load(Ordering::SeqCst)
        {
            return Ok(ControlReply::DiskSize(actual - 512));
        }
        Ok(ControlReply::DiskSize(actual))
    })
    .unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let incoming =
        tonic::transport::server::TcpIncoming::from_listener(listener, true, None).unwrap();
    let has_memory = gate.memory.is_some();
    let server = tokio::spawn(async move {
        tonic::transport::Server::builder()
            .add_service(GuestServer::new(ResizeGuest(gate)))
            .serve_with_incoming(incoming)
            .await
            .unwrap();
    });
    let (child, vm) = crate::vmm::controller::stand_in_shim(&inner.layout, inner.id(), kind);
    let shim = ChildGuard(child);
    if kind == VmmKind::Native && has_memory {
        runtime
            .box_manager
            .save_memory_resize(
                inner.id(),
                crate::litebox::state::MemoryResizeState {
                    shim: vm.checked_record().unwrap(),
                    baseline_bytes: GUEST_BASELINE,
                    completed_mib: memory_mib.unwrap_or(BOOT_MEMORY),
                    pending_mib: None,
                },
            )
            .unwrap();
    }
    {
        let mut state = inner.state.write();
        state.pid = Some(vm.pid());
        inner
            .runtime
            .box_manager
            .save_box(inner.id(), &state)
            .unwrap();
    }
    let live = LiveState::new(
        vm,
        GuestSession::new(BoxTransport::tcp(address.port())),
        None,
        None,
        BoxMetricsStorage::new(),
        disk,
        None,
        None,
    );
    let inner = Arc::new(inner);
    let bx = Arc::new(crate::LiteBox::new(
        inner.clone(),
        inner.clone(),
        Arc::new(crate::litebox::LocalSnapshotBackend::new(inner.clone())),
    ));
    (
        Fixture {
            bx,
            inner,
            home,
            server,
            _shim: shim,
        },
        live,
    )
}

fn cpu_options() -> BoxOptions {
    let mut options = BoxOptions {
        cpus: Some(2.0),
        max_cpus: Some(4),
        ..Default::default()
    };
    options.advanced.security.jailer_enabled = false;
    options
}

async fn cpu_fixture(gate: Arc<GuestGate>) -> Fixture {
    resource_fixture(gate, VmmKind::Native, cpu_options()).await
}

#[tokio::test]
async fn resize_cpus_releases_admission_when_the_database_is_busy() {
    for attached in [true, false] {
        check_cpu_admission_under_contention(attached).await;
    }
}

async fn check_cpu_admission_under_contention(attached: bool) {
    let gate = GuestGate::new();
    let (f, live) = staged_resources(gate.clone(), VmmKind::Native, cpu_options()).await;
    let mut live = Some(live);
    if attached {
        assert!(f.inner.live.set(live.take().unwrap()).is_ok());
    }
    let db = f.inner.runtime.box_manager.db();
    let (locked, ready) = oneshot::channel();
    let (unlock, release) = std::sync::mpsc::channel();
    let holder = std::thread::spawn(move || {
        let _guard = db.conn();
        locked.send(()).unwrap();
        release.recv_timeout(Duration::from_secs(5))
    });
    ready.await.unwrap();
    let request = crate::ResizeOptions {
        cpus: Some(4.0),
        ..Default::default()
    };
    let result = f.bx.resize(request).await;
    let _ = unlock.send(());
    assert!(
        holder.join().unwrap().is_ok(),
        "CPU resize waited for the shared database lock, attached={attached}"
    );
    assert!(matches!(result, Err(BoxliteError::Database(_))));
    assert!(gate.cpu.lock().writes.is_empty());
    if let Some(live) = live {
        assert!(f.inner.live.set(live).is_ok());
    }
    assert_eq!(
        f.bx.resize(request).await.unwrap().cpus.unwrap().cores(),
        4.0
    );
}

#[tokio::test]
async fn resize_cpus_accepts_a_new_target_after_partial_failure() {
    let gate = GuestGate::new();
    let f = cpu_fixture(gate.clone()).await;
    let resize = |cpus| {
        f.bx.resize(crate::ResizeOptions {
            cpus: Some(cpus),
            ..Default::default()
        })
    };
    assert!(resize(1.5).await.is_err());
    for bad in [0.0, 65.0] {
        assert!(matches!(
            resize(bad).await,
            Err(BoxliteError::InvalidArgument(_))
        ));
    }
    assert!(matches!(
        resize(4.001).await,
        Err(BoxliteError::InvalidState(_))
    ));
    assert!(gate.cpu.lock().writes.is_empty());
    let stale = f.inner.state.read().clone();
    let result = resize(4.0).await.unwrap();
    assert_eq!(result.cpus.unwrap().cores(), 4.0);
    assert_eq!(result.max_cpus, 4);
    gate.cpu.lock().fail_quota = Some(tonic::Code::FailedPrecondition);
    assert!(resize(1.0).await.is_err());
    assert_eq!(f.bx.resize(Default::default()).await.unwrap(), result);
    let shrunk = resize(2.0).await.unwrap();
    assert_eq!(shrunk.cpus.unwrap().cores(), 2.0);
    assert_eq!(
        gate.cpu.lock().writes,
        [
            ("grant", 4),
            ("quota", 400000),
            ("online", 4),
            ("quota", 100000),
            ("quota", 200000),
            ("online", 2),
            ("grant", 2)
        ]
    );

    fail_cpu_save(&f, &gate, 3).await;
    assert_eq!(f.bx.resize(Default::default()).await.unwrap(), shrunk);
    assert_eq!(resize(4.0).await.unwrap(), result);
    f.inner
        .runtime
        .box_manager
        .save_box(f.inner.id(), &stale)
        .unwrap();
    assert_eq!(f.bx.resize(Default::default()).await.unwrap(), result);
}

async fn fail_cpu_save(f: &Fixture, gate: &GuestGate, count: u32) {
    let db = f.inner.runtime.box_manager.db();
    db.conn()
        .execute_batch(
            "CREATE TRIGGER fail_cpu_commit BEFORE UPDATE ON box_state
             BEGIN SELECT RAISE(ABORT, 'injected persistence failure'); END;",
        )
        .unwrap();
    let result =
        f.bx.resize(crate::ResizeOptions {
            cpus: Some(count.into()),
            ..Default::default()
        })
        .await;
    db.conn()
        .execute_batch("DROP TRIGGER fail_cpu_commit")
        .unwrap();
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("injected persistence failure")
    );
    assert_eq!(gate.cpu.lock().online, count);
}

async fn retry_intermediate_cpu_target(saved: u32, live: u32) {
    let gate = GuestGate::new();
    let f = cpu_fixture(gate.clone()).await;
    let resize = |cpus| {
        f.bx.resize(crate::ResizeOptions {
            cpus: Some(cpus),
            ..Default::default()
        })
    };
    let committed = resize(saved.into()).await.unwrap();
    fail_cpu_save(&f, &gate, live).await;
    assert_eq!(f.bx.resize(Default::default()).await.unwrap(), committed);

    // The fixture checks that the guest only uses CPUs backed by VMM workers.
    assert_eq!(resize(3.0).await.unwrap().cpus.unwrap().cores(), 3.0);
    let cpu = gate.cpu.lock();
    assert_eq!((cpu.granted, cpu.online), (3, 3));
}

#[tokio::test]
async fn resize_cpus_after_unsaved_growth() {
    retry_intermediate_cpu_target(2, 4).await;
}

#[tokio::test]
async fn resize_cpus_after_unsaved_shrink() {
    retry_intermediate_cpu_target(4, 2).await;
}

const SAVED_DISK_GIB: u64 = 20;
const COPIED_DISK_BYTES: u64 = 22 << 30;
const GROWN_DISK_BYTES: u64 = 24 << 30;

async fn copy_fixture() -> Fixture {
    let gate = GuestGate::new();
    gate.fail.store(false, Ordering::SeqCst);
    gate.release.add_permits(1);
    let fixture = fixture(Arc::clone(&gate), VmmKind::Native).await;
    fixture
        .bx
        .resize(crate::ResizeOptions {
            disk_size_gb: Some(SAVED_DISK_GIB),
            ..crate::ResizeOptions::default()
        })
        .await
        .unwrap();
    assert_eq!(
        OutboundNetworkConfig::from(&fixture.inner.config.options.network).mode,
        NetworkMode::Enabled
    );

    fixture
        .inner
        .live_vm()
        .unwrap()
        .resize_disk(COPIED_DISK_BYTES, Duration::from_secs(15))
        .await
        .unwrap();
    let replacement = Qcow2Helper::create_cow_child_disk(
        &fixture.home.path().join("base.qcow2"),
        BackingFormat::Qcow2,
        &fixture.home.path().join("grown.qcow2"),
        GROWN_DISK_BYTES,
    )
    .unwrap()
    .leak();
    // Thaw runs after the image capture and before recording the copy options.
    gate.disk_replacement_on_thaw
        .set((replacement, Arc::downgrade(&fixture.inner)))
        .unwrap();

    fixture
}

fn restore_source_network(fixture: &Fixture) {
    fixture
        .inner
        .runtime
        .box_manager
        .save_outbound(fixture.inner.id(), &OutboundNetworkConfig::default())
        .unwrap();
}

fn assert_copied_disk_and_options(fixture: &Fixture, copied_disk: &Path, options: &BoxOptions) {
    assert_eq!(
        Qcow2Helper::qcow2_virtual_size(&fixture.inner.layout.disk_path()).unwrap(),
        GROWN_DISK_BYTES,
        "the source must grow when the guest thaws"
    );
    let copied_bytes = Qcow2Helper::qcow2_virtual_size(copied_disk).unwrap();
    assert_eq!(copied_bytes, COPIED_DISK_BYTES);
    assert_eq!(
        OutboundNetworkConfig::from(&options.network).mode,
        NetworkMode::Disabled,
        "the copy must carry the outbound policy committed during thaw"
    );
    assert_eq!(
        options.disk_size_gb,
        Some(SAVED_DISK_GIB),
        "the copy options must carry the last saved disk size"
    );
}

#[tokio::test]
async fn export_copy_uses_latest_saved_disk_size() {
    let fixture = copy_fixture().await;
    let archive = fixture
        .bx
        .export(
            Default::default(),
            &fixture.home.path().join("copy.boxlite"),
        )
        .await
        .unwrap();
    restore_source_network(&fixture);
    let extracted = tempfile::tempdir_in(fixture.home.path()).unwrap();
    extract_archive(archive.path(), extracted.path()).unwrap();
    let manifest: ArchiveManifest =
        serde_json::from_slice(&std::fs::read(extracted.path().join(MANIFEST_FILENAME)).unwrap())
            .unwrap();
    assert_copied_disk_and_options(
        &fixture,
        &extracted.path().join(CONTAINER_DISK),
        &manifest.box_options.unwrap(),
    );
}

#[tokio::test]
async fn clone_copy_uses_latest_saved_disk_size() {
    let fixture = copy_fixture().await;
    let clone = fixture
        .bx
        .clone_box(Default::default(), None)
        .await
        .unwrap();
    restore_source_network(&fixture);
    let (config, _) = fixture
        .inner
        .runtime
        .box_manager
        .box_by_id(clone.id())
        .unwrap()
        .unwrap();
    assert_copied_disk_and_options(
        &fixture,
        &config.box_home.join("disks").join(CONTAINER_DISK),
        &config.options,
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn online_capture_clones_from_local_set() {
    let fixture = copy_fixture().await;
    let local = tokio::task::LocalSet::new();
    let clone = local
        .run_until(fixture.bx.clone_box(Default::default(), None))
        .await
        .unwrap();
    assert_ne!(fixture.bx.id(), clone.id());
    assert_eq!(fixture.inner.state.read().status, BoxStatus::Running);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resize_persists_after_guest_success_when_caller_cancels() {
    let gate = GuestGate::new();
    let fixture = fixture(gate.clone(), VmmKind::Native).await;
    let target = crate::ResizeOptions {
        disk_size_gb: Some(20),
        ..crate::ResizeOptions::default()
    };
    let bx = fixture.bx.clone();
    let first = tokio::spawn(async move { bx.resize(target).await });
    gate.entered().await;
    assert_eq!(fixture.completed_disk_size_gb(), None);
    gate.release.add_permits(1);
    let error = first.await.unwrap().unwrap_err();
    assert!(matches!(error, BoxliteError::Unsupported(_)));
    assert!(error.to_string().contains("partially completed"));
    assert_eq!(fixture.completed_disk_size_gb(), None);
    assert_eq!(
        fixture
            .bx
            .resize(Default::default())
            .await
            .unwrap()
            .disk_size_gb,
        20
    );
    assert_eq!(fixture.completed_disk_size_gb(), None);

    gate.fail.store(false, Ordering::SeqCst);
    let bx = fixture.bx.clone();
    let retry = tokio::spawn(async move { bx.resize(target).await });
    gate.entered().await;
    assert_eq!(fixture.completed_disk_size_gb(), None);
    retry.abort();
    assert!(retry.await.unwrap_err().is_cancelled());
    let locker = fixture
        .inner
        .runtime
        .lock_manager
        .retrieve(fixture.inner.state.read().lock_id.unwrap())
        .unwrap();
    assert!(
        LockGuard::try_new(locker.as_ref()).is_none(),
        "the detached resize still owns lifecycle admission"
    );
    let inner = fixture.inner.clone();
    let mut stop = tokio::spawn(async move { inner.stop().await });
    assert!(
        tokio::time::timeout(Duration::from_millis(30), &mut stop)
            .await
            .is_err(),
        "stop waits for the admitted grow"
    );
    gate.release.add_permits(1);
    tokio::time::timeout(Duration::from_secs(5), stop)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let (config, state) = fixture
        .inner
        .runtime
        .box_manager
        .box_by_id(fixture.inner.id())
        .unwrap()
        .unwrap();
    assert_eq!(fixture.completed_disk_size_gb(), Some(20));
    assert_eq!(config.options.disk_size_gb, Some(10));
    assert_eq!(state.status, BoxStatus::Stopped);
    assert_eq!(gate.control_calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        gate.calls.load(Ordering::SeqCst),
        2,
        "equal target retries the filesystem step"
    );
}

#[tokio::test]
async fn resize_retries_after_guest_timeout_and_late_completion() {
    let gate = GuestGate::new();
    gate.fail.store(false, Ordering::SeqCst);
    let fixture = fixture(gate.clone(), VmmKind::Native).await;
    let target = crate::ResizeOptions {
        disk_size_gb: Some(20),
        ..crate::ResizeOptions::default()
    };
    let bx = fixture.bx.clone();
    let first = tokio::spawn(async move { bx.resize(target).await });
    gate.entered().await;

    // Advance the host deadline once the device request has finished.
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(61)).await;
    tokio::time::resume();
    let error = tokio::time::timeout(Duration::from_secs(5), first)
        .await
        .expect("the host filesystem deadline must bound the resize")
        .unwrap()
        .unwrap_err();
    let BoxliteError::Engine(message) = error else {
        panic!("expected a guest timeout error, got {error}");
    };
    assert!(
        message.contains("guest filesystem resize timed out"),
        "{message}"
    );
    assert!(message.contains("partially completed"), "{message}");
    assert!(message.contains("retry the target"), "{message}");
    assert_eq!(fixture.completed_disk_size_gb(), None);

    gate.release.add_permits(1);
    tokio::time::timeout(Duration::from_secs(5), gate.completed.acquire())
        .await
        .expect("the guest finishes even after the host times out")
        .unwrap()
        .forget();
    assert_eq!(fixture.completed_disk_size_gb(), None);

    let bx = fixture.bx.clone();
    let retry = tokio::spawn(async move { bx.resize(target).await });
    gate.entered().await;
    assert_eq!(fixture.completed_disk_size_gb(), None);
    gate.release.add_permits(1);
    let grown = retry.await.unwrap().unwrap();
    assert_eq!(grown.disk_size_gb, 20);
    assert_eq!(fixture.completed_disk_size_gb(), Some(20));
    assert_eq!(gate.control_calls.load(Ordering::SeqCst), 2);
    assert_eq!(gate.calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn resize_rejects_other_engines_and_supports_stopped_offline_resize() {
    let fixture = fixture(GuestGate::new(), VmmKind::Libkrun).await;
    assert!(matches!(
        fixture.bx.resize(Default::default()).await,
        Err(BoxliteError::Unsupported(_))
    ));
    let paused = self::fixture(GuestGate::new(), VmmKind::Native).await;
    let manager = &paused.inner.runtime.box_manager;
    let mut state = manager.update_box(paused.inner.id()).unwrap();
    state.set_status(crate::BoxStatus::Paused);
    manager.save_box(paused.inner.id(), &state).unwrap();
    assert!(matches!(
        paused.bx.resize(Default::default()).await,
        Err(BoxliteError::InvalidState(_))
    ));
    // Stop a fresh Native box cleanly and perform offline multi-dim resize.
    let fixture = self::fixture(GuestGate::new(), VmmKind::Native).await;
    fixture.inner.stop().await.unwrap();
    assert!(matches!(
        fixture
            .inner
            .resize_running(crate::ResizeOptions {
                memory_mib: Some(2048),
                ..Default::default()
            })
            .await,
        Err(BoxliteError::Stopped(_))
    ));
    let small = crate::ResizeOptions {
        memory_mib: Some(127),
        ..Default::default()
    };
    assert!(matches!(
        fixture.bx.resize(small).await,
        Err(BoxliteError::InvalidArgument(_))
    ));
    let offline = fixture
        .bx
        .resize(crate::ResizeOptions {
            cpus: Some(4.0),
            memory_mib: Some(2048),
            disk_size_gb: Some(15),
        })
        .await
        .unwrap();
    assert_eq!(offline.cpus.unwrap().cores(), 4.0);
    assert_eq!(offline.memory_mib, Some(2048));
    assert_eq!(offline.disk_size_gb, 15);
    assert_eq!(fixture.completed_disk_size_gb(), Some(15));
    assert_eq!(
        Qcow2Helper::qcow2_virtual_size(&fixture.inner.layout.disk_path()).unwrap(),
        15_u64 << 30
    );
    let info = fixture.bx.info().await.unwrap();
    assert_eq!(info.cpus, 4.0);
    assert_eq!(info.memory_mib, 2048);
    assert_eq!(info.disk_size_gb, Some(15));
}

#[tokio::test]
async fn device_refusal_preserves_disk_capacity_and_saved_target() {
    let gate = GuestGate::new();
    gate.control_refuses.store(true, Ordering::SeqCst);
    let fixture = fixture(gate.clone(), VmmKind::Native).await;
    let error = fixture
        .bx
        .resize(crate::ResizeOptions {
            disk_size_gb: Some(20),
            ..crate::ResizeOptions::default()
        })
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        BoxliteError::InvalidArgument(message) if message == "injected resize refusal"
    ));
    assert_eq!(fixture.completed_disk_size_gb(), None);
    assert_eq!(
        fixture
            .bx
            .resize(Default::default())
            .await
            .unwrap()
            .disk_size_gb,
        10
    );
    assert_eq!(fixture.completed_disk_size_gb(), None);
    assert_eq!(gate.control_calls.load(Ordering::SeqCst), 1);
    assert_eq!(gate.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn resize_retries_after_mismatched_device_reply() {
    let gate = GuestGate::new();
    gate.control_reports_wrong_size
        .store(true, Ordering::SeqCst);
    let fixture = fixture(gate.clone(), VmmKind::Native).await;
    let target = crate::ResizeOptions {
        disk_size_gb: Some(20),
        ..crate::ResizeOptions::default()
    };
    let error = fixture.bx.resize(target).await.unwrap_err();
    let BoxliteError::Engine(message) = error else {
        panic!("expected a device reply error, got {error}");
    };
    assert!(message.contains("shim reported"), "{message}");
    assert!(!message.contains("partially completed"), "{message}");
    assert_eq!(gate.calls.load(Ordering::SeqCst), 0);
    assert_eq!(fixture.completed_disk_size_gb(), None);
    assert!(message.contains("completion is unknown"), "{message}");
    assert!(message.contains("retry the target"), "{message}");
    assert_eq!(
        fixture
            .bx
            .resize(Default::default())
            .await
            .unwrap()
            .disk_size_gb,
        20
    );
    assert_eq!(fixture.completed_disk_size_gb(), None);
    assert_eq!(gate.control_calls.load(Ordering::SeqCst), 1);
    gate.control_reports_wrong_size
        .store(false, Ordering::SeqCst);
    gate.fail.store(false, Ordering::SeqCst);
    gate.release.add_permits(1);
    let grown = fixture.bx.resize(target).await.unwrap();
    assert_eq!(
        grown,
        crate::BoxResources {
            disk_size_gb: 20,
            memory_mib: None,
            requested_memory_mib: None,
            plugged_hotplug_memory_mib: None,
            boot_memory_mib: None,
            pending_memory_mib: None,
            cpus: Some(crate::runtime::cpu_count::CpuCount::new(1.0).unwrap()),
            max_cpus: crate::runtime::options::default_native_max_cpus(1),
        }
    );
    assert_eq!(fixture.completed_disk_size_gb(), Some(20));
    assert_eq!(gate.control_calls.load(Ordering::SeqCst), 2);
    assert_eq!(gate.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn resize_reports_partial_completion_after_database_failure_and_retries() {
    let gate = GuestGate::new();
    gate.fail.store(false, Ordering::SeqCst);
    gate.release.add_permits(1);
    let fixture = fixture(gate.clone(), VmmKind::Native).await;
    let db = fixture.inner.runtime.box_manager.db();
    db.conn()
        .execute_batch(
            "CREATE TRIGGER fail_disk_capacity_save BEFORE UPDATE ON box_state
         WHEN json_extract(NEW.json, '$.disk_size_gb') = 20
         BEGIN SELECT RAISE(ABORT, 'injected persistence failure'); END;",
        )
        .unwrap();
    let target = crate::ResizeOptions {
        disk_size_gb: Some(20),
        ..crate::ResizeOptions::default()
    };
    let error = fixture.bx.resize(target).await.unwrap_err();
    let BoxliteError::Database(message) = error else {
        panic!("expected a database error, got {error}");
    };
    assert_eq!(gate.control_calls.load(Ordering::SeqCst), 1);
    assert_eq!(gate.calls.load(Ordering::SeqCst), 1);
    assert!(message.contains("partially completed"), "{message}");
    assert!(message.contains("20 GiB"), "{message}");
    assert!(
        message.contains("injected persistence failure"),
        "{message}"
    );
    assert!(message.contains("retry the target"), "{message}");
    assert_eq!(fixture.completed_disk_size_gb(), None);
    assert_eq!(
        fixture
            .bx
            .resize(Default::default())
            .await
            .unwrap()
            .disk_size_gb,
        20
    );
    assert_eq!(fixture.completed_disk_size_gb(), None);
    assert_eq!(gate.control_calls.load(Ordering::SeqCst), 1);

    db.conn()
        .execute_batch("DROP TRIGGER fail_disk_capacity_save;")
        .unwrap();
    gate.release.add_permits(1);
    let grown = fixture.bx.resize(target).await.unwrap();
    assert_eq!(
        grown,
        crate::BoxResources {
            disk_size_gb: 20,
            memory_mib: None,
            requested_memory_mib: None,
            plugged_hotplug_memory_mib: None,
            boot_memory_mib: None,
            pending_memory_mib: None,
            cpus: Some(crate::runtime::cpu_count::CpuCount::new(1.0).unwrap()),
            max_cpus: crate::runtime::options::default_native_max_cpus(1),
        }
    );
    assert_eq!(fixture.completed_disk_size_gb(), Some(20));
    assert_eq!(gate.control_calls.load(Ordering::SeqCst), 2);
    assert_eq!(gate.calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn resize_rejects_invalid_targets_and_old_shims_before_the_guest() {
    let gate = GuestGate::new();
    let fixture = fixture(gate.clone(), VmmKind::Native).await;
    let disk = fixture.inner.layout.disk_path();
    // Absolute targets: growth only, within the limit.
    for size in [0, 5, 1025] {
        let error = fixture
            .bx
            .resize(crate::ResizeOptions {
                disk_size_gb: Some(size),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert!(
            matches!(error, BoxliteError::InvalidArgument(_)),
            "{size} GiB: {error}"
        );
    }
    assert_eq!(
        gate.control_calls.load(Ordering::SeqCst),
        0,
        "the shim is asked for no invalid target"
    );

    // A shim of an older runtime has no control channel at the socket path.
    std::fs::remove_file(fixture.inner.layout.sockets().vmm_sock()).unwrap();
    let error = fixture
        .bx
        .resize(crate::ResizeOptions {
            disk_size_gb: Some(20),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert!(
        matches!(&error, BoxliteError::Unsupported(message) if message.contains("restart with the current runtime")),
        "{error}"
    );
    assert_eq!(gate.control_calls.load(Ordering::SeqCst), 0);
    assert_eq!(gate.calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        Qcow2Helper::qcow2_virtual_size(&disk).unwrap(),
        10_u64 << 30
    );
    assert_eq!(fixture.completed_disk_size_gb(), None);
    // The allocation is still queried.
    assert_eq!(
        fixture
            .bx
            .resize(Default::default())
            .await
            .unwrap()
            .disk_size_gb,
        10
    );
}

#[tokio::test]
async fn resize_reports_an_unknown_capacity_after_a_device_failure_and_retries() {
    let gate = GuestGate::new();
    gate.fail.store(false, Ordering::SeqCst);
    gate.release.add_permits(1);
    gate.control_fails.store(true, Ordering::SeqCst);
    let fixture = fixture(gate.clone(), VmmKind::Native).await;
    let disk = fixture.inner.layout.disk_path();
    let target = crate::ResizeOptions {
        disk_size_gb: Some(20),
        ..Default::default()
    };
    let error = fixture.bx.resize(target).await.unwrap_err();
    let BoxliteError::Engine(message) = error else {
        panic!("expected an engine failure, got {error}");
    };
    assert!(
        message.contains("completion is unknown")
            && message.contains("device timed out")
            && message.contains("query allocation or retry the target"),
        "{message}"
    );
    assert!(!message.contains("partially completed"), "{message}");
    assert_eq!(
        gate.calls.load(Ordering::SeqCst),
        0,
        "an unconfirmed growth does not reach the guest"
    );
    assert_eq!(fixture.completed_disk_size_gb(), None);
    assert_eq!(
        Qcow2Helper::qcow2_virtual_size(&disk).unwrap(),
        10_u64 << 30
    );

    // The same target is requested again, and confirmed.
    gate.control_fails.store(false, Ordering::SeqCst);
    let grown = fixture.bx.resize(target).await.unwrap();
    assert_eq!(
        grown,
        crate::BoxResources {
            disk_size_gb: 20,
            memory_mib: None,
            requested_memory_mib: None,
            plugged_hotplug_memory_mib: None,
            boot_memory_mib: None,
            pending_memory_mib: None,
            cpus: Some(crate::runtime::cpu_count::CpuCount::new(1.0).unwrap()),
            max_cpus: crate::runtime::options::default_native_max_cpus(1),
        }
    );
    assert_eq!(fixture.completed_disk_size_gb(), Some(20));
    assert_eq!(
        Qcow2Helper::qcow2_virtual_size(&disk).unwrap(),
        20_u64 << 30
    );
    assert_eq!(gate.control_calls.load(Ordering::SeqCst), 2);
    assert_eq!(gate.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn resize_rejects_a_handle_from_an_earlier_vm_run() {
    let gate = GuestGate::new();
    gate.fail.store(false, Ordering::SeqCst);
    gate.release.add_permits(1);
    let fixture = fixture(gate.clone(), VmmKind::Native).await;
    let mut replacement = fixture
        .inner
        .runtime
        .box_manager
        .update_box(fixture.inner.id())
        .unwrap();
    replacement.started_at = Some(Utc::now());
    fixture
        .inner
        .runtime
        .box_manager
        .save_box(fixture.inner.id(), &replacement)
        .unwrap();

    let result = fixture
        .bx
        .resize(crate::ResizeOptions {
            disk_size_gb: Some(20),
            ..crate::ResizeOptions::default()
        })
        .await;
    assert!(
        matches!(result, Err(BoxliteError::Stopped(_))),
        "a cached guest connection must not resize a replacement VM: {result:?}"
    );
    assert_eq!(gate.calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        Qcow2Helper::qcow2_virtual_size(&fixture.inner.layout.disk_path()).unwrap(),
        10_u64 << 30
    );
}

#[tokio::test]
async fn resize_serializes_with_disk_operations_and_stop_uses_the_lifecycle_lock() {
    let gate = GuestGate::new();
    gate.fail.store(false, Ordering::SeqCst);
    let fixture = fixture(gate.clone(), VmmKind::Native).await;
    let disk_locker = fixture.inner.disk_locker().unwrap();
    let disk_guard = LockGuard::new_async(disk_locker.as_ref()).await;
    let bx = fixture.bx.clone();
    let mut grow = tokio::spawn(async move {
        bx.resize(crate::ResizeOptions {
            disk_size_gb: Some(20),
            ..crate::ResizeOptions::default()
        })
        .await
    });
    assert!(
        tokio::time::timeout(Duration::from_millis(30), &mut grow)
            .await
            .is_err()
    );
    assert_eq!(
        Qcow2Helper::qcow2_virtual_size(&fixture.inner.layout.disk_path()).unwrap(),
        10_u64 << 30
    );
    drop(disk_guard);
    gate.entered().await;
    let lock_id = fixture.inner.state.read().lock_id.unwrap();
    let independent = fixture
        .inner
        .runtime
        .lock_manager
        .retrieve(lock_id)
        .unwrap();
    assert!(
        LockGuard::try_new(&*independent).is_none(),
        "grow owns the lifecycle lock"
    );
    let mut stop = Box::pin(fixture.inner.stop());
    assert!(futures::poll!(&mut stop).is_pending());
    assert!(
        !fixture.inner.shutdown_token.is_cancelled(),
        "stop must wait until the admitted filesystem grow finishes"
    );
    gate.release.add_permits(1);
    grow.await.unwrap().unwrap();
    tokio::time::timeout(Duration::from_secs(5), stop)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn resize_capacity_is_carried_into_clones_and_exported_options() {
    let gate = GuestGate::new();
    gate.fail.store(false, Ordering::SeqCst);
    gate.release.add_permits(1);
    let fixture = fixture(gate, VmmKind::Native).await;
    fixture
        .bx
        .resize(crate::ResizeOptions {
            disk_size_gb: Some(20),
            ..crate::ResizeOptions::default()
        })
        .await
        .unwrap();
    fixture.bx.stop().await.unwrap();

    let cloned = fixture
        .bx
        .clone_box(Default::default(), None)
        .await
        .unwrap();
    let (config, _) = fixture
        .inner
        .runtime
        .box_manager
        .box_by_id(cloned.id())
        .unwrap()
        .unwrap();
    assert_eq!(config.options.disk_size_gb, Some(20));
    assert_eq!(
        config
            .options
            .advanced
            .security
            .resource_limits
            .max_file_size,
        None
    );

    let destination = tempfile::tempdir().unwrap();
    let exported = fixture
        .bx
        .export(Default::default(), destination.path())
        .await
        .unwrap();
    let file = std::fs::File::open(exported.path()).unwrap();
    let mut archive = ::tar::Archive::new(zstd::Decoder::new(file).unwrap());
    let mut found = false;
    for entry in archive.entries().unwrap() {
        let entry = entry.unwrap();
        if entry.path().unwrap() == std::path::Path::new(crate::litebox::archive::MANIFEST_FILENAME)
        {
            let manifest: crate::litebox::archive::ArchiveManifest =
                serde_json::from_reader(entry).unwrap();
            let options = manifest.box_options.unwrap();
            assert_eq!(options.disk_size_gb, Some(20));
            assert_eq!(
                options.advanced.security.resource_limits.max_file_size,
                None
            );
            found = true;
            break;
        }
    }
    assert!(found, "export contains the effective options");
}

#[tokio::test]
async fn memory_resize_retries_without_double_publishing_and_rejects_unconverged_targets() {
    let memory = MemoryGate::new(true);
    let fixture = fixture(
        GuestGate::with_memory(Some(memory.clone())),
        VmmKind::Native,
    )
    .await;
    let grow = crate::ResizeOptions {
        memory_mib: Some(1024),
        ..Default::default()
    };
    assert!(fixture.bx.resize(grow).await.is_err());
    let state = fixture
        .bx
        .resize(crate::ResizeOptions::default())
        .await
        .unwrap();
    assert_eq!(
        serde_json::to_value(state).unwrap(),
        serde_json::json!({
            "disk_size_gb": 10,
            "max_cpus": crate::runtime::options::default_native_max_cpus(1),
            "cpus": 1,
            "memory_mib": BOOT_MEMORY,
            "requested_memory_mib": BOOT_MEMORY,
            "plugged_hotplug_memory_mib": 0,
            "boot_memory_mib": BOOT_MEMORY,
            "pending_memory_mib": 1024,
        })
    );
    assert_eq!(
        fixture.bx.resize(grow).await.unwrap().memory_mib,
        Some(1024)
    );
    assert_eq!(memory.set_calls.load(Ordering::SeqCst), 2);

    // Model a command published before the runtime lost its response. A retained
    // empty slot and an offline guest both prevent adoption of a new target.
    let manager = &fixture.inner.runtime.box_manager;
    let mut pending = manager.memory_resize(fixture.inner.id()).unwrap().unwrap();
    pending.pending_mib = Some(768);
    manager
        .save_memory_resize(fixture.inner.id(), pending)
        .unwrap();
    *memory.status.lock().unwrap() = vmm_socket::MemoryObservation {
        requested_mib: 256,
        plugged_mib: 256,
        mapped_mib: 384,
        retained_empty_mib: 128,
    };
    memory
        .managed_bytes
        .store(GUEST_BASELINE + (256 << 20), Ordering::SeqCst);
    let resumed = fixture.bx.resize(grow).await.unwrap();
    assert_eq!(resumed.memory_mib, Some(1024));
    memory.status.lock().unwrap().retained_empty_mib = 0;
    memory
        .managed_bytes
        .store(GUEST_BASELINE + (128 << 20), Ordering::SeqCst);
    assert!(matches!(
        fixture.bx.resize(grow).await,
        Err(BoxliteError::InvalidState(_))
    ));
    memory
        .managed_bytes
        .store(GUEST_BASELINE + (256 << 20), Ordering::SeqCst);
    let shrink = crate::ResizeOptions {
        memory_mib: Some(768),
        ..Default::default()
    };
    manager
        .db()
        .conn()
        .execute_batch(
            "CREATE TRIGGER refuse_completion BEFORE UPDATE ON box_state
         WHEN json_extract(NEW.json, '$.memory_resize.completed_mib') = 768
         BEGIN SELECT RAISE(ABORT, 'injected memory persistence failure'); END;",
        )
        .unwrap();
    let error = fixture.bx.resize(shrink).await.unwrap_err();
    assert!(
        matches!(&error, BoxliteError::Database(message) if message.contains("injected memory persistence failure"))
    );
    let progress = fixture
        .bx
        .resize(crate::ResizeOptions::default())
        .await
        .unwrap();
    assert_eq!(progress.pending_memory_mib, Some(768));
    assert_eq!(progress.memory_mib, Some(1024));
    manager
        .db()
        .conn()
        .execute_batch("DROP TRIGGER refuse_completion")
        .unwrap();
    let shrunk = fixture.bx.resize(shrink).await.unwrap();
    assert_eq!(shrunk.memory_mib, Some(768));
    let vmm = fixture
        .inner
        .live_vm()
        .unwrap()
        .memory_status(Duration::from_secs(15))
        .await
        .unwrap();
    assert_eq!(
        vmm.mapped_mib, 384,
        "partially occupied slots may remain mapped"
    );
    assert_eq!(memory.set_calls.load(Ordering::SeqCst), 2);
    assert!(
        manager
            .memory_resize(fixture.inner.id())
            .unwrap()
            .unwrap()
            .pending_mib
            .is_none()
    );
}

#[tokio::test]
async fn memory_resize_accepts_aligned_endpoints_and_rejects_invalid_targets() {
    let memory = MemoryGate::new(false);
    let fixture = fixture(
        GuestGate::with_memory(Some(memory.clone())),
        VmmKind::Native,
    )
    .await;
    let request = |target| crate::ResizeOptions {
        memory_mib: Some(target),
        ..Default::default()
    };

    for target in [BOOT_MEMORY - 128, BOOT_MEMORY + 1, MAX_MEMORY + 128] {
        let result = fixture.bx.resize(request(target)).await;
        if target == BOOT_MEMORY + 1 {
            assert!(matches!(result, Err(BoxliteError::InvalidArgument(_))));
        } else {
            assert!(matches!(result, Err(BoxliteError::InvalidState(_))));
        }
        assert_eq!(memory.set_calls.load(Ordering::SeqCst), 0);
    }
    let state = fixture
        .bx
        .resize(crate::ResizeOptions::default())
        .await
        .unwrap();
    assert_eq!(state.pending_memory_mib, None);
    assert_eq!(state.memory_mib, Some(BOOT_MEMORY));

    for (target, calls) in [(MAX_MEMORY, 1), (BOOT_MEMORY, 2)] {
        let state = fixture.bx.resize(request(target)).await.unwrap();
        assert_eq!(state.memory_mib, Some(target));
        assert_eq!(state.plugged_hotplug_memory_mib, Some(target - BOOT_MEMORY));
        assert_eq!(memory.set_calls.load(Ordering::SeqCst), calls);
    }
}

#[tokio::test]
async fn memory_resize_startup_gracefully_degrades_or_rejects_unqualified_guest() {
    let memory = MemoryGate::new(false);
    let gate = GuestGate::with_memory(Some(memory.clone()));
    gate.legacy_memory_rpc.store(true, Ordering::SeqCst);
    let fixture = fixture(gate, VmmKind::Native).await;
    let inner = &fixture.inner;
    let manager = &inner.runtime.box_manager;
    let guest = &inner.live.get().unwrap().guest_session;
    let vm = &inner.live.get().unwrap().vm;
    let original = manager.memory_resize(inner.id()).unwrap().unwrap();

    // 1. With no prior resize (completed_mib == boot_mib), Unsupported degrades to Ok(None).
    let restored =
        crate::litebox::memory_resize::restore(manager, &inner.config, &inner.layout, vm, guest)
            .await
            .unwrap();
    assert_eq!(restored, None);
    assert_eq!(memory.set_calls.load(Ordering::SeqCst), 0);

    // 2. With a prior completed resize (completed_mib > boot_mib), Unsupported fails fast.
    let mut prior = original;
    prior.completed_mib = 1024;
    manager.save_memory_resize(inner.id(), prior).unwrap();
    let error =
        crate::litebox::memory_resize::restore(manager, &inner.config, &inner.layout, vm, guest)
            .await
            .unwrap_err();
    assert!(
        matches!(&error, BoxliteError::Unsupported(message) if message.contains("memory observation")),
        "startup returned {error:?}"
    );
    assert_eq!(memory.set_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn memory_resize_returns_before_a_contended_write_can_publish_a_target() {
    let memory = MemoryGate::new(false);
    let fixture = fixture(
        GuestGate::with_memory(Some(memory.clone())),
        VmmKind::Native,
    )
    .await;
    let db_path = fixture.inner.runtime.layout.db_dir().join("boxlite.db");
    let (locked, ready) = tokio::sync::oneshot::channel();
    let (unlock, release) = std::sync::mpsc::channel();
    let holder = std::thread::spawn(move || {
        let conn = rusqlite::Connection::open(db_path).unwrap();
        conn.execute_batch("BEGIN IMMEDIATE").unwrap();
        locked.send(()).unwrap();
        let _ = release.recv_timeout(Duration::from_secs(30));
        conn.execute_batch("ROLLBACK").unwrap();
    });
    ready.await.unwrap();

    let request = crate::ResizeOptions {
        memory_mib: Some(1024),
        ..Default::default()
    };
    let start = std::time::Instant::now();
    let result = fixture.bx.resize(request).await;
    let elapsed = start.elapsed();
    let _ = unlock.send(());
    holder.join().unwrap();

    assert!(
        elapsed < Duration::from_secs(2),
        "SQLite blocked resize: {elapsed:?}"
    );
    assert!(matches!(result, Err(BoxliteError::Database(_))));
    assert_eq!(memory.set_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        fixture.bx.resize(request).await.unwrap().memory_mib,
        Some(1024)
    );
}

#[tokio::test]
async fn memory_resize_validates_before_control_and_disk_only_skips_telemetry() {
    let gate = GuestGate::new();
    gate.fail.store(false, Ordering::SeqCst);
    gate.release.add_permits(1);
    let fixture = fixture(gate.clone(), VmmKind::Native).await;
    assert!(matches!(
        fixture
            .bx
            .resize(crate::ResizeOptions {
                disk_size_gb: Some(20),
                memory_mib: Some(0),
                ..Default::default()
            })
            .await,
        Err(BoxliteError::InvalidArgument(_))
    ));
    assert!(matches!(
        fixture
            .bx
            .resize(crate::ResizeOptions {
                memory_mib: Some(1152),
                ..Default::default()
            })
            .await,
        Err(BoxliteError::Unsupported(_))
    ));
    assert_eq!(gate.control_calls.load(Ordering::SeqCst), 0);
    let disk = fixture
        .bx
        .resize(crate::ResizeOptions {
            disk_size_gb: Some(20),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(disk.disk_size_gb, 20);
    assert!(disk.memory_mib.is_none());
    assert!(disk.requested_memory_mib.is_none());
    assert!(disk.plugged_hotplug_memory_mib.is_none());
    assert!(disk.pending_memory_mib.is_none());
}

#[tokio::test]
async fn memory_resize_reclaims_retained_empty_slot_when_target_already_requested() {
    let memory = MemoryGate::new(false);
    let fixture = fixture(
        GuestGate::with_memory(Some(memory.clone())),
        VmmKind::Native,
    )
    .await;
    *memory.status.lock().unwrap() = vmm_socket::MemoryObservation {
        requested_mib: 512,
        plugged_mib: 512,
        mapped_mib: 640,
        retained_empty_mib: 128,
    };
    memory
        .managed_bytes
        .store(GUEST_BASELINE + (512 << 20), Ordering::SeqCst);

    let grow = crate::ResizeOptions {
        memory_mib: Some(1024),
        ..Default::default()
    };
    let res = tokio::time::timeout(Duration::from_secs(2), fixture.bx.resize(grow))
        .await
        .expect("resize should not stall waiting on retained_empty_mib")
        .unwrap();
    assert_eq!(res.memory_mib, Some(1024));
    assert_eq!(memory.set_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn memory_resize_polls_and_reclaims_retained_empty_slot_after_transient_failure() {
    let memory = MemoryGate::new(false);
    memory.retain_empty_once.store(true, Ordering::SeqCst);
    let fixture = fixture(
        GuestGate::with_memory(Some(memory.clone())),
        VmmKind::Native,
    )
    .await;

    let grow = crate::ResizeOptions {
        memory_mib: Some(1024),
        ..Default::default()
    };
    let res = tokio::time::timeout(Duration::from_secs(2), fixture.bx.resize(grow))
        .await
        .expect("resize should retry SetTarget during polling to reclaim retained_empty_mib")
        .unwrap();
    assert_eq!(res.memory_mib, Some(1024));
    assert_eq!(memory.set_calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn memory_resize_restore_and_shim_validation_branches() {
    // 1. Box on an unqualified guest kernel degrades restore to Ok(None), allows query, rejects resize.
    let no_mem =
        fixture_with_memory_mib(GuestGate::new(), VmmKind::Native, Some(BOOT_MEMORY)).await;
    assert_eq!(
        crate::litebox::memory_resize::restore(
            &no_mem.inner.runtime.box_manager,
            &no_mem.inner.config,
            &no_mem.inner.layout,
            &no_mem.inner.live.get().unwrap().vm,
            &no_mem.inner.live.get().unwrap().guest_session,
        )
        .await
        .unwrap(),
        None
    );
    let query = no_mem
        .bx
        .resize(crate::ResizeOptions::default())
        .await
        .unwrap();
    assert_eq!(query.disk_size_gb, 10);
    assert_eq!(query.memory_mib, None);
    assert!(matches!(
        no_mem
            .bx
            .resize(crate::ResizeOptions {
                memory_mib: Some(768),
                ..Default::default()
            })
            .await,
        Err(BoxliteError::Unsupported(_))
    ));

    // 2. Non-empty hotplug window on fresh boot fails restore.
    let memory = MemoryGate::new(false);
    let gate = GuestGate::with_memory(Some(memory.clone()));
    let fixture = fixture(gate.clone(), VmmKind::Native).await;
    let inner = &fixture.inner;
    let manager = &inner.runtime.box_manager;
    let guest = &inner.live.get().unwrap().guest_session;
    let vm = &inner.live.get().unwrap().vm;

    memory.status.lock().unwrap().plugged_mib = 128;
    let err =
        crate::litebox::memory_resize::restore(manager, &inner.config, &inner.layout, vm, guest)
            .await
            .unwrap_err();
    assert!(matches!(err, BoxliteError::Engine(ref msg) if msg.contains("not empty")));
    memory.status.lock().unwrap().plugged_mib = 0;

    // 3. restore with completed_mib == boot_mib succeeds with a single guest observation
    //    RPC and without publishing or updating cgroup limit.
    gate.memory_observation_calls.store(0, Ordering::SeqCst);
    assert_eq!(
        crate::litebox::memory_resize::restore(manager, &inner.config, &inner.layout, vm, guest)
            .await
            .unwrap(),
        Some(BOOT_MEMORY)
    );
    assert_eq!(gate.memory_observation_calls.load(Ordering::SeqCst), 1);
    assert_eq!(memory.set_calls.load(Ordering::SeqCst), 0);
    assert!(gate.limit_calls.lock().unwrap().is_empty());

    // 4. restore with completed_mib > boot_mib re-applies the saved target without updating cgroup limit.
    let mut saved = manager.memory_resize(inner.id()).unwrap().unwrap();
    saved.completed_mib = 1024;
    manager.save_memory_resize(inner.id(), saved).unwrap();
    assert_eq!(
        crate::litebox::memory_resize::restore(manager, &inner.config, &inner.layout, vm, guest)
            .await
            .unwrap(),
        Some(1024)
    );
    assert_eq!(memory.set_calls.load(Ordering::SeqCst), 1);
    assert_eq!(memory.status.lock().unwrap().requested_mib, 512);
    assert!(gate.limit_calls.lock().unwrap().is_empty());

    // 5. Missing/invalid PID file and mismatched shim identity fail closed.
    let pid_path = inner.layout.pid_file_path();
    let original_pid = std::fs::read(&pid_path).unwrap();
    std::fs::write(&pid_path, "not-a-pid").unwrap();
    assert!(matches!(
        fixture.bx.resize(crate::ResizeOptions::default()).await,
        Err(BoxliteError::InvalidState(_))
    ));
    std::fs::remove_file(&pid_path).unwrap();
    assert!(matches!(
        crate::litebox::memory_resize::restore(manager, &inner.config, &inner.layout, vm, guest)
            .await,
        Err(BoxliteError::InvalidState(_))
    ));
    std::fs::write(&pid_path, original_pid).unwrap();

    let mut wrong_shim = manager.memory_resize(inner.id()).unwrap().unwrap();
    wrong_shim.shim.pid = wrong_shim.shim.pid.wrapping_add(1);
    manager.save_memory_resize(inner.id(), wrong_shim).unwrap();
    assert!(matches!(
        fixture.bx.resize(crate::ResizeOptions::default()).await,
        Err(BoxliteError::InvalidState(ref msg)) if msg.contains("missing memory baseline")
    ));
}

#[tokio::test]
async fn memory_resize_handles_unexpected_vmm_replies_and_converged_pending_target() {
    let memory = MemoryGate::new(false);
    let gate = GuestGate::with_memory(Some(memory.clone()));
    let fixture = fixture(gate.clone(), VmmKind::Native).await;
    let manager = &fixture.inner.runtime.box_manager;
    let container_id = fixture.inner.config.container.id.as_str().to_owned();

    // 1. Unexpected ControlReply on observe and publish_target.
    memory.wrong_get_reply.store(true, Ordering::SeqCst);
    assert!(matches!(
        fixture.bx.resize(crate::ResizeOptions::default()).await,
        Err(BoxliteError::Engine(ref msg)) if msg.contains("unexpected VMM memory status")
    ));

    memory.status.lock().unwrap().requested_mib = MAX_MEMORY;
    assert!(matches!(
        fixture.bx.resize(crate::ResizeOptions::default()).await,
        Err(BoxliteError::Engine(ref msg)) if msg.contains("invalid VMM memory target")
    ));
    memory.status.lock().unwrap().requested_mib = 0;

    memory.wrong_set_reply.store(true, Ordering::SeqCst);
    assert!(matches!(
        fixture
            .bx
            .resize(crate::ResizeOptions {
                memory_mib: Some(1024),
                ..Default::default()
            })
            .await,
        Err(BoxliteError::Engine(ref msg)) if msg.contains("unexpected VMM memory resize reply")
    ));

    // 2. When pending_mib != target_mib has already converged, apply completes it and moves on.
    let mut state = manager.memory_resize(fixture.inner.id()).unwrap().unwrap();
    state.pending_mib = Some(1024);
    manager
        .save_memory_resize(fixture.inner.id(), state)
        .unwrap();
    *memory.status.lock().unwrap() = vmm_socket::MemoryObservation {
        requested_mib: 512,
        plugged_mib: 512,
        mapped_mib: 512,
        retained_empty_mib: 0,
    };
    memory
        .managed_bytes
        .store(GUEST_BASELINE + (512 << 20), Ordering::SeqCst);
    let res = fixture
        .bx
        .resize(crate::ResizeOptions {
            memory_mib: Some(768),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(res.memory_mib, Some(768));
    assert_eq!(res.pending_memory_mib, None);
    let limit_calls = gate.limit_calls.lock().unwrap().clone();
    assert_eq!(
        limit_calls,
        vec![
            (container_id.clone(), 1024 << 20),
            (container_id, 768 << 20),
        ]
    );
}

#[tokio::test]
async fn memory_resize_updates_container_limit_on_grow_shrink_and_preserves_pending_on_failure() {
    let memory = MemoryGate::new(false);
    let gate = GuestGate::with_memory(Some(memory.clone()));
    let fixture = fixture(gate.clone(), VmmKind::Native).await;
    let manager = &fixture.inner.runtime.box_manager;
    let container_id = fixture.inner.config.container.id.as_str().to_owned();

    // Grow: SetContainerMemoryLimit fails once -> pending_mib stays set and completed_mib does not advance.
    gate.fail_limit_once.store(true, Ordering::SeqCst);
    let grow_err = fixture
        .bx
        .resize(crate::ResizeOptions {
            memory_mib: Some(1024),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert!(matches!(grow_err, BoxliteError::Engine(_)), "{grow_err:?}");
    let pending_state = manager.memory_resize(fixture.inner.id()).unwrap().unwrap();
    assert_eq!(pending_state.completed_mib, BOOT_MEMORY);
    assert_eq!(pending_state.pending_mib, Some(1024));
    assert_eq!(memory.set_calls.load(Ordering::SeqCst), 1);

    // Retrying the same target completes idempotently and updates cgroup limit without republishing to VMM.
    let grown = fixture
        .bx
        .resize(crate::ResizeOptions {
            memory_mib: Some(1024),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(grown.memory_mib, Some(1024));
    assert_eq!(grown.pending_memory_mib, None);
    assert_eq!(memory.set_calls.load(Ordering::SeqCst), 1);

    // Shrink also calls SetContainerMemoryLimit with the new target bytes.
    let shrunk = fixture
        .bx
        .resize(crate::ResizeOptions {
            memory_mib: Some(BOOT_MEMORY),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(shrunk.memory_mib, Some(BOOT_MEMORY));
    assert_eq!(shrunk.pending_memory_mib, None);

    let calls = gate.limit_calls.lock().unwrap().clone();
    assert_eq!(
        calls,
        vec![
            (container_id.clone(), 1024 << 20),
            (container_id.clone(), 1024 << 20),
            (container_id, u64::from(BOOT_MEMORY) << 20),
        ]
    );
}

#[tokio::test]
async fn memory_resize_rejects_boot_memory_at_or_above_default_ceiling_cap() {
    let memory = MemoryGate::new(false);
    let gate = GuestGate::with_memory(Some(memory));
    let fixture = fixture_with_memory_mib(gate, VmmKind::Native, Some(32 * 1024)).await;

    // Query succeeds without memory telemetry when hotplug window is 0.
    let query = fixture
        .bx
        .resize(crate::ResizeOptions::default())
        .await
        .unwrap();
    assert_eq!(query.disk_size_gb, 10);
    assert_eq!(query.memory_mib, Some(32768));
    let err = fixture
        .bx
        .resize(crate::ResizeOptions {
            memory_mib: Some(32 * 1024 + 128),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert!(
        matches!(&err, BoxliteError::InvalidState(msg) if msg.contains("32768")),
        "expected online limit conflict, got {err:?}"
    );
}

#[tokio::test]
async fn memory_resize_restore_zero_hotplug_window_allows_fresh_boot_and_blocks_persisted_target() {
    let memory = MemoryGate::new(false);
    let gate = GuestGate::with_memory(Some(memory.clone()));
    let fixture = fixture_with_memory_mib(gate, VmmKind::Native, Some(32 * 1024)).await;
    let inner = &fixture.inner;
    let manager = &inner.runtime.box_manager;
    let guest = &inner.live.get().unwrap().guest_session;
    let vm = &inner.live.get().unwrap().vm;

    // Clear persisted memory_resize record to simulate a fresh boot with no history.
    manager
        .db()
        .conn()
        .execute(
            "UPDATE box_state SET json = json_remove(json, '$.memory_resize') WHERE id = ?1",
            [inner.id().as_str()],
        )
        .unwrap();
    assert_eq!(
        crate::litebox::memory_resize::restore(manager, &inner.config, &inner.layout, vm, guest)
            .await
            .unwrap(),
        None
    );

    // A persisted target above boot_mib must block startup when hotplug headroom is 0.
    manager
        .save_memory_resize(
            inner.id(),
            crate::litebox::state::MemoryResizeState {
                shim: vm.checked_record().unwrap(),
                baseline_bytes: GUEST_BASELINE,
                completed_mib: 32 * 1024 + 128,
                pending_mib: None,
            },
        )
        .unwrap();
    let err =
        crate::litebox::memory_resize::restore(manager, &inner.config, &inner.layout, vm, guest)
            .await
            .unwrap_err();
    assert!(
        matches!(&err, BoxliteError::InvalidState(msg) if msg.contains("32896")),
        "expected InvalidState for persisted 32896 MiB target, got {err:?}"
    );
    assert_eq!(memory.set_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn memory_resize_v1_guest_degrades_on_first_boot_rejects_resize_and_blocks_restore() {
    let memory = MemoryGate::new(false);
    let gate = GuestGate::with_memory(Some(memory.clone()));
    gate.observation_version.store(1, Ordering::SeqCst);
    let fixture = fixture(gate, VmmKind::Native).await;
    let inner = &fixture.inner;
    let manager = &inner.runtime.box_manager;
    let guest = &inner.live.get().unwrap().guest_session;
    let vm = &inner.live.get().unwrap().vm;

    // 1. Fresh boot with no persisted target: restore() gracefully degrades to Ok(None).
    manager
        .db()
        .conn()
        .execute(
            "UPDATE box_state SET json = json_remove(json, '$.memory_resize') WHERE id = ?1",
            [inner.id().as_str()],
        )
        .unwrap();
    assert_eq!(
        crate::litebox::memory_resize::restore(manager, &inner.config, &inner.layout, vm, guest)
            .await
            .unwrap(),
        None
    );
    assert_eq!(memory.set_calls.load(Ordering::SeqCst), 0);

    // 2. Subsequent resize(Some(1024)) returns Unsupported without publishing to the VMM.
    let resize_err = fixture
        .bx
        .resize(crate::ResizeOptions {
            memory_mib: Some(1024),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert!(
        matches!(resize_err, BoxliteError::Unsupported(_)),
        "expected Unsupported for v1 guest resize, got {resize_err:?}"
    );
    assert_eq!(memory.set_calls.load(Ordering::SeqCst), 0);

    // 3. With a persisted completed_mib = 1024, restore() fails fast with Unsupported and no VMM calls.
    manager
        .save_memory_resize(
            inner.id(),
            crate::litebox::state::MemoryResizeState {
                shim: vm.checked_record().unwrap(),
                baseline_bytes: GUEST_BASELINE,
                completed_mib: 1024,
                pending_mib: None,
            },
        )
        .unwrap();
    let restore_err =
        crate::litebox::memory_resize::restore(manager, &inner.config, &inner.layout, vm, guest)
            .await
            .unwrap_err();
    assert!(
        matches!(restore_err, BoxliteError::Unsupported(_)),
        "expected Unsupported for v1 guest restore, got {restore_err:?}"
    );
    assert_eq!(memory.set_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn memory_resize_missing_baseline_times_out_when_guest_observation_hangs() {
    let memory = MemoryGate::new(false);
    let gate = GuestGate::with_memory(Some(memory));
    gate.hang_memory_observation.store(true, Ordering::SeqCst);
    let fixture = fixture(gate.clone(), VmmKind::Native).await;
    let inner = &fixture.inner;
    let manager = &inner.runtime.box_manager;

    // Remove persisted baseline so resize_memory() probes the guest under RESIZE_TIMEOUT.
    manager
        .db()
        .conn()
        .execute(
            "UPDATE box_state SET json = json_remove(json, '$.memory_resize') WHERE id = ?1",
            [inner.id().as_str()],
        )
        .unwrap();

    for options in [
        crate::ResizeOptions::default(),
        crate::ResizeOptions {
            memory_mib: Some(1024),
            ..Default::default()
        },
    ] {
        let bx = fixture.bx.clone();
        let task = tokio::spawn(async move { bx.resize(options).await });
        tokio::time::timeout(Duration::from_secs(5), gate.observation_entered.notified())
            .await
            .expect("guest memory observation should be reached");
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(61)).await;
        tokio::time::resume();
        let err = tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("resize task should terminate once timeout advances")
            .unwrap()
            .unwrap_err();
        assert!(
            matches!(&err, BoxliteError::Engine(msg) if msg.contains("timed out")),
            "expected Engine timeout error for {options:?}, got {err:?}"
        );
    }
}

#[tokio::test]
async fn memory_resize_reconnected_v1_guest_keeps_disk_query_and_rejects_memory_target() {
    let memory = MemoryGate::new(false);
    let gate = GuestGate::with_memory(Some(memory.clone()));
    gate.observation_version.store(1, Ordering::SeqCst);
    let fixture = fixture(gate, VmmKind::Native).await;

    // Live shim baseline exists, but guest reports v1: empty query degrades to disk-only.
    let query = fixture
        .bx
        .resize(crate::ResizeOptions::default())
        .await
        .unwrap();
    assert_eq!(query.disk_size_gb, 10);
    assert_eq!(query.memory_mib, None);
    assert_eq!(query.requested_memory_mib, None);
    assert_eq!(query.plugged_hotplug_memory_mib, None);
    assert_eq!(query.pending_memory_mib, None);

    // Explicit memory resize target still fails with Unsupported without touching the VMM.
    let err = fixture
        .bx
        .resize(crate::ResizeOptions {
            memory_mib: Some(1024),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert!(
        matches!(err, BoxliteError::Unsupported(_)),
        "expected Unsupported for v1 guest target resize, got {err:?}"
    );
    assert_eq!(memory.set_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn memory_resize_restore_rejects_persisted_target_above_default_ceiling_and_preserves_state()
{
    let memory = MemoryGate::new(false);
    let gate = GuestGate::with_memory(Some(memory.clone()));
    let fixture = fixture(gate, VmmKind::Native).await;
    let inner = &fixture.inner;
    let manager = &inner.runtime.box_manager;
    let guest = &inner.live.get().unwrap().guest_session;
    let vm = &inner.live.get().unwrap().vm;

    let persisted = crate::litebox::state::MemoryResizeState {
        shim: crate::util::PidRecord {
            pid: vm.checked_record().unwrap().pid.wrapping_add(1),
            start_time: Some(12345),
        },
        baseline_bytes: GUEST_BASELINE,
        completed_mib: 4224,
        pending_mib: Some(4352),
    };
    manager.save_memory_resize(inner.id(), persisted).unwrap();

    let err =
        crate::litebox::memory_resize::restore(manager, &inner.config, &inner.layout, vm, guest)
            .await
            .unwrap_err();
    assert!(
        matches!(&err, BoxliteError::InvalidState(msg) if msg.contains("4224") && msg.contains("4096")),
        "expected conflict for persisted 4224 MiB above 4096 MiB ceiling, got {err:?}"
    );
    assert_eq!(memory.set_calls.load(Ordering::SeqCst), 0);

    // Persisted history must remain intact and not be overwritten by the new shim.
    let after = manager.memory_resize(inner.id()).unwrap().unwrap();
    assert_eq!(after.shim, persisted.shim);
    assert_eq!(after.baseline_bytes, persisted.baseline_bytes);
    assert_eq!(after.completed_mib, persisted.completed_mib);
    assert_eq!(after.pending_mib, persisted.pending_mib);
}

#[tokio::test]
async fn memory_resize_adopt_restored_registers_grown_baseline_and_enables_resize() {
    let memory = MemoryGate::new(false);
    let gate = GuestGate::with_memory(Some(memory.clone()));
    let fixture = fixture(gate.clone(), VmmKind::Native).await;
    let inner = &fixture.inner;
    let manager = &inner.runtime.box_manager;
    let guest = &inner.live.get().unwrap().guest_session;
    let vm = &inner.live.get().unwrap().vm;
    let container_id = inner.config.container.id.as_str().to_owned();

    // Simulate a freshly imported Box B restored at 768 MiB (+256 MiB hotplug)
    // with no persisted memory_resize baseline row.
    manager
        .db()
        .conn()
        .execute(
            "UPDATE box_state SET json = json_remove(json, '$.memory_resize') WHERE id = ?1",
            [inner.id().as_str()],
        )
        .unwrap();
    *memory.status.lock().unwrap() = vmm_socket::MemoryObservation {
        requested_mib: 256,
        plugged_mib: 256,
        mapped_mib: 256,
        retained_empty_mib: 0,
    };
    memory
        .managed_bytes
        .store(GUEST_BASELINE + (256 << 20), Ordering::SeqCst);

    // Without adoption, online resize fails with missing baseline.
    let missing_err = fixture
        .bx
        .resize(crate::ResizeOptions::default())
        .await
        .unwrap_err();
    assert!(
        matches!(&missing_err, BoxliteError::InvalidState(msg) if msg.contains("missing memory baseline")),
        "expected missing baseline error before adoption, got {missing_err:?}"
    );

    // Fresh-boot restore still rejects a non-empty hotplug window.
    let fresh_err =
        crate::litebox::memory_resize::restore(manager, &inner.config, &inner.layout, vm, guest)
            .await
            .unwrap_err();
    assert!(
        matches!(&fresh_err, BoxliteError::Engine(msg) if msg.contains("not empty on fresh boot")),
        "expected fresh-boot rejection, got {fresh_err:?}"
    );

    // Checkpoint adoption records the live shim identity, completed_mib, and reconstructed baseline.
    let adopted = crate::litebox::memory_resize::adopt_restored(
        manager,
        &inner.config,
        &inner.layout,
        vm,
        guest,
    )
    .await
    .unwrap();
    assert_eq!(adopted, Some(768));
    assert_eq!(memory.set_calls.load(Ordering::SeqCst), 0);

    let saved = manager.memory_resize(inner.id()).unwrap().unwrap();
    assert_eq!(saved.shim, vm.checked_record().unwrap());
    assert_eq!(saved.completed_mib, 768);
    assert_eq!(saved.baseline_bytes, GUEST_BASELINE);
    assert_eq!(saved.pending_mib, None);

    // Subsequent grow and shrink on Box B converge cleanly and update cgroup memory.max.
    let grown = fixture
        .bx
        .resize(crate::ResizeOptions {
            memory_mib: Some(896),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(grown.memory_mib, Some(896));
    assert_eq!(grown.requested_memory_mib, Some(896));
    assert_eq!(grown.plugged_hotplug_memory_mib, Some(384));
    assert_eq!(grown.pending_memory_mib, None);

    let shrunk = fixture
        .bx
        .resize(crate::ResizeOptions {
            memory_mib: Some(BOOT_MEMORY),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(shrunk.memory_mib, Some(BOOT_MEMORY));
    assert_eq!(shrunk.plugged_hotplug_memory_mib, Some(0));
    assert_eq!(
        *gate.limit_calls.lock().unwrap(),
        vec![
            (container_id.clone(), 896 << 20),
            (container_id, u64::from(BOOT_MEMORY) << 20),
        ]
    );
}

#[tokio::test]
async fn memory_resize_adopt_restored_skips_unsupported_and_zero_hotplug_window() {
    // 1. Unsupported guest kernel degrades cleanly to Ok(None) without saving state.
    let memory = MemoryGate::new(false);
    let gate = GuestGate::with_memory(Some(memory.clone()));
    gate.legacy_memory_rpc.store(true, Ordering::SeqCst);
    let fixture = fixture(gate, VmmKind::Native).await;
    let inner = &fixture.inner;
    let manager = &inner.runtime.box_manager;
    let guest = &inner.live.get().unwrap().guest_session;
    let vm = &inner.live.get().unwrap().vm;
    manager
        .db()
        .conn()
        .execute(
            "UPDATE box_state SET json = json_remove(json, '$.memory_resize') WHERE id = ?1",
            [inner.id().as_str()],
        )
        .unwrap();

    let res = crate::litebox::memory_resize::adopt_restored(
        manager,
        &inner.config,
        &inner.layout,
        vm,
        guest,
    )
    .await
    .unwrap();
    assert_eq!(res, None);
    assert!(manager.memory_resize(inner.id()).unwrap().is_none());
    assert_eq!(memory.set_calls.load(Ordering::SeqCst), 0);

    // 2. Boot RAM at the ceiling cap (zero hotplug headroom) skips cleanly.
    let memory_cap = MemoryGate::new(false);
    let cap_fixture = fixture_with_memory_mib(
        GuestGate::with_memory(Some(memory_cap)),
        VmmKind::Native,
        Some(32 * 1024),
    )
    .await;
    let cap_inner = &cap_fixture.inner;
    let cap_manager = &cap_inner.runtime.box_manager;
    let cap_guest = &cap_inner.live.get().unwrap().guest_session;
    let cap_vm = &cap_inner.live.get().unwrap().vm;
    cap_manager
        .db()
        .conn()
        .execute(
            "UPDATE box_state SET json = json_remove(json, '$.memory_resize') WHERE id = ?1",
            [cap_inner.id().as_str()],
        )
        .unwrap();

    let cap_res = crate::litebox::memory_resize::adopt_restored(
        cap_manager,
        &cap_inner.config,
        &cap_inner.layout,
        cap_vm,
        cap_guest,
    )
    .await
    .unwrap();
    assert_eq!(cap_res, None);
    assert!(cap_manager.memory_resize(cap_inner.id()).unwrap().is_none());
}

#[tokio::test]
async fn memory_resize_adopt_restored_rejects_unconverged_and_underflow_states() {
    let memory = MemoryGate::new(false);
    let gate = GuestGate::with_memory(Some(memory.clone()));
    let fixture = fixture(gate, VmmKind::Native).await;
    let inner = &fixture.inner;
    let manager = &inner.runtime.box_manager;
    let guest = &inner.live.get().unwrap().guest_session;
    let vm = &inner.live.get().unwrap().vm;
    let clear = || {
        manager
            .db()
            .conn()
            .execute(
                "UPDATE box_state SET json = json_remove(json, '$.memory_resize') WHERE id = ?1",
                [inner.id().as_str()],
            )
            .unwrap();
    };

    // 1. plugged_mib != requested_mib
    clear();
    *memory.status.lock().unwrap() = vmm_socket::MemoryObservation {
        requested_mib: 256,
        plugged_mib: 128,
        mapped_mib: 256,
        retained_empty_mib: 0,
    };
    memory
        .managed_bytes
        .store(GUEST_BASELINE + (256 << 20), Ordering::SeqCst);
    let err = crate::litebox::memory_resize::adopt_restored(
        manager,
        &inner.config,
        &inner.layout,
        vm,
        guest,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(&err, BoxliteError::Engine(msg) if msg.contains("not converged")),
        "expected unconverged error, got {err:?}"
    );
    assert!(manager.memory_resize(inner.id()).unwrap().is_none());

    // 2. retained_empty_mib > 0
    clear();
    *memory.status.lock().unwrap() = vmm_socket::MemoryObservation {
        requested_mib: 256,
        plugged_mib: 256,
        mapped_mib: 384,
        retained_empty_mib: 128,
    };
    let err = crate::litebox::memory_resize::adopt_restored(
        manager,
        &inner.config,
        &inner.layout,
        vm,
        guest,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(&err, BoxliteError::Engine(msg) if msg.contains("retained empty 128")),
        "expected retained empty error, got {err:?}"
    );
    assert!(manager.memory_resize(inner.id()).unwrap().is_none());

    // 3. Misaligned requested_mib
    clear();
    *memory.status.lock().unwrap() = vmm_socket::MemoryObservation {
        requested_mib: 64,
        plugged_mib: 64,
        mapped_mib: 64,
        retained_empty_mib: 0,
    };
    let err = crate::litebox::memory_resize::adopt_restored(
        manager,
        &inner.config,
        &inner.layout,
        vm,
        guest,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err, BoxliteError::InvalidArgument(_)),
        "expected InvalidArgument for misaligned target, got {err:?}"
    );
    assert!(manager.memory_resize(inner.id()).unwrap().is_none());

    // 4. Checked subtraction prevents underflow when guest_managed_bytes < added_bytes.
    clear();
    *memory.status.lock().unwrap() = vmm_socket::MemoryObservation {
        requested_mib: 256,
        plugged_mib: 256,
        mapped_mib: 256,
        retained_empty_mib: 0,
    };
    memory.managed_bytes.store(128 << 20, Ordering::SeqCst);
    let err = crate::litebox::memory_resize::adopt_restored(
        manager,
        &inner.config,
        &inner.layout,
        vm,
        guest,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(&err, BoxliteError::Engine(msg) if msg.contains("smaller than plugged hotplug memory")),
        "expected underflow guard error, got {err:?}"
    );
    assert!(manager.memory_resize(inner.id()).unwrap().is_none());
}

#[tokio::test]
async fn memory_resize_checkpoint_ready_rejects_pending_after_container_limit_failure() {
    let memory = MemoryGate::new(false);
    let gate = GuestGate::with_memory(Some(memory));
    let fixture = fixture(gate.clone(), VmmKind::Native).await;
    let inner = &fixture.inner;
    let manager = &inner.runtime.box_manager;
    let vm = &inner.live.get().unwrap().vm;

    gate.fail_limit_once.store(true, Ordering::SeqCst);
    let resize_err = fixture
        .bx
        .resize(crate::ResizeOptions {
            memory_mib: Some(1024),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert!(
        matches!(resize_err, BoxliteError::Engine(_)),
        "{resize_err:?}"
    );
    let pending_state = manager.memory_resize(inner.id()).unwrap().unwrap();
    assert_eq!(pending_state.completed_mib, BOOT_MEMORY);
    assert_eq!(pending_state.pending_mib, Some(1024));

    let err = crate::litebox::memory_resize::ensure_checkpoint_ready(manager, &inner.config, vm)
        .await
        .unwrap_err();
    assert!(
        matches!(&err, BoxliteError::InvalidState(msg) if msg.contains("1024") && msg.contains("pending")),
        "expected InvalidState for pending resize, got {err:?}"
    );
}

#[tokio::test]
async fn memory_resize_checkpoint_ready_rejects_unconverged_and_invalid_vmm_states() {
    let memory = MemoryGate::new(false);
    let gate = GuestGate::with_memory(Some(memory.clone()));
    let fixture = fixture(gate, VmmKind::Native).await;
    let inner = &fixture.inner;
    let manager = &inner.runtime.box_manager;
    let vm = &inner.live.get().unwrap().vm;

    // 1. plugged_mib != requested_mib
    *memory.status.lock().unwrap() = vmm_socket::MemoryObservation {
        requested_mib: 256,
        plugged_mib: 128,
        mapped_mib: 256,
        retained_empty_mib: 0,
    };
    let err = crate::litebox::memory_resize::ensure_checkpoint_ready(manager, &inner.config, vm)
        .await
        .unwrap_err();
    assert!(
        matches!(&err, BoxliteError::InvalidState(msg) if msg.contains("not converged")),
        "expected InvalidState for plugged mismatch, got {err:?}"
    );

    // 2. retained_empty_mib > 0
    *memory.status.lock().unwrap() = vmm_socket::MemoryObservation {
        requested_mib: 256,
        plugged_mib: 256,
        mapped_mib: 384,
        retained_empty_mib: 128,
    };
    let err = crate::litebox::memory_resize::ensure_checkpoint_ready(manager, &inner.config, vm)
        .await
        .unwrap_err();
    assert!(
        matches!(&err, BoxliteError::InvalidState(msg) if msg.contains("retained empty 128")),
        "expected InvalidState for retained empty slots, got {err:?}"
    );

    // 3. Misaligned requested_mib
    *memory.status.lock().unwrap() = vmm_socket::MemoryObservation {
        requested_mib: 64,
        plugged_mib: 64,
        mapped_mib: 64,
        retained_empty_mib: 0,
    };
    let err = crate::litebox::memory_resize::ensure_checkpoint_ready(manager, &inner.config, vm)
        .await
        .unwrap_err();
    assert!(
        matches!(&err, BoxliteError::InvalidState(msg) if msg.contains("invalid VMM hotplug memory target")),
        "expected InvalidState for misaligned target, got {err:?}"
    );

    // 4. requested_mib exceeds ceiling
    let over_ceiling = MAX_MEMORY - BOOT_MEMORY + 128;
    *memory.status.lock().unwrap() = vmm_socket::MemoryObservation {
        requested_mib: over_ceiling,
        plugged_mib: over_ceiling,
        mapped_mib: over_ceiling,
        retained_empty_mib: 0,
    };
    let err = crate::litebox::memory_resize::ensure_checkpoint_ready(manager, &inner.config, vm)
        .await
        .unwrap_err();
    assert!(
        matches!(&err, BoxliteError::InvalidState(msg) if msg.contains("invalid VMM hotplug memory target")),
        "expected InvalidState for target above ceiling, got {err:?}"
    );
}

#[tokio::test]
async fn memory_resize_checkpoint_ready_allows_converged_unsupported_and_zero_hotplug_window() {
    // 1. Clean converged hotplug state is allowed.
    let memory = MemoryGate::new(false);
    let gate = GuestGate::with_memory(Some(memory.clone()));
    let fixture = fixture(gate, VmmKind::Native).await;
    let inner = &fixture.inner;
    let manager = &inner.runtime.box_manager;
    let vm = &inner.live.get().unwrap().vm;
    *memory.status.lock().unwrap() = vmm_socket::MemoryObservation {
        requested_mib: 256,
        plugged_mib: 256,
        mapped_mib: 256,
        retained_empty_mib: 0,
    };
    crate::litebox::memory_resize::ensure_checkpoint_ready(manager, &inner.config, vm)
        .await
        .unwrap();

    // 2. VMM returning Unsupported is allowed.
    let unsupported_fixture = self::fixture(GuestGate::new(), VmmKind::Native).await;
    let unsupported_inner = &unsupported_fixture.inner;
    crate::litebox::memory_resize::ensure_checkpoint_ready(
        &unsupported_inner.runtime.box_manager,
        &unsupported_inner.config,
        &unsupported_inner.live.get().unwrap().vm,
    )
    .await
    .unwrap();

    // 3. Zero hotplug window skips VMM status query and is allowed.
    let memory_cap = MemoryGate::new(false);
    *memory_cap.status.lock().unwrap() = vmm_socket::MemoryObservation {
        requested_mib: 256,
        plugged_mib: 0,
        mapped_mib: 256,
        retained_empty_mib: 128,
    };
    let cap_fixture = fixture_with_memory_mib(
        GuestGate::with_memory(Some(memory_cap)),
        VmmKind::Native,
        Some(32 * 1024),
    )
    .await;
    let cap_inner = &cap_fixture.inner;
    crate::litebox::memory_resize::ensure_checkpoint_ready(
        &cap_inner.runtime.box_manager,
        &cap_inner.config,
        &cap_inner.live.get().unwrap().vm,
    )
    .await
    .unwrap();

    // 4. Non-Native engine is allowed.
    let krun_fixture = self::fixture(GuestGate::new(), VmmKind::Libkrun).await;
    let krun_inner = &krun_fixture.inner;
    crate::litebox::memory_resize::ensure_checkpoint_ready(
        &krun_inner.runtime.box_manager,
        &krun_inner.config,
        &krun_inner.live.get().unwrap().vm,
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn memory_resize_checkpoint_ready_guards_unsupported_and_wouldblock_errors() {
    let memory = MemoryGate::new(false);
    let gate = GuestGate::with_memory(Some(memory.clone()));
    let fixture = fixture(gate, VmmKind::Native).await;
    let inner = &fixture.inner;
    let manager = &inner.runtime.box_manager;
    let vm = &inner.live.get().unwrap().vm;
    let shim = manager.memory_resize(inner.id()).unwrap().unwrap().shim;

    // 1. Unsupported with no persisted resize (completed_mib == boot_mib) is allowed.
    *memory.get_error.lock().unwrap() =
        Some(ControlError::Unsupported("virtio-mem is inactive".into()));
    manager
        .save_memory_resize(
            inner.id(),
            crate::litebox::state::MemoryResizeState {
                shim,
                completed_mib: BOOT_MEMORY,
                baseline_bytes: GUEST_BASELINE,
                pending_mib: None,
            },
        )
        .unwrap();
    crate::litebox::memory_resize::ensure_checkpoint_ready(manager, &inner.config, vm)
        .await
        .unwrap();

    // 2. Unsupported with persisted resize (completed_mib != boot_mib) is rejected.
    manager
        .save_memory_resize(
            inner.id(),
            crate::litebox::state::MemoryResizeState {
                shim,
                completed_mib: BOOT_MEMORY + 256,
                baseline_bytes: GUEST_BASELINE,
                pending_mib: None,
            },
        )
        .unwrap();
    let err = crate::litebox::memory_resize::ensure_checkpoint_ready(manager, &inner.config, vm)
        .await
        .unwrap_err();
    assert!(
        matches!(&err, BoxliteError::InvalidState(msg) if msg.contains("persisted memory target")),
        "expected InvalidState for persisted resize with unsupported VMM, got {err:?}"
    );

    // 3. Paused and queue-full errors remain failures even without a persisted resize.
    manager
        .save_memory_resize(
            inner.id(),
            crate::litebox::state::MemoryResizeState {
                shim,
                completed_mib: BOOT_MEMORY,
                baseline_bytes: GUEST_BASELINE,
                pending_mib: None,
            },
        )
        .unwrap();
    for message in ["virtio-mem is paused", "the memory control queue is full"] {
        *memory.get_error.lock().unwrap() = Some(ControlError::Failed(message.into()));
        let err =
            crate::litebox::memory_resize::ensure_checkpoint_ready(manager, &inner.config, vm)
                .await
                .unwrap_err();
        assert!(
            matches!(&err, BoxliteError::Engine(msg) if msg.contains(message)),
            "expected Engine error preserving {message:?}, got {err:?}"
        );
    }
}

fn clear_memory_resize(fixture: &Fixture) {
    fixture
        .inner
        .runtime
        .box_manager
        .db()
        .conn()
        .execute(
            "UPDATE box_state SET json = json_remove(json, '$.memory_resize') WHERE id = ?1",
            [fixture.inner.id().as_str()],
        )
        .unwrap();
}

#[tokio::test]
async fn memory_resize_lazy_baseline_query_captures_once_and_reuses_db_state() {
    let memory = MemoryGate::new(false);
    let gate = GuestGate::with_memory(Some(memory.clone()));
    let fixture = fixture(gate.clone(), VmmKind::Native).await;
    let inner = &fixture.inner;
    let manager = &inner.runtime.box_manager;
    let vm = &inner.live.get().unwrap().vm;

    clear_memory_resize(&fixture);
    assert!(manager.memory_resize(inner.id()).unwrap().is_none());
    gate.memory_observation_calls.store(0, Ordering::SeqCst);
    gate.memory_observation_qualify.lock().unwrap().clear();

    let first = fixture
        .bx
        .resize(crate::ResizeOptions::default())
        .await
        .unwrap();
    assert_eq!(first.memory_mib, Some(BOOT_MEMORY));
    assert_eq!(first.requested_memory_mib, Some(BOOT_MEMORY));
    assert_eq!(first.plugged_hotplug_memory_mib, Some(0));
    assert_eq!(first.pending_memory_mib, None);
    assert_eq!(gate.memory_observation_calls.load(Ordering::SeqCst), 1);
    assert_eq!(*gate.memory_observation_qualify.lock().unwrap(), vec![true]);
    assert_eq!(memory.set_calls.load(Ordering::SeqCst), 0);

    let saved = manager.memory_resize(inner.id()).unwrap().unwrap();
    assert_eq!(saved.shim, vm.checked_record().unwrap());
    assert_eq!(saved.completed_mib, BOOT_MEMORY);
    assert_eq!(saved.baseline_bytes, GUEST_BASELINE);
    assert_eq!(saved.pending_mib, None);

    let second = fixture
        .bx
        .resize(crate::ResizeOptions::default())
        .await
        .unwrap();
    assert_eq!(second, first);
    assert_eq!(gate.memory_observation_calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        *gate.memory_observation_qualify.lock().unwrap(),
        vec![true, false]
    );
}

#[tokio::test]
async fn memory_resize_lazy_baseline_first_grow_and_boot_target_converge() {
    // 1. First resize(Some(1024)) without prior query captures baseline, grows, and updates cgroup.
    let memory = MemoryGate::new(false);
    let gate = GuestGate::with_memory(Some(memory.clone()));
    let fixture = fixture(gate.clone(), VmmKind::Native).await;
    let inner = &fixture.inner;
    let manager = &inner.runtime.box_manager;
    let vm = &inner.live.get().unwrap().vm;
    let container_id = inner.config.container.id.as_str().to_owned();

    clear_memory_resize(&fixture);
    let grown = fixture
        .bx
        .resize(crate::ResizeOptions {
            memory_mib: Some(1024),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(grown.memory_mib, Some(1024));
    assert_eq!(grown.requested_memory_mib, Some(1024));
    assert_eq!(grown.plugged_hotplug_memory_mib, Some(512));
    assert_eq!(grown.pending_memory_mib, None);
    assert_eq!(memory.set_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        *gate.limit_calls.lock().unwrap(),
        vec![(container_id, 1024 << 20)]
    );
    let saved = manager.memory_resize(inner.id()).unwrap().unwrap();
    assert_eq!(saved.shim, vm.checked_record().unwrap());
    assert_eq!(saved.completed_mib, 1024);
    assert_eq!(saved.baseline_bytes, GUEST_BASELINE);
    assert_eq!(saved.pending_mib, None);

    // 2. First resize(Some(BOOT_MEMORY)) converges without publishing to the VMM.
    let boot_memory = MemoryGate::new(false);
    let boot_gate = GuestGate::with_memory(Some(boot_memory.clone()));
    let boot_fixture = self::fixture(boot_gate.clone(), VmmKind::Native).await;
    let boot_inner = &boot_fixture.inner;
    let boot_manager = &boot_inner.runtime.box_manager;
    let boot_container_id = boot_inner.config.container.id.as_str().to_owned();

    clear_memory_resize(&boot_fixture);
    let same = boot_fixture
        .bx
        .resize(crate::ResizeOptions {
            memory_mib: Some(BOOT_MEMORY),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(same.memory_mib, Some(BOOT_MEMORY));
    assert_eq!(same.requested_memory_mib, Some(BOOT_MEMORY));
    assert_eq!(same.plugged_hotplug_memory_mib, Some(0));
    assert_eq!(same.pending_memory_mib, None);
    assert_eq!(boot_memory.set_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        *boot_gate.limit_calls.lock().unwrap(),
        vec![(boot_container_id, u64::from(BOOT_MEMORY) << 20)]
    );
    let boot_saved = boot_manager
        .memory_resize(boot_inner.id())
        .unwrap()
        .unwrap();
    assert_eq!(boot_saved.completed_mib, BOOT_MEMORY);
    assert_eq!(boot_saved.baseline_bytes, GUEST_BASELINE);
    assert_eq!(boot_saved.pending_mib, None);
}

#[tokio::test]
async fn memory_resize_lazy_baseline_rejects_unconverged_vmm_without_saving() {
    let memory = MemoryGate::new(false);
    let gate = GuestGate::with_memory(Some(memory.clone()));
    let fixture = fixture(gate, VmmKind::Native).await;
    let inner = &fixture.inner;
    let manager = &inner.runtime.box_manager;

    for status in [
        vmm_socket::MemoryObservation {
            requested_mib: 0,
            plugged_mib: 128,
            mapped_mib: 128,
            retained_empty_mib: 0,
        },
        vmm_socket::MemoryObservation {
            requested_mib: 0,
            plugged_mib: 0,
            mapped_mib: 128,
            retained_empty_mib: 128,
        },
    ] {
        clear_memory_resize(&fixture);
        *memory.status.lock().unwrap() = status;
        for options in [
            crate::ResizeOptions::default(),
            crate::ResizeOptions {
                memory_mib: Some(1024),
                ..Default::default()
            },
        ] {
            let err = fixture.bx.resize(options).await.unwrap_err();
            assert!(
                matches!(&err, BoxliteError::InvalidState(msg) if msg.contains("missing memory baseline")),
                "expected InvalidState for status {status:?} and {options:?}, got {err:?}"
            );
            assert!(manager.memory_resize(inner.id()).unwrap().is_none());
            assert_eq!(memory.set_calls.load(Ordering::SeqCst), 0);
        }
    }
}

#[tokio::test]
async fn memory_resize_lazy_baseline_handles_unsupported_guest_and_vmm_without_saving() {
    // 1. Guest returns Unsupported: empty query degrades to Ok without saving; target fails.
    let guest_memory = MemoryGate::new(false);
    let guest_gate = GuestGate::with_memory(Some(guest_memory.clone()));
    guest_gate.legacy_memory_rpc.store(true, Ordering::SeqCst);
    let guest_fixture = fixture(guest_gate, VmmKind::Native).await;
    let guest_inner = &guest_fixture.inner;
    let guest_manager = &guest_inner.runtime.box_manager;

    clear_memory_resize(&guest_fixture);
    let query = guest_fixture
        .bx
        .resize(crate::ResizeOptions::default())
        .await
        .unwrap();
    assert_eq!(query.memory_mib, None);
    assert!(
        guest_manager
            .memory_resize(guest_inner.id())
            .unwrap()
            .is_none()
    );
    let err = guest_fixture
        .bx
        .resize(crate::ResizeOptions {
            memory_mib: Some(1024),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert!(matches!(err, BoxliteError::Unsupported(_)));
    assert!(
        guest_manager
            .memory_resize(guest_inner.id())
            .unwrap()
            .is_none()
    );
    assert_eq!(guest_memory.set_calls.load(Ordering::SeqCst), 0);

    // 2. Guest succeeds (v2) but VMM returns Unsupported: same degradation and no DB write.
    let vmm_memory = MemoryGate::new(false);
    *vmm_memory.get_error.lock().unwrap() =
        Some(ControlError::Unsupported("virtio-mem disabled".into()));
    let vmm_gate = GuestGate::with_memory(Some(vmm_memory.clone()));
    let vmm_fixture = fixture(vmm_gate, VmmKind::Native).await;
    let vmm_inner = &vmm_fixture.inner;
    let vmm_manager = &vmm_inner.runtime.box_manager;

    clear_memory_resize(&vmm_fixture);
    let query = vmm_fixture
        .bx
        .resize(crate::ResizeOptions::default())
        .await
        .unwrap();
    assert_eq!(query.memory_mib, None);
    assert!(vmm_manager.memory_resize(vmm_inner.id()).unwrap().is_none());
    let err = vmm_fixture
        .bx
        .resize(crate::ResizeOptions {
            memory_mib: Some(1024),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert!(matches!(err, BoxliteError::Unsupported(_)));
    assert!(vmm_manager.memory_resize(vmm_inner.id()).unwrap().is_none());
    assert_eq!(vmm_memory.set_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn memory_resize_checkpoint_ready_rejects_unconverged_when_baseline_missing() {
    let memory = MemoryGate::new(false);
    let gate = GuestGate::with_memory(Some(memory.clone()));
    let fixture = fixture(gate, VmmKind::Native).await;
    let inner = &fixture.inner;
    let manager = &inner.runtime.box_manager;
    let vm = &inner.live.get().unwrap().vm;

    clear_memory_resize(&fixture);
    *memory.status.lock().unwrap() = vmm_socket::MemoryObservation {
        requested_mib: 256,
        plugged_mib: 128,
        mapped_mib: 256,
        retained_empty_mib: 0,
    };
    let err = crate::litebox::memory_resize::ensure_checkpoint_ready(manager, &inner.config, vm)
        .await
        .unwrap_err();
    assert!(
        matches!(&err, BoxliteError::InvalidState(msg) if msg.contains("not converged")),
        "expected InvalidState for unconverged VMM with missing baseline, got {err:?}"
    );

    *memory.status.lock().unwrap() = vmm_socket::MemoryObservation {
        requested_mib: 0,
        plugged_mib: 0,
        mapped_mib: 0,
        retained_empty_mib: 0,
    };
    crate::litebox::memory_resize::ensure_checkpoint_ready(manager, &inner.config, vm)
        .await
        .unwrap();
}
