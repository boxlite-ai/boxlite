//! Unit tests for BoxImpl::metrics() collection, host CPU accounting,
//! non-waking state checks, legacy guest degradation, and gvproxy stats mapping.

use super::*;
use crate::disk::DiskFormat;
use crate::net::{
    BoxInternalTunnel, DnsZoneSpec, Forward, NetworkBackendSpec, NetworkBackendStats,
    TransportProtocol,
};
use crate::runtime::options::BoxOptions;
use crate::runtime::options::BoxliteOptions;
use crate::runtime::rt_impl::RuntimeImpl;
use crate::runtime::types::{BoxState, BoxStatus, ContainerID};
use async_trait::async_trait;
use boxlite_shared::{
    BoxTransport, GetMetricsRequest, GetMetricsResponse, Guest, GuestBootstrapRequest,
    GuestBootstrapResponse, GuestInitRequest, GuestInitResponse, GuestServer, PingRequest,
    PingResponse, QuiesceRequest, QuiesceResponse, ResizeFilesystemRequest,
    ResizeFilesystemResponse, ShutdownRequest, ShutdownResponse, SyncClockRequest,
    SyncClockResponse, ThawRequest, ThawResponse,
};
use std::collections::VecDeque;
use std::net::SocketAddr;
use std::path::PathBuf;
use tempfile::TempDir;
use tonic::{Request, Response, Status};

#[derive(Clone)]
struct MockMetricsGuest {
    responses: Arc<Mutex<VecDeque<Result<GetMetricsResponse, Status>>>>,
    captured_container_ids: Arc<Mutex<Vec<Option<String>>>>,
}

impl MockMetricsGuest {
    fn new(responses: Vec<Result<GetMetricsResponse, Status>>) -> Self {
        Self {
            responses: Arc::new(Mutex::new(responses.into())),
            captured_container_ids: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

#[tonic::async_trait]
impl Guest for MockMetricsGuest {
    async fn bootstrap(
        &self,
        _: Request<GuestBootstrapRequest>,
    ) -> Result<Response<GuestBootstrapResponse>, Status> {
        Err(Status::unimplemented("unused"))
    }
    async fn init(
        &self,
        _: Request<GuestInitRequest>,
    ) -> Result<Response<GuestInitResponse>, Status> {
        Err(Status::unimplemented("unused"))
    }
    async fn ping(&self, _: Request<PingRequest>) -> Result<Response<PingResponse>, Status> {
        Ok(Response::new(PingResponse {
            version: "0.14.0".into(),
            safe_managed_volume_sub_path: true,
            records_boot_mounts: true,
            ipv6: None,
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
        Err(Status::unimplemented("unused"))
    }
    async fn thaw(&self, _: Request<ThawRequest>) -> Result<Response<ThawResponse>, Status> {
        Err(Status::unimplemented("unused"))
    }
    async fn sync_clock(
        &self,
        _: Request<SyncClockRequest>,
    ) -> Result<Response<SyncClockResponse>, Status> {
        Err(Status::unimplemented("unused"))
    }
    async fn resize_filesystem(
        &self,
        _: Request<ResizeFilesystemRequest>,
    ) -> Result<Response<ResizeFilesystemResponse>, Status> {
        Err(Status::unimplemented("unused"))
    }
    async fn set_online_cpus(
        &self,
        _: Request<boxlite_shared::SetOnlineCpusRequest>,
    ) -> Result<Response<boxlite_shared::SetOnlineCpusResponse>, Status> {
        Err(Status::unimplemented("unused"))
    }
    async fn cpu_resources(
        &self,
        _: Request<boxlite_shared::CpuResourcesRequest>,
    ) -> Result<Response<boxlite_shared::CpuResourcesResponse>, Status> {
        Err(Status::unimplemented("unused"))
    }
    async fn memory_observation(
        &self,
        _: Request<boxlite_shared::MemoryObservationRequest>,
    ) -> Result<Response<boxlite_shared::MemoryObservationResponse>, Status> {
        Err(Status::unimplemented("unused"))
    }
    async fn set_container_memory_limit(
        &self,
        _: Request<boxlite_shared::SetContainerMemoryLimitRequest>,
    ) -> Result<Response<boxlite_shared::SetContainerMemoryLimitResponse>, Status> {
        Err(Status::unimplemented("unused"))
    }
    async fn get_metrics(
        &self,
        request: Request<GetMetricsRequest>,
    ) -> Result<Response<GetMetricsResponse>, Status> {
        self.captured_container_ids
            .lock()
            .push(request.into_inner().container_id);
        match self.responses.lock().pop_front() {
            Some(Ok(resp)) => Ok(Response::new(resp)),
            Some(Err(status)) => Err(status),
            None => Err(Status::unimplemented("exhausted")),
        }
    }
}

#[derive(Debug)]
struct MockNetwork {
    stats: Result<NetworkBackendStats, String>,
}

#[async_trait]
impl NetworkBackend for MockNetwork {
    fn name(&self) -> &'static str {
        "mock"
    }
    fn spec(&self) -> NetworkBackendSpec {
        NetworkBackendSpec {
            outbound_disabled: false,
            socket_path: PathBuf::new(),
            allow_net: vec![].into(),
            secrets: vec![],
            ca_cert_pem: None,
            ca_key_pem: None,
            rate_limit: Default::default(),
        }
    }
    async fn expose(&self, _: &str, _: &str, _: TransportProtocol) -> BoxliteResult<Forward> {
        Err(BoxliteError::Unsupported("unused".into()))
    }
    async fn unexpose(&self, _: &str, _: TransportProtocol) -> BoxliteResult<()> {
        Err(BoxliteError::Unsupported("unused".into()))
    }
    async fn list_forwards(&self) -> BoxliteResult<Vec<Forward>> {
        Ok(vec![])
    }
    async fn add_dns_zone(&self, _: DnsZoneSpec) -> BoxliteResult<()> {
        Ok(())
    }
    async fn dns_zones(&self) -> BoxliteResult<serde_json::Value> {
        Ok(serde_json::json!([]))
    }
    async fn dhcp_leases(&self) -> BoxliteResult<serde_json::Value> {
        Ok(serde_json::json!({}))
    }
    async fn cam(&self) -> BoxliteResult<serde_json::Value> {
        Ok(serde_json::json!({}))
    }
    async fn stats(&self) -> BoxliteResult<NetworkBackendStats> {
        match &self.stats {
            Ok(s) => Ok(s.clone()),
            Err(msg) => Err(BoxliteError::Network(msg.clone())),
        }
    }
    async fn tunnel(&self, _: SocketAddr) -> BoxliteResult<BoxInternalTunnel> {
        Err(BoxliteError::Unsupported("unused".into()))
    }
}

fn dummy_vm_handle(dir: &std::path::Path) -> crate::vmm::VmHandle {
    let box_id = BoxID::parse("01HZX000000000000000000001").unwrap();
    let layout = crate::runtime::layout::FilesystemLayout::new(
        dir.to_path_buf(),
        crate::runtime::layout::FsLayoutConfig::default(),
    )
    .box_layout(box_id.as_str(), false)
    .unwrap();
    crate::vmm::VmHandle::from_pid(crate::vmm::VmIdentity {
        box_id,
        layout,
        engine: crate::vmm::VmmKind::Libkrun,
        process: crate::util::PidRecord {
            pid: 1,
            start_time: None,
        },
    })
}

async fn spawn_guest(
    dir: &std::path::Path,
    guest: MockMetricsGuest,
) -> (GuestSession, tokio::task::JoinHandle<()>) {
    let sock = dir.join("guest.sock");
    let listener = tokio::net::UnixListener::bind(&sock).unwrap();
    let handle = tokio::spawn(async move {
        let _ = tonic::transport::Server::builder()
            .add_service(GuestServer::new(guest))
            .serve_with_incoming(tokio_stream::wrappers::UnixListenerStream::new(listener))
            .await;
    });
    (GuestSession::new(BoxTransport::unix(sock)), handle)
}

fn make_box_impl(
    temp: &TempDir,
    status: BoxStatus,
    options: BoxOptions,
    live: Option<LiveState>,
) -> BoxImpl {
    let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: temp.path().to_path_buf(),
        image_registries: vec![],
        ..Default::default()
    })
    .unwrap();
    let config = BoxConfig {
        id: BoxID::parse("01HZX000000000000000000001").unwrap(),
        name: None,
        created_at: chrono::Utc::now(),
        container: crate::litebox::config::ContainerRuntimeConfig {
            id: ContainerID::new(),
        },
        options,
        network_policy: None,
        engine_kind: crate::vmm::VmmKind::Libkrun,
        box_home: temp.path().join("box"),
    };
    let mut state = BoxState::new();
    state.status = status;
    let lock_id = runtime.lock_manager.allocate().unwrap();
    let _ = runtime
        .disk_lock_manager
        .allocate_and_retrieve(lock_id)
        .unwrap();
    state.set_lock_id(lock_id);
    runtime
        .box_manager
        .add_box(&config, &state)
        .expect("persist test box");
    let bx = BoxImpl::new(
        config,
        state,
        runtime.clone(),
        runtime.shutdown_token.child_token(),
    );
    if let Some(live) = live {
        assert!(bx.live.set(live).is_ok());
    }
    bx
}

#[tokio::test]
async fn metrics_cpu_budget_follows_live_cpu_resize() {
    let tmp = TempDir::new_in("/tmp").unwrap();
    let options = BoxOptions {
        cpus: Some(2.0),
        ..Default::default()
    };
    let bx = make_box_impl(&tmp, BoxStatus::Running, options, None);
    assert_eq!(bx.cpu_budget_cores(), 2.0);

    // A live resize records the new allocation in state, not in the creation options.
    bx.state.write().cpu_allocation = Some(crate::runtime::cpu_count::CpuCount::new(4.0).unwrap());
    assert_eq!(bx.cpu_budget_cores(), 4.0);
}

#[tokio::test]
async fn metrics_refuses_non_running_boxes_without_waking() {
    for status in [BoxStatus::Configured, BoxStatus::Stopped, BoxStatus::Paused] {
        let tmp = TempDir::new_in("/tmp").unwrap();
        let bx = make_box_impl(&tmp, status, BoxOptions::default(), None);
        let err = bx
            .metrics()
            .await
            .expect_err("non-running box must not wake on metrics");
        assert!(
            matches!(err, BoxliteError::InvalidState(_)),
            "expected InvalidState for {status:?}, got {err:?}"
        );
        assert!(
            bx.live.get().is_none(),
            "live state must remain uninitialized"
        );
    }
}

#[tokio::test]
async fn metrics_combines_guest_and_network_sources() {
    let guest = MockMetricsGuest::new(vec![
        Ok(GetMetricsResponse {
            memory_used_bytes: Some(48 * 1024 * 1024),
            memory_total_bytes: Some(512 * 1024 * 1024),
            disk_used_bytes: Some(100 * 1024 * 1024),
            disk_total_bytes: Some(1024 * 1024 * 1024),
        }),
        Ok(GetMetricsResponse {
            memory_used_bytes: Some(50 * 1024 * 1024),
            memory_total_bytes: Some(512 * 1024 * 1024),
            disk_used_bytes: Some(100 * 1024 * 1024),
            disk_total_bytes: Some(1024 * 1024 * 1024),
        }),
    ]);
    let tmp = TempDir::new_in("/tmp").unwrap();
    let (session, server) = spawn_guest(tmp.path(), guest).await;
    let net = MockNetwork {
        stats: Ok(NetworkBackendStats {
            bytes_sent: 1234,     // host -> guest (Box RX)
            bytes_received: 5678, // guest -> host (Box TX)
            tcp_established: 3,
            tcp_failed_connections: 0,
            tcp_retransmits: 0,
            tcp_timeouts: 0,
            tcp_forward_max_inflight_drop: 0,
            throttle: None,
        }),
    };
    let live = LiveState::new(
        dummy_vm_handle(tmp.path()),
        session,
        Some(Box::new(net)),
        None,
        BoxMetricsStorage::new(),
        Disk::new(PathBuf::from("/tmp/dummy.qcow2"), DiskFormat::Qcow2, true),
        None,
        #[cfg(target_os = "linux")]
        None,
    );
    let bx = make_box_impl(&tmp, BoxStatus::Running, BoxOptions::default(), Some(live));

    let first = bx.metrics().await.expect("first metrics call succeeds");
    assert_eq!(first.cpu_percent, None);
    assert_eq!(first.memory_bytes, Some(48 * 1024 * 1024));
    assert_eq!(first.memory_total_bytes, Some(512 * 1024 * 1024));
    assert_eq!(first.disk_used_bytes, Some(100 * 1024 * 1024));
    assert_eq!(first.disk_total_bytes, Some(1024 * 1024 * 1024));
    assert_eq!(first.network_bytes_sent, Some(1234));
    assert_eq!(first.network_bytes_received, Some(5678));
    assert_eq!(first.network_tcp_connections, Some(3));
    assert_eq!(first.network_tcp_errors, Some(0));

    let second = bx.metrics().await.expect("second metrics call succeeds");
    assert_eq!(second.cpu_percent, None, "no host counter for the dummy VM");
    assert_eq!(second.memory_bytes, Some(50 * 1024 * 1024));
    assert_eq!(second.memory_total_bytes, Some(512 * 1024 * 1024));

    server.abort();
}

#[tokio::test]
async fn metrics_degrades_legacy_guest_to_none_while_keeping_network_stats() {
    let guest = MockMetricsGuest::new(vec![Err(Status::unimplemented("old guest"))]);
    let tmp = TempDir::new_in("/tmp").unwrap();
    let (session, server) = spawn_guest(tmp.path(), guest).await;
    let net = MockNetwork {
        stats: Ok(NetworkBackendStats {
            bytes_sent: 100,
            bytes_received: 200,
            tcp_established: 1,
            tcp_failed_connections: 2,
            tcp_retransmits: 0,
            tcp_timeouts: 0,
            tcp_forward_max_inflight_drop: 0,
            throttle: None,
        }),
    };
    let live = LiveState::new(
        dummy_vm_handle(tmp.path()),
        session,
        Some(Box::new(net)),
        None,
        BoxMetricsStorage::new(),
        Disk::new(PathBuf::from("/tmp/dummy.qcow2"), DiskFormat::Qcow2, true),
        None,
        #[cfg(target_os = "linux")]
        None,
    );
    let bx = make_box_impl(&tmp, BoxStatus::Running, BoxOptions::default(), Some(live));

    let m = bx
        .metrics()
        .await
        .expect("legacy guest must not fail metrics");
    assert_eq!(m.cpu_percent, None);
    assert_eq!(m.memory_bytes, None);
    assert_eq!(m.memory_total_bytes, None);
    assert_eq!(m.disk_used_bytes, None);
    assert_eq!(m.disk_total_bytes, None);
    assert_eq!(m.network_bytes_sent, Some(100));
    assert_eq!(m.network_bytes_received, Some(200));
    assert_eq!(m.network_tcp_connections, Some(1));
    assert_eq!(m.network_tcp_errors, Some(2));

    server.abort();
}

#[tokio::test]
async fn metrics_omits_network_when_disabled_and_disk_when_non_disk_strategy() {
    let guest = MockMetricsGuest::new(vec![Ok(GetMetricsResponse {
        memory_used_bytes: Some(32 * 1024 * 1024),
        memory_total_bytes: Some(512 * 1024 * 1024),
        disk_used_bytes: None,
        disk_total_bytes: None,
    })]);
    let tmp = TempDir::new_in("/tmp").unwrap();
    let (session, server) = spawn_guest(tmp.path(), guest).await;
    let live = LiveState::new(
        dummy_vm_handle(tmp.path()),
        session,
        None,
        None,
        BoxMetricsStorage::new(),
        Disk::new(PathBuf::from("/tmp/dummy.qcow2"), DiskFormat::Qcow2, true),
        None,
        #[cfg(target_os = "linux")]
        None,
    );
    let bx = make_box_impl(&tmp, BoxStatus::Running, BoxOptions::default(), Some(live));

    let m = bx
        .metrics()
        .await
        .expect("network-disabled metrics succeeds");
    assert_eq!(m.memory_bytes, Some(32 * 1024 * 1024));
    assert_eq!(m.memory_total_bytes, Some(512 * 1024 * 1024));
    assert_eq!(m.disk_used_bytes, None);
    assert_eq!(m.disk_total_bytes, None);
    assert_eq!(m.network_bytes_sent, None);
    assert_eq!(m.network_bytes_received, None);
    assert_eq!(m.network_tcp_connections, None);
    assert_eq!(m.network_tcp_errors, None);

    server.abort();
}

#[tokio::test]
async fn metrics_sends_container_id_override_to_guest() {
    let guest = MockMetricsGuest::new(vec![Ok(GetMetricsResponse {
        memory_used_bytes: Some(16 * 1024 * 1024),
        memory_total_bytes: Some(256 * 1024 * 1024),
        disk_used_bytes: None,
        disk_total_bytes: None,
    })]);
    let captured = Arc::clone(&guest.captured_container_ids);
    let tmp = TempDir::new_in("/tmp").unwrap();
    let (session, server) = spawn_guest(tmp.path(), guest).await;
    let override_cid = ContainerID::new();
    let live = LiveState::new(
        dummy_vm_handle(tmp.path()),
        session,
        None,
        None,
        BoxMetricsStorage::new(),
        Disk::new(PathBuf::from("/tmp/dummy.qcow2"), DiskFormat::Qcow2, true),
        None,
        #[cfg(target_os = "linux")]
        None,
    )
    .with_container_id_override(Some(override_cid.clone()));
    let bx = make_box_impl(&tmp, BoxStatus::Running, BoxOptions::default(), Some(live));
    assert_ne!(bx.config.container.id.as_str(), override_cid.as_str());

    bx.metrics().await.expect("metrics succeeds");
    assert_eq!(
        *captured.lock(),
        vec![Some(override_cid.as_str().to_string())]
    );

    server.abort();
}

#[tokio::test]
async fn runner_network_throttle_metrics_distinguishes_zero_from_unavailable() {
    let guest = MockMetricsGuest::new(vec![]);
    let tmp = TempDir::new_in("/tmp").unwrap();
    let (session, server) = spawn_guest(tmp.path(), guest).await;

    // 1. Supported Phase 2 shaper with all-zero counters => Some(0), NOT None.
    let zero_net = MockNetwork {
        stats: Ok(NetworkBackendStats {
            bytes_sent: 0,
            bytes_received: 0,
            tcp_established: 0,
            tcp_failed_connections: 0,
            tcp_retransmits: 0,
            tcp_timeouts: 0,
            tcp_forward_max_inflight_drop: 0,
            throttle: Some(crate::net::NetworkThrottleStats {
                active_tcp_connections: Some(0),
                active_udp_flows: Some(0),
                conn_rejected_active: Some(0),
                conn_rejected_cps: Some(0),
                ..Default::default()
            }),
        }),
    };
    let live_zero = LiveState::new(
        dummy_vm_handle(tmp.path()),
        session,
        Some(Box::new(zero_net)),
        None,
        BoxMetricsStorage::new(),
        Disk::new(PathBuf::from("/tmp/dummy.qcow2"), DiskFormat::Qcow2, true),
        None,
        #[cfg(target_os = "linux")]
        None,
    );
    let bx_zero = make_box_impl(
        &tmp,
        BoxStatus::Running,
        BoxOptions::default(),
        Some(live_zero),
    );
    let zero = bx_zero
        .runner_network_throttle_metrics()
        .await
        .expect("zero throttle metrics");
    assert_eq!(zero.network_tx_throttled_events, Some(0));
    assert_eq!(zero.network_tx_throttled_ms, Some(0));
    assert_eq!(zero.network_rx_throttled_events, Some(0));
    assert_eq!(zero.network_rx_throttled_ms, Some(0));
    assert_eq!(zero.network_rx_dropped_frames, Some(0));
    assert_eq!(zero.network_rx_dropped_bytes, Some(0));
    assert_eq!(zero.network_rx_delivered_bytes, Some(0));
    assert_eq!(zero.network_active_tcp_connections, Some(0));
    assert_eq!(zero.network_active_udp_flows, Some(0));
    assert_eq!(zero.network_conn_rejected_active, Some(0));
    assert_eq!(zero.network_conn_rejected_cps, Some(0));

    // 2. Old shim (throttle: None) => all fields None.
    let tmp2 = TempDir::new_in("/tmp").unwrap();
    let (session2, server2) = spawn_guest(tmp2.path(), MockMetricsGuest::new(vec![])).await;
    let legacy_net = MockNetwork {
        stats: Ok(NetworkBackendStats {
            bytes_sent: 100,
            bytes_received: 200,
            tcp_established: 1,
            tcp_failed_connections: 0,
            tcp_retransmits: 0,
            tcp_timeouts: 0,
            tcp_forward_max_inflight_drop: 0,
            throttle: None,
        }),
    };
    let live_legacy = LiveState::new(
        dummy_vm_handle(tmp2.path()),
        session2,
        Some(Box::new(legacy_net)),
        None,
        BoxMetricsStorage::new(),
        Disk::new(PathBuf::from("/tmp/dummy.qcow2"), DiskFormat::Qcow2, true),
        None,
        #[cfg(target_os = "linux")]
        None,
    );
    let bx_legacy = make_box_impl(
        &tmp2,
        BoxStatus::Running,
        BoxOptions::default(),
        Some(live_legacy),
    );
    let legacy = bx_legacy
        .runner_network_throttle_metrics()
        .await
        .expect("legacy throttle metrics");
    assert_eq!(legacy, crate::metrics::NetworkThrottleMetrics::default());

    server.abort();
    server2.abort();
}
