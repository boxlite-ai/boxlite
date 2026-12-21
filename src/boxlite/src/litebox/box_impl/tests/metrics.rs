//! Unit tests for BoxImpl::metrics() collection, CPU delta normalization,
//! non-waking state checks, legacy guest degradation, and gvproxy stats mapping.

use super::*;
use crate::disk::DiskFormat;
use crate::net::{
    BoxInternalTunnel, DnsZoneSpec, Forward, NetworkBackendSpec, NetworkBackendStats,
    TransportProtocol,
};
use crate::runtime::options::BoxliteOptions;
use crate::runtime::rt_impl::RuntimeImpl;
use crate::runtime::types::{BoxState, BoxStatus, ContainerID};
use crate::{ResourceLimits, SecurityOptions};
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
}

impl MockMetricsGuest {
    fn new(responses: Vec<Result<GetMetricsResponse, Status>>) -> Self {
        Self {
            responses: Arc::new(Mutex::new(responses.into())),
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
    async fn get_metrics(
        &self,
        _: Request<GetMetricsRequest>,
    ) -> Result<Response<GetMetricsResponse>, Status> {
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
            allow_net: vec![],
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

#[test]
fn compute_cpu_percent_handles_fractional_idle_rollback_and_out_of_order() {
    let baseline = Mutex::new(None);

    // First sample stores baseline and returns None.
    assert_eq!(
        compute_cpu_percent(&baseline, Some(100_000), 1_000_000_000, Some(0.5)),
        None
    );

    // 0.5 cores using 62,500 usec over 250 ms = 50.0%.
    let pct = compute_cpu_percent(&baseline, Some(162_500), 1_250_000_000, Some(0.5)).unwrap();
    assert!((pct - 50.0).abs() < 0.01, "got {pct}");

    // Valid zero delta yields Some(0.0), not None.
    assert_eq!(
        compute_cpu_percent(&baseline, Some(162_500), 1_500_000_000, Some(0.5)),
        Some(0.0)
    );

    // Out-of-order / older timestamp is ignored without clobbering newer baseline.
    assert_eq!(
        compute_cpu_percent(&baseline, Some(150_000), 1_400_000_000, Some(0.5)),
        None
    );
    assert_eq!(baseline.lock().unwrap().monotonic_ns, 1_500_000_000);

    // Missing usage does not clobber baseline.
    assert_eq!(
        compute_cpu_percent(&baseline, None, 1_600_000_000, Some(0.5)),
        None
    );
    assert_eq!(baseline.lock().unwrap().monotonic_ns, 1_500_000_000);

    // Counter rollback yields None and resets baseline to new value.
    assert_eq!(
        compute_cpu_percent(&baseline, Some(10_000), 1_750_000_000, Some(0.5)),
        None
    );
    assert_eq!(baseline.lock().unwrap().usage_usec, 10_000);

    // Subsequent sample after rollback succeeds and clamps to 100.0.
    let clamped = compute_cpu_percent(&baseline, Some(900_000), 2_000_000_000, Some(0.5)).unwrap();
    assert_eq!(clamped, 100.0);
}

#[test]
fn effective_cpu_cores_prefers_guest_quota_then_fractional_options() {
    let resp = GetMetricsResponse {
        cpu_quota_us: Some(50_000),
        cpu_period_us: Some(100_000),
        cpu_count: 2,
        ..Default::default()
    };
    let opts = BoxOptions {
        cpus: Some(2.0),
        ..Default::default()
    };
    assert_eq!(effective_cpu_cores(&resp, &opts), Some(0.5));

    // When guest quota is unset ("max"), use host fractional cpus + legacy max_cpu_time cap.
    let unlimited = GetMetricsResponse {
        cpu_quota_us: None,
        cpu_period_us: Some(100_000),
        cpu_count: 2,
        ..Default::default()
    };
    let mut capped = BoxOptions {
        cpus: Some(2.0),
        ..Default::default()
    };
    capped.advanced.security = SecurityOptions {
        resource_limits: ResourceLimits {
            max_cpu_time: Some(1),
            ..Default::default()
        },
        ..Default::default()
    };
    assert_eq!(effective_cpu_cores(&unlimited, &capped), Some(1.0));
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
async fn metrics_combines_guest_rpc_and_gvproxy_stats_and_computes_cpu_delta() {
    let guest = MockMetricsGuest::new(vec![
        Ok(GetMetricsResponse {
            cpu_usage_usec: Some(100_000),
            cpu_quota_us: Some(50_000),
            cpu_period_us: Some(100_000),
            cpu_count: 1,
            memory_used_bytes: Some(48 * 1024 * 1024),
            memory_total_bytes: Some(512 * 1024 * 1024),
            disk_used_bytes: Some(100 * 1024 * 1024),
            disk_total_bytes: Some(1024 * 1024 * 1024),
            collected_at_monotonic_ns: 1_000_000_000,
        }),
        Ok(GetMetricsResponse {
            cpu_usage_usec: Some(162_500),
            cpu_quota_us: Some(50_000),
            cpu_period_us: Some(100_000),
            cpu_count: 1,
            memory_used_bytes: Some(50 * 1024 * 1024),
            memory_total_bytes: Some(512 * 1024 * 1024),
            disk_used_bytes: Some(100 * 1024 * 1024),
            disk_total_bytes: Some(1024 * 1024 * 1024),
            collected_at_monotonic_ns: 1_250_000_000,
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
    let cpu = second.cpu_percent.expect("second read computes cpu delta");
    assert!((cpu - 50.0).abs() < 0.01, "expected ~50%, got {cpu}");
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
        cpu_usage_usec: Some(10_000),
        cpu_quota_us: None,
        cpu_period_us: None,
        cpu_count: 1,
        memory_used_bytes: Some(32 * 1024 * 1024),
        memory_total_bytes: Some(512 * 1024 * 1024),
        disk_used_bytes: None,
        disk_total_bytes: None,
        collected_at_monotonic_ns: 500_000_000,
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
async fn reset_cpu_baseline_prevents_computing_rate_across_pause() {
    let guest = MockMetricsGuest::new(vec![
        Ok(GetMetricsResponse {
            cpu_usage_usec: Some(100_000),
            cpu_quota_us: Some(100_000),
            cpu_period_us: Some(100_000),
            cpu_count: 1,
            collected_at_monotonic_ns: 1_000_000_000,
            ..Default::default()
        }),
        Ok(GetMetricsResponse {
            cpu_usage_usec: Some(200_000),
            cpu_quota_us: Some(100_000),
            cpu_period_us: Some(100_000),
            cpu_count: 1,
            collected_at_monotonic_ns: 2_000_000_000,
            ..Default::default()
        }),
        Ok(GetMetricsResponse {
            cpu_usage_usec: Some(300_000),
            cpu_quota_us: Some(100_000),
            cpu_period_us: Some(100_000),
            cpu_count: 1,
            collected_at_monotonic_ns: 2_500_000_000,
            ..Default::default()
        }),
    ]);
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

    // Initial sample establishes a baseline.
    assert_eq!(bx.metrics().await.unwrap().cpu_percent, None);

    // Simulate pause/resume resetting the baseline.
    bx.reset_cpu_baseline();

    // First sample after resume re-establishes baseline instead of diffing across the pause.
    assert_eq!(bx.metrics().await.unwrap().cpu_percent, None);

    // Next sample computes a clean post-resume rate (100_000 usec / 500 ms = 20.0%).
    let post_resume = bx.metrics().await.unwrap().cpu_percent.unwrap();
    assert!(
        (post_resume - 20.0).abs() < 0.01,
        "expected ~20.0%, got {post_resume}"
    );

    server.abort();
}
