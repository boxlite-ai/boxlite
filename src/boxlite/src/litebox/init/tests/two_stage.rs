use super::super::BoxBuilder;
use super::*;
use crate::disk::{Disk, DiskFormat};
use crate::images::ContainerImageConfig;
use crate::litebox::config::{BoxConfig, ContainerRuntimeConfig};
use crate::net::{
    Forward, NetworkBackend, NetworkBackendSpec, OutboundReplaceOutcome, OutboundReplacement,
    OutboundRevision, TransportProtocol,
};
use crate::portal::GuestSession;
use crate::portal::interfaces::ContainerRootfsInitConfig;
use crate::runtime::id::BoxIDMint;
use crate::runtime::layout::{BoxFilesystemLayout, FsLayoutConfig};
use crate::runtime::options::{
    BoxOptions, BoxliteOptions, NetworkMode, NetworkSpec, OutboundNetworkConfig, PortProtocol,
    PortSpec, RootfsSpec, Secret,
};
use crate::runtime::rt_impl::RuntimeImpl;
use crate::runtime::types::{BoxState, ContainerID};
use crate::util::{PidFileWriter, PidRecord, ShimPidRecord};
use crate::vmm::VmmKind;
use crate::vmm::controller::{VmmHandler, VmmMetrics};
use crate::volumes::GuestVolumeManager;
use async_trait::async_trait;
use boxlite_shared::{BoxTransport, ContainerInitRequest, GuestBootstrapRequest};
use chrono::Utc;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

#[derive(Clone)]
struct MockHandlerState {
    stop_calls: Arc<AtomicUsize>,
    running: Arc<AtomicBool>,
    fail_stop: bool,
}

struct MockVmmHandler {
    state: MockHandlerState,
    pid: u32,
}

impl MockVmmHandler {
    fn new(fail_stop: bool) -> (Self, MockHandlerState) {
        let state = MockHandlerState {
            stop_calls: Arc::new(AtomicUsize::new(0)),
            running: Arc::new(AtomicBool::new(true)),
            fail_stop,
        };
        (
            Self {
                state: state.clone(),
                pid: 4242,
            },
            state,
        )
    }
}

impl VmmHandler for MockVmmHandler {
    fn stop(&mut self) -> BoxliteResult<()> {
        self.state.stop_calls.fetch_add(1, Ordering::SeqCst);
        if self.state.fail_stop {
            return Err(BoxliteError::Internal("mock stop failure".into()));
        }
        self.state.running.store(false, Ordering::SeqCst);
        Ok(())
    }

    fn metrics(&self) -> BoxliteResult<VmmMetrics> {
        Ok(VmmMetrics::default())
    }

    fn is_running(&self) -> bool {
        self.state.running.load(Ordering::SeqCst)
    }

    fn pid(&self) -> u32 {
        self.pid
    }
}

#[derive(Clone, Debug)]
enum MockCasBehavior {
    Applied,
    PreconditionFailed,
    Error(&'static str),
}

#[derive(Clone, Debug)]
struct MockNetworkState {
    cas_behavior: MockCasBehavior,
    fail_expose: bool,
    replacements: Arc<StdMutex<Vec<OutboundReplacement>>>,
    set_outbound_calls: Arc<AtomicUsize>,
    expose_calls: Arc<AtomicUsize>,
}

#[derive(Debug)]
struct MockNetworkBackend {
    state: MockNetworkState,
}

impl MockNetworkBackend {
    fn new(cas_behavior: MockCasBehavior, fail_expose: bool) -> (Self, MockNetworkState) {
        let state = MockNetworkState {
            cas_behavior,
            fail_expose,
            replacements: Arc::new(StdMutex::new(Vec::new())),
            set_outbound_calls: Arc::new(AtomicUsize::new(0)),
            expose_calls: Arc::new(AtomicUsize::new(0)),
        };
        (
            Self {
                state: state.clone(),
            },
            state,
        )
    }
}

#[async_trait]
impl NetworkBackend for MockNetworkBackend {
    async fn replace_outbound_snapshot(
        &self,
        replacement: &OutboundReplacement,
    ) -> BoxliteResult<OutboundReplaceOutcome> {
        self.state
            .replacements
            .lock()
            .unwrap()
            .push(replacement.clone());
        match self.state.cas_behavior {
            MockCasBehavior::Applied => Ok(OutboundReplaceOutcome::Applied),
            MockCasBehavior::PreconditionFailed => Ok(OutboundReplaceOutcome::PreconditionFailed),
            MockCasBehavior::Error(msg) => Err(BoxliteError::Network(msg.into())),
        }
    }

    async fn set_outbound(&self, _config: &OutboundNetworkConfig) -> BoxliteResult<()> {
        self.state.set_outbound_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn expose(
        &self,
        local: &str,
        remote: &str,
        protocol: TransportProtocol,
    ) -> BoxliteResult<Forward> {
        self.state.expose_calls.fetch_add(1, Ordering::SeqCst);
        if self.state.fail_expose {
            return Err(BoxliteError::Network("mock expose failed".into()));
        }
        Ok(Forward {
            local: local.to_string(),
            remote: remote.to_string(),
            protocol: match protocol {
                TransportProtocol::Tcp => "tcp".to_string(),
                TransportProtocol::Udp => "udp".to_string(),
                TransportProtocol::Unix => "unix".to_string(),
                TransportProtocol::Npipe => "npipe".to_string(),
            },
        })
    }

    fn name(&self) -> &'static str {
        "mock-network"
    }

    fn spec(&self) -> NetworkBackendSpec {
        NetworkBackendSpec {
            socket_path: PathBuf::from("/tmp/mock-net.sock"),
            allow_net: Vec::new(),
            secrets: Vec::new(),
            ca_cert_pem: None,
            ca_key_pem: None,
            outbound_disabled: true,
            rate_limit: Default::default(),
        }
    }
}

#[derive(Clone)]
struct MockGuestService {
    bootstrap_status: tonic::Code,
    bootstrap_calls: Arc<AtomicUsize>,
    captured_container_init: Arc<StdMutex<Option<ContainerInitRequest>>>,
}

impl MockGuestService {
    fn new(bootstrap_status: tonic::Code) -> Self {
        Self {
            bootstrap_status,
            bootstrap_calls: Arc::new(AtomicUsize::new(0)),
            captured_container_init: Arc::new(StdMutex::new(None)),
        }
    }
}

#[tonic::async_trait]
impl boxlite_shared::Guest for MockGuestService {
    async fn bootstrap(
        &self,
        request: tonic::Request<GuestBootstrapRequest>,
    ) -> Result<tonic::Response<boxlite_shared::GuestBootstrapResponse>, tonic::Status> {
        self.bootstrap_calls.fetch_add(1, Ordering::SeqCst);
        if self.bootstrap_status != tonic::Code::Ok {
            return Err(tonic::Status::new(
                self.bootstrap_status,
                "mock guest init failure",
            ));
        }
        let req = request.into_inner();
        let container_init = req.container_init.unwrap();
        let container_id = container_init.container_id.clone();
        *self.captured_container_init.lock().unwrap() = Some(container_init);
        Ok(tonic::Response::new(
            boxlite_shared::GuestBootstrapResponse {
                guest_version: "0.15.0".to_string(),
                safe_volume_sub_path: true,
                container_init: Some(boxlite_shared::ContainerInitResponse {
                    result: Some(boxlite_shared::container_init_response::Result::Success(
                        boxlite_shared::ContainerInitSuccess { container_id },
                    )),
                }),
                started: req.auto_start,
                error: String::new(),
            },
        ))
    }

    async fn init(
        &self,
        _: tonic::Request<boxlite_shared::GuestInitRequest>,
    ) -> Result<tonic::Response<boxlite_shared::GuestInitResponse>, tonic::Status> {
        Err(tonic::Status::unimplemented("bootstrap is supported"))
    }

    async fn ping(
        &self,
        _: tonic::Request<boxlite_shared::PingRequest>,
    ) -> Result<tonic::Response<boxlite_shared::PingResponse>, tonic::Status> {
        Ok(tonic::Response::new(boxlite_shared::PingResponse {
            version: "0.15.0".to_string(),
            safe_managed_volume_sub_path: true,
            records_boot_mounts: true,
        }))
    }

    async fn sync_clock(
        &self,
        _: tonic::Request<boxlite_shared::SyncClockRequest>,
    ) -> Result<tonic::Response<boxlite_shared::SyncClockResponse>, tonic::Status> {
        Err(tonic::Status::unimplemented("unused"))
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
        Ok(tonic::Response::new(boxlite_shared::QuiesceResponse {
            frozen_count: 0,
        }))
    }

    async fn thaw(
        &self,
        _: tonic::Request<boxlite_shared::ThawRequest>,
    ) -> Result<tonic::Response<boxlite_shared::ThawResponse>, tonic::Status> {
        Ok(tonic::Response::new(boxlite_shared::ThawResponse {
            thawed_count: 0,
        }))
    }

    async fn resize_filesystem(
        &self,
        _: tonic::Request<boxlite_shared::ResizeFilesystemRequest>,
    ) -> Result<tonic::Response<boxlite_shared::ResizeFilesystemResponse>, tonic::Status> {
        Err(tonic::Status::unimplemented("unused"))
    }
}

#[tonic::async_trait]
impl boxlite_shared::Container for MockGuestService {
    async fn init(
        &self,
        _: tonic::Request<ContainerInitRequest>,
    ) -> Result<tonic::Response<boxlite_shared::ContainerInitResponse>, tonic::Status> {
        Err(tonic::Status::unimplemented("bootstrap is supported"))
    }

    async fn start(
        &self,
        _: tonic::Request<boxlite_shared::ContainerStartRequest>,
    ) -> Result<tonic::Response<boxlite_shared::ContainerStartResponse>, tonic::Status> {
        Err(tonic::Status::unimplemented("unused"))
    }

    async fn mount(
        &self,
        _: tonic::Request<boxlite_shared::ContainerMountRequest>,
    ) -> Result<tonic::Response<boxlite_shared::ContainerMountResponse>, tonic::Status> {
        Err(tonic::Status::unimplemented("unused"))
    }

    async fn detach(
        &self,
        _: tonic::Request<boxlite_shared::ContainerDetachRequest>,
    ) -> Result<tonic::Response<boxlite_shared::ContainerDetachResponse>, tonic::Status> {
        Err(tonic::Status::unimplemented("unused"))
    }
}

async fn spawn_mock_guest(
    service: MockGuestService,
) -> (GuestSession, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let _ = tonic::transport::Server::builder()
            .add_service(boxlite_shared::GuestServer::new(service.clone()))
            .add_service(boxlite_shared::ContainerServer::new(service))
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener))
            .await;
    });
    (GuestSession::new(BoxTransport::tcp(addr.port())), handle)
}

fn seed_box(
    runtime: &SharedRuntimeImpl,
    options: BoxOptions,
) -> (BoxConfig, Arc<parking_lot::RwLock<BoxState>>) {
    let box_id = BoxIDMint::mint();
    let config = BoxConfig {
        id: box_id.clone(),
        name: None,
        created_at: Utc::now(),
        container: ContainerRuntimeConfig {
            id: ContainerID::new(),
        },
        options,
        engine_kind: VmmKind::Libkrun,
        box_home: runtime.layout.boxes_dir().join(box_id.as_str()),
    };
    let state = BoxState::new();
    runtime.box_manager.add_box(&config, &state).unwrap();
    (config, Arc::new(parking_lot::RwLock::new(state)))
}

async fn make_warm_vm(
    runtime: &SharedRuntimeImpl,
    carrier_dir: PathBuf,
    network: Box<dyn NetworkBackend>,
    guest_session: GuestSession,
    base_image_config: ContainerImageConfig,
    fail_stop: bool,
) -> (WarmVm, MockHandlerState) {
    let vm_id = BoxIDMint::mint();
    let layout = BoxFilesystemLayout::new(carrier_dir, FsLayoutConfig::without_bind_mount(), false);
    layout.prepare().unwrap();
    // Write a valid shim PID record so PortPublishTask can read it when ports are configured.
    let writer = PidFileWriter::at(&layout.pid_file_path()).unwrap();
    writer
        .write_shim(&ShimPidRecord::with_runtime_port_control(PidRecord {
            pid: 4242,
            start_time: Some(12345),
        }))
        .unwrap();

    let (handler, handler_state) = MockVmmHandler::new(fail_stop);
    let mut guard = CleanupGuard::for_warm_vm(runtime.clone(), vm_id.clone());
    guard.set_layout(layout.clone());
    guard.set_handler(Box::new(handler));

    let stage1_rev = OutboundRevision::fresh();
    assert_ne!(stage1_rev.as_str(), "initial");

    let warm_vm = WarmVm {
        carrier: crate::runtime::carrier::VmCarrier::new(vm_id, layout.clone()),
        guard,
        guest_session,
        network,
        stage1_outbound_revision: stage1_rev,
        base_image_config,
        resolved_image: None,
        container_disk: Disk::new(layout.disk_path(), DiskFormat::Qcow2, true),
        guest_disk: None,
        volume_mgr: GuestVolumeManager::new(),
        rootfs_init: ContainerRootfsInitConfig::DiskImage {
            device: "/dev/vdb".into(),
            need_format: false,
            need_resize: false,
        },
        ca_cert_pem: None,
        #[cfg(target_os = "linux")]
        bind_mount: None,
        created_at: Instant::now(),
        stage1_metrics: BoxMetricsStorage::new(),
    };
    (warm_vm, handler_state)
}

#[derive(Clone)]
struct BufWriter(Arc<StdMutex<Vec<u8>>>);

impl std::io::Write for BufWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for BufWriter {
    type Writer = BufWriter;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

#[test]
fn cleanup_guard_for_warm_vm_does_not_touch_db_or_boxes_failed() {
    let tmp = tempfile::tempdir().unwrap();
    let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: tmp.path().to_path_buf(),
        ..Default::default()
    })
    .unwrap();
    let (existing_cfg, _) = seed_box(&runtime, BoxOptions::default());

    let carrier_dir = tmp.path().join("carrier-ok");
    let layout = BoxFilesystemLayout::new(
        carrier_dir.clone(),
        FsLayoutConfig::without_bind_mount(),
        false,
    );
    layout.prepare().unwrap();
    let (handler, handler_state) = MockVmmHandler::new(false);

    let failed_before = runtime.runtime_metrics.boxes_failed.load(Ordering::Relaxed);
    {
        let mut guard = CleanupGuard::for_warm_vm(runtime.clone(), BoxIDMint::mint());
        guard.set_layout(layout);
        guard.set_handler(Box::new(handler));
    }

    assert_eq!(handler_state.stop_calls.load(Ordering::SeqCst), 1);
    assert!(
        !carrier_dir.exists(),
        "carrier dir must be cleaned when stop() succeeds"
    );
    assert_eq!(
        runtime.runtime_metrics.boxes_failed.load(Ordering::Relaxed),
        failed_before
    );
    assert_eq!(
        runtime
            .box_manager
            .update_box(&existing_cfg.id)
            .unwrap()
            .status,
        BoxStatus::Configured
    );

    // If handler.stop() fails, carrier directory must NOT be deleted.
    let carrier_keep = tmp.path().join("carrier-keep");
    let layout_keep = BoxFilesystemLayout::new(
        carrier_keep.clone(),
        FsLayoutConfig::without_bind_mount(),
        false,
    );
    layout_keep.prepare().unwrap();
    let (fail_handler, fail_state) = MockVmmHandler::new(true);
    {
        let mut guard = CleanupGuard::for_warm_vm(runtime.clone(), BoxIDMint::mint());
        guard.set_layout(layout_keep);
        guard.set_handler(Box::new(fail_handler));
    }
    assert_eq!(fail_state.stop_calls.load(Ordering::SeqCst), 1);
    assert!(
        carrier_keep.exists(),
        "carrier dir must stay when stop() fails"
    );

    // Box-mode CleanupGuard with carrier_layout: if handler.stop() fails,
    // carrier dir must be preserved while DB/cache/boxes_failed record Failed.
    let (box_cfg, box_state) = seed_box(&runtime, BoxOptions::default());
    let box_carrier_dir = tmp.path().join("box-carrier-keep");
    let box_carrier_layout = BoxFilesystemLayout::new(
        box_carrier_dir.clone(),
        FsLayoutConfig::without_bind_mount(),
        false,
    );
    box_carrier_layout.prepare().unwrap();
    let (box_fail_handler, box_fail_state) = MockVmmHandler::new(true);
    let failed_before_box = runtime.runtime_metrics.boxes_failed.load(Ordering::Relaxed);
    {
        let mut guard = CleanupGuard::new(runtime.clone(), box_cfg.id.clone());
        guard.set_box_state(Arc::clone(&box_state));
        guard.set_carrier_layout(box_carrier_layout);
        guard.set_handler(Box::new(box_fail_handler));
        guard.set_last_error(&BoxliteError::Internal("boom".into()));
    }
    assert_eq!(box_fail_state.stop_calls.load(Ordering::SeqCst), 1);
    assert!(
        box_carrier_dir.exists(),
        "Box-mode carrier dir must be preserved when handler.stop() fails"
    );
    assert_eq!(
        runtime.box_manager.update_box(&box_cfg.id).unwrap().status,
        BoxStatus::Failed
    );
    assert_eq!(box_state.read().status, BoxStatus::Failed);
    assert_eq!(
        runtime.runtime_metrics.boxes_failed.load(Ordering::Relaxed),
        failed_before_box + 1
    );
}

#[tokio::test]
async fn stage2_cas_success_delivers_user_env_and_overrides_via_rpc() {
    let tmp = tempfile::tempdir().unwrap();
    let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: tmp.path().to_path_buf(),
        ..Default::default()
    })
    .unwrap();
    let guest_svc = MockGuestService::new(tonic::Code::Ok);
    let (guest_session, server) = spawn_mock_guest(guest_svc.clone()).await;
    let (net, net_state) = MockNetworkBackend::new(MockCasBehavior::Applied, false);

    let base_img = ContainerImageConfig {
        entrypoint: vec!["/bin/sh".into()],
        cmd: vec!["-c".into(), "echo base".into()],
        env: vec!["BASE_VAR=base".into()],
        working_dir: "/".into(),
        user: "0:0".into(),
        exposed_ports: Vec::new(),
    };
    let carrier_dir = tmp.path().join("carrier-cas-ok");
    let (warm_vm, handler_state) = make_warm_vm(
        &runtime,
        carrier_dir.clone(),
        Box::new(net),
        guest_session,
        base_img,
        false,
    )
    .await;
    let expected_stage1_rev = warm_vm.stage1_outbound_revision.clone();

    let (box_cfg, box_state) = seed_box(
        &runtime,
        BoxOptions {
            rootfs: RootfsSpec::Image("alpine:latest".into()),
            env: vec![("BIZ_KEY".into(), "biz-secret".into())],
            secrets: vec![Secret {
                name: "openai".into(),
                hosts: vec!["api.openai.com".into()],
                headers: Some(std::collections::BTreeMap::from([(
                    "Authorization".into(),
                    "Bearer {value}".into(),
                )])),
                value: "sk-live".into(),
                placeholder: "<BOXLITE_SECRET:openai>".into(),
            }],
            entrypoint: Some(vec!["/usr/bin/env".into()]),
            cmd: Some(vec!["python3".into()]),
            user: Some("1000:1000".into()),
            working_dir: Some("/app".into()),
            network: NetworkSpec::Enabled {
                allow_net: vec!["api.openai.com".into()],
            },
            ..Default::default()
        },
    );

    let failed_before = runtime.runtime_metrics.boxes_failed.load(Ordering::Relaxed);
    let built = BoxBuilder::finish_stage2(
        runtime.clone(),
        warm_vm,
        Stage2Input {
            config: box_cfg.clone(),
            outbound_policy: Some(OutboundNetworkConfig {
                mode: NetworkMode::Enabled,
                allow_net: vec!["api.openai.com".into()],
            }),
            box_state: Some(box_state),
            auto_start: true,
            shutdown_token: CancellationToken::new(),
        },
    )
    .await
    .expect("stage 2 should succeed");

    // Blocker #1 regression guard: successful Stage 2 must not drop an armed
    // Box-mode guard, must not increment boxes_failed, and must not mark Failed.
    assert_eq!(
        runtime.runtime_metrics.boxes_failed.load(Ordering::Relaxed),
        failed_before
    );
    assert_eq!(
        runtime.box_manager.update_box(&box_cfg.id).unwrap().status,
        BoxStatus::Configured
    );

    let replacements = net_state.replacements.lock().unwrap();
    assert_eq!(replacements.len(), 1);
    assert_eq!(replacements[0].expected(), &expected_stage1_rev);
    assert_ne!(replacements[0].candidate().revision.as_str(), "initial");
    assert_eq!(
        built.outbound_revision.as_ref(),
        Some(&replacements[0].candidate().revision)
    );
    assert_eq!(net_state.set_outbound_calls.load(Ordering::SeqCst), 0);
    assert_eq!(guest_svc.bootstrap_calls.load(Ordering::SeqCst), 1);

    let captured = guest_svc
        .captured_container_init
        .lock()
        .unwrap()
        .clone()
        .unwrap();
    let img_cfg = captured.container_config.unwrap();
    assert!(img_cfg.env.iter().any(|e| e == "BIZ_KEY=biz-secret"));
    assert!(
        img_cfg
            .env
            .iter()
            .any(|e| e == "BOXLITE_SECRET_OPENAI=<BOXLITE_SECRET:openai>")
    );
    assert_eq!(img_cfg.entrypoint, vec!["/usr/bin/env", "python3"]);
    assert_eq!(img_cfg.user, "1000:1000");
    assert_eq!(img_cfg.workdir, "/app");

    // Disarm so drop doesn't stop the mock handler.
    let _live = built.disarm_into_live_state();
    assert_eq!(handler_state.stop_calls.load(Ordering::SeqCst), 0);
    assert!(carrier_dir.exists());
    server.abort();
}

#[tokio::test]
async fn stage2_cas_conflict_and_error_destroy_carrier_without_guest_init_or_set_outbound() {
    for (behavior, expected_kind) in [
        (
            MockCasBehavior::PreconditionFailed,
            Stage2FailureKind::OutboundCasConflict,
        ),
        (
            MockCasBehavior::Error("transport broken"),
            Stage2FailureKind::OutboundApply,
        ),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
            home_dir: tmp.path().to_path_buf(),
            ..Default::default()
        })
        .unwrap();
        let guest_svc = MockGuestService::new(tonic::Code::Ok);
        let (guest_session, server) = spawn_mock_guest(guest_svc.clone()).await;
        let (net, net_state) = MockNetworkBackend::new(behavior, false);

        let carrier_dir = tmp.path().join("carrier-cas-fail");
        let (warm_vm, handler_state) = make_warm_vm(
            &runtime,
            carrier_dir.clone(),
            Box::new(net),
            guest_session,
            ContainerImageConfig::default(),
            false,
        )
        .await;
        let (box_cfg, box_state) = seed_box(
            &runtime,
            BoxOptions {
                ports: vec![PortSpec {
                    host_port: Some(18080),
                    guest_port: 80,
                    protocol: PortProtocol::Tcp,
                    host_ip: Some("127.0.0.1".into()),
                }],
                ..Default::default()
            },
        );
        let failed_before = runtime.runtime_metrics.boxes_failed.load(Ordering::Relaxed);

        let err = match BoxBuilder::finish_stage2(
            runtime.clone(),
            warm_vm,
            Stage2Input {
                config: box_cfg.clone(),
                outbound_policy: None,
                box_state: Some(box_state.clone()),
                auto_start: true,
                shutdown_token: CancellationToken::new(),
            },
        )
        .await
        {
            Ok(_) => panic!("expected stage 2 CAS failure"),
            Err(err) => err,
        };

        assert_eq!(err.kind, expected_kind);
        assert_eq!(net_state.set_outbound_calls.load(Ordering::SeqCst), 0);
        assert_eq!(net_state.expose_calls.load(Ordering::SeqCst), 0);
        assert_eq!(guest_svc.bootstrap_calls.load(Ordering::SeqCst), 0);
        assert_eq!(handler_state.stop_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            runtime.runtime_metrics.boxes_failed.load(Ordering::Relaxed),
            failed_before + 1
        );
        assert!(
            !carrier_dir.exists(),
            "carrier dir must be destroyed on CAS failure"
        );
        assert_eq!(
            runtime.box_manager.update_box(&box_cfg.id).unwrap().status,
            BoxStatus::Failed
        );
        assert_eq!(box_state.read().status, BoxStatus::Failed);
        server.abort();
    }
}

#[tokio::test]
async fn stage2_guest_init_and_port_publish_failures_destroy_carrier_and_mark_failed() {
    // 1. GuestInit failure
    {
        let tmp = tempfile::tempdir().unwrap();
        let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
            home_dir: tmp.path().to_path_buf(),
            ..Default::default()
        })
        .unwrap();
        let guest_svc = MockGuestService::new(tonic::Code::Internal);
        let (guest_session, server) = spawn_mock_guest(guest_svc).await;
        let (net, _) = MockNetworkBackend::new(MockCasBehavior::Applied, false);

        let carrier_dir = tmp.path().join("carrier-guest-fail");
        let (warm_vm, handler_state) = make_warm_vm(
            &runtime,
            carrier_dir.clone(),
            Box::new(net),
            guest_session,
            ContainerImageConfig::default(),
            false,
        )
        .await;
        let (box_cfg, box_state) = seed_box(&runtime, BoxOptions::default());

        let err = match BoxBuilder::finish_stage2(
            runtime.clone(),
            warm_vm,
            Stage2Input {
                config: box_cfg.clone(),
                outbound_policy: None,
                box_state: Some(box_state),
                auto_start: true,
                shutdown_token: CancellationToken::new(),
            },
        )
        .await
        {
            Ok(_) => panic!("expected GuestInit failure"),
            Err(err) => err,
        };

        assert_eq!(err.kind, Stage2FailureKind::GuestInit);
        assert_eq!(handler_state.stop_calls.load(Ordering::SeqCst), 1);
        assert!(!carrier_dir.exists());
        assert_eq!(
            runtime.box_manager.update_box(&box_cfg.id).unwrap().status,
            BoxStatus::Failed
        );
        server.abort();
    }

    // 2. PortPublish failure
    {
        let tmp = tempfile::tempdir().unwrap();
        let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
            home_dir: tmp.path().to_path_buf(),
            ..Default::default()
        })
        .unwrap();
        let guest_svc = MockGuestService::new(tonic::Code::Ok);
        let (guest_session, server) = spawn_mock_guest(guest_svc).await;
        let (net, _) = MockNetworkBackend::new(MockCasBehavior::Applied, true);

        let carrier_dir = tmp.path().join("carrier-port-fail");
        let (warm_vm, handler_state) = make_warm_vm(
            &runtime,
            carrier_dir.clone(),
            Box::new(net),
            guest_session,
            ContainerImageConfig::default(),
            false,
        )
        .await;
        let (box_cfg, box_state) = seed_box(
            &runtime,
            BoxOptions {
                ports: vec![PortSpec {
                    host_port: Some(18080),
                    guest_port: 80,
                    protocol: PortProtocol::Tcp,
                    host_ip: Some("127.0.0.1".into()),
                }],
                ..Default::default()
            },
        );

        let err = match BoxBuilder::finish_stage2(
            runtime.clone(),
            warm_vm,
            Stage2Input {
                config: box_cfg.clone(),
                outbound_policy: None,
                box_state: Some(box_state),
                auto_start: true,
                shutdown_token: CancellationToken::new(),
            },
        )
        .await
        {
            Ok(_) => panic!("expected PortPublish failure"),
            Err(err) => err,
        };

        assert_eq!(err.kind, Stage2FailureKind::PortPublish);
        assert_eq!(handler_state.stop_calls.load(Ordering::SeqCst), 1);
        assert!(!carrier_dir.exists());
        assert_eq!(
            runtime.box_manager.update_box(&box_cfg.id).unwrap().status,
            BoxStatus::Failed
        );
        server.abort();
    }
}

#[tokio::test]
async fn stage2_warns_once_for_unpublished_exposed_tcp_ports_only() {
    let base_img = ContainerImageConfig {
        exposed_ports: vec!["8080/tcp".into(), "53/udp".into()],
        ..Default::default()
    };

    // 1. Unpublished TCP port emits warning once during actual finish_stage2 execution.
    {
        let tmp = tempfile::tempdir().unwrap();
        let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
            home_dir: tmp.path().to_path_buf(),
            ..Default::default()
        })
        .unwrap();
        let guest_svc = MockGuestService::new(tonic::Code::Ok);
        let (guest_session, server) = spawn_mock_guest(guest_svc).await;
        let (net, _) = MockNetworkBackend::new(MockCasBehavior::Applied, false);
        let (warm_vm, _) = make_warm_vm(
            &runtime,
            tmp.path().join("carrier-warn"),
            Box::new(net),
            guest_session,
            base_img.clone(),
            false,
        )
        .await;
        let (box_cfg, box_state) = seed_box(&runtime, BoxOptions::default());

        let buf = Arc::new(StdMutex::new(Vec::<u8>::new()));
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_max_level(tracing::Level::WARN)
            .with_writer(BufWriter(buf.clone()))
            .with_ansi(false)
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);

        let built = BoxBuilder::finish_stage2(
            runtime,
            warm_vm,
            Stage2Input {
                config: box_cfg,
                outbound_policy: None,
                box_state: Some(box_state),
                auto_start: true,
                shutdown_token: CancellationToken::new(),
            },
        )
        .await
        .expect("stage 2 should succeed");
        let _live = built.disarm_into_live_state();
        server.abort();

        let output = String::from_utf8(buf.lock().unwrap().clone()).unwrap();
        assert_eq!(
            output.matches("guest_ports=[8080]").count(),
            1,
            "expected exactly one warning for unpublished TCP port 8080, got: {output}"
        );
        assert!(
            !output.contains("53"),
            "UDP port should not warn, got: {output}"
        );
    }

    // 2. Published TCP port emits zero warnings during finish_stage2.
    {
        let tmp = tempfile::tempdir().unwrap();
        let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
            home_dir: tmp.path().to_path_buf(),
            ..Default::default()
        })
        .unwrap();
        let guest_svc = MockGuestService::new(tonic::Code::Ok);
        let (guest_session, server) = spawn_mock_guest(guest_svc).await;
        let (net, _) = MockNetworkBackend::new(MockCasBehavior::Applied, false);
        let (warm_vm, _) = make_warm_vm(
            &runtime,
            tmp.path().join("carrier-nowarn"),
            Box::new(net),
            guest_session,
            base_img,
            false,
        )
        .await;
        let (box_cfg, box_state) = seed_box(
            &runtime,
            BoxOptions {
                ports: vec![PortSpec {
                    host_port: Some(8080),
                    guest_port: 8080,
                    protocol: PortProtocol::Tcp,
                    host_ip: Some("127.0.0.1".into()),
                }],
                ..Default::default()
            },
        );

        let buf = Arc::new(StdMutex::new(Vec::<u8>::new()));
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_max_level(tracing::Level::WARN)
            .with_writer(BufWriter(buf.clone()))
            .with_ansi(false)
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);

        let built = BoxBuilder::finish_stage2(
            runtime,
            warm_vm,
            Stage2Input {
                config: box_cfg,
                outbound_policy: None,
                box_state: Some(box_state),
                auto_start: true,
                shutdown_token: CancellationToken::new(),
            },
        )
        .await
        .expect("stage 2 should succeed");
        let _live = built.disarm_into_live_state();
        server.abort();

        let output = String::from_utf8(buf.lock().unwrap().clone()).unwrap();
        assert!(
            !output.contains("guest_ports="),
            "expected no warning when TCP port is published, got: {output}"
        );
    }
}

#[tokio::test]
async fn stage1_with_guard_and_blocking_drain_prevents_boxes_failed_and_disk_race() {
    let tmp = tempfile::tempdir().unwrap();
    let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: tmp.path().to_path_buf(),
        ..Default::default()
    })
    .unwrap();
    let failed_before = runtime.runtime_metrics.boxes_failed.load(Ordering::Relaxed);

    let vm_id = BoxIDMint::mint();
    let carrier_dir = tmp.path().join("carrier-cancel-drain");
    let layout = BoxFilesystemLayout::new(
        carrier_dir.clone(),
        FsLayoutConfig::without_bind_mount(),
        false,
    );
    layout.prepare().unwrap();

    let cfg = BoxConfig {
        id: vm_id.clone(),
        name: None,
        created_at: Utc::now(),
        container: ContainerRuntimeConfig {
            id: ContainerID::new(),
        },
        options: BoxOptions::default(),
        engine_kind: VmmKind::Libkrun,
        box_home: carrier_dir.clone(),
    };
    let mut guard = CleanupGuard::for_warm_vm(runtime.clone(), vm_id);
    guard.set_layout(layout.clone());
    let ctx = InitPipelineContext::with_guard(cfg, runtime.clone(), guard, false, false, None);
    let blocking_ops = Arc::clone(&ctx.blocking_ops);

    // Simulate an in-flight spawn_blocking disk creation holding a read guard.
    let op_guard = blocking_ops.clone().read_owned().await;
    let disk_path = layout.disk_path();
    let writer = tokio::task::spawn_blocking(move || {
        let _hold = op_guard;
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::create_dir_all(disk_path.parent().unwrap()).unwrap();
        std::fs::write(&disk_path, b"late-qcow2").unwrap();
    });

    // Drain blocking ops before dropping ctx (same contract as build_stage1 cancellation).
    let _drain = blocking_ops.write().await;
    drop(ctx);
    writer.await.unwrap();

    assert!(
        !carrier_dir.exists(),
        "carrier dir must not be recreated after cleanup"
    );
    assert_eq!(
        runtime.runtime_metrics.boxes_failed.load(Ordering::Relaxed),
        failed_before,
        "WarmVm Stage 1 context must never increment boxes_failed"
    );
}
