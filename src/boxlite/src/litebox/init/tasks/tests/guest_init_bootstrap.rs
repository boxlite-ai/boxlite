use super::tests::{VersionedGuest, bootstrap_for_version_gate, guest_with_bootstrap};
use super::*;
use std::sync::Arc;

#[derive(Clone)]
struct LegacyStartGuest {
    inner: VersionedGuest,
    container_start_calls: Arc<std::sync::Mutex<usize>>,
}

#[tonic::async_trait]
impl boxlite_shared::Guest for LegacyStartGuest {
    async fn bootstrap(
        &self,
        request: tonic::Request<GuestBootstrapRequest>,
    ) -> Result<tonic::Response<boxlite_shared::GuestBootstrapResponse>, tonic::Status> {
        self.inner.bootstrap(request).await
    }

    async fn init(
        &self,
        request: tonic::Request<boxlite_shared::GuestInitRequest>,
    ) -> Result<tonic::Response<boxlite_shared::GuestInitResponse>, tonic::Status> {
        self.inner.init(request).await
    }

    async fn ping(
        &self,
        request: tonic::Request<boxlite_shared::PingRequest>,
    ) -> Result<tonic::Response<boxlite_shared::PingResponse>, tonic::Status> {
        self.inner.ping(request).await
    }

    async fn sync_clock(
        &self,
        request: tonic::Request<boxlite_shared::SyncClockRequest>,
    ) -> Result<tonic::Response<boxlite_shared::SyncClockResponse>, tonic::Status> {
        self.inner.sync_clock(request).await
    }

    async fn shutdown(
        &self,
        request: tonic::Request<boxlite_shared::ShutdownRequest>,
    ) -> Result<tonic::Response<boxlite_shared::ShutdownResponse>, tonic::Status> {
        self.inner.shutdown(request).await
    }

    async fn quiesce(
        &self,
        request: tonic::Request<boxlite_shared::QuiesceRequest>,
    ) -> Result<tonic::Response<boxlite_shared::QuiesceResponse>, tonic::Status> {
        self.inner.quiesce(request).await
    }

    async fn thaw(
        &self,
        request: tonic::Request<boxlite_shared::ThawRequest>,
    ) -> Result<tonic::Response<boxlite_shared::ThawResponse>, tonic::Status> {
        self.inner.thaw(request).await
    }

    async fn cpu_resources(
        &self,
        _: tonic::Request<boxlite_shared::CpuResourcesRequest>,
    ) -> Result<tonic::Response<boxlite_shared::CpuResourcesResponse>, tonic::Status> {
        Err(tonic::Status::unimplemented("CPU resources"))
    }

    async fn set_online_cpus(
        &self,
        _: tonic::Request<boxlite_shared::SetOnlineCpusRequest>,
    ) -> Result<tonic::Response<boxlite_shared::SetOnlineCpusResponse>, tonic::Status> {
        Err(tonic::Status::unimplemented("unused"))
    }

    async fn memory_observation(
        &self,
        request: tonic::Request<boxlite_shared::MemoryObservationRequest>,
    ) -> Result<tonic::Response<boxlite_shared::MemoryObservationResponse>, tonic::Status> {
        self.inner.memory_observation(request).await
    }

    async fn set_container_memory_limit(
        &self,
        request: tonic::Request<boxlite_shared::SetContainerMemoryLimitRequest>,
    ) -> Result<tonic::Response<boxlite_shared::SetContainerMemoryLimitResponse>, tonic::Status>
    {
        self.inner.set_container_memory_limit(request).await
    }

    async fn resize_filesystem(
        &self,
        request: tonic::Request<boxlite_shared::ResizeFilesystemRequest>,
    ) -> Result<tonic::Response<boxlite_shared::ResizeFilesystemResponse>, tonic::Status> {
        self.inner.resize_filesystem(request).await
    }

    async fn get_metrics(
        &self,
        request: tonic::Request<boxlite_shared::GetMetricsRequest>,
    ) -> Result<tonic::Response<boxlite_shared::GetMetricsResponse>, tonic::Status> {
        self.inner.get_metrics(request).await
    }
}

#[tonic::async_trait]
impl boxlite_shared::Container for LegacyStartGuest {
    async fn init(
        &self,
        request: tonic::Request<boxlite_shared::ContainerInitRequest>,
    ) -> Result<tonic::Response<boxlite_shared::ContainerInitResponse>, tonic::Status> {
        self.inner.init(request).await
    }

    async fn start(
        &self,
        request: tonic::Request<boxlite_shared::ContainerStartRequest>,
    ) -> Result<tonic::Response<boxlite_shared::ContainerStartResponse>, tonic::Status> {
        *self.container_start_calls.lock().unwrap() += 1;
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
        request: tonic::Request<boxlite_shared::ContainerMountRequest>,
    ) -> Result<tonic::Response<boxlite_shared::ContainerMountResponse>, tonic::Status> {
        self.inner.mount(request).await
    }

    async fn detach(
        &self,
        request: tonic::Request<boxlite_shared::ContainerDetachRequest>,
    ) -> Result<tonic::Response<boxlite_shared::ContainerDetachResponse>, tonic::Status> {
        self.inner.detach(request).await
    }

    async fn post_restore(
        &self,
        request: tonic::Request<boxlite_shared::ContainerPostRestoreRequest>,
    ) -> Result<tonic::Response<boxlite_shared::ContainerPostRestoreResponse>, tonic::Status> {
        self.inner.post_restore(request).await
    }
}

async fn run_with_legacy_start_guest(
    auto_start: bool,
    detach: bool,
    shutdown_token: CancellationToken,
) -> (BoxliteResult<GuestInitOutcome>, LegacyStartGuest) {
    let guest = LegacyStartGuest {
        inner: guest_with_bootstrap("0.14.0", true, tonic::Code::Unimplemented),
        container_start_calls: Arc::default(),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let peer = guest.clone();
    let server = tokio::spawn(async move {
        tonic::transport::Server::builder()
            .add_service(boxlite_shared::GuestServer::new(peer.clone()))
            .add_service(boxlite_shared::ContainerServer::new(peer))
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener))
            .await
            .unwrap();
    });

    let guest_session =
        crate::portal::GuestSession::new(boxlite_shared::BoxTransport::tcp(addr.port()));
    let result = match guest_session.guest().await {
        Ok(guest_interface) => {
            run_guest_init_with_interface(
                guest_session,
                guest_interface,
                bootstrap_for_version_gate(),
                auto_start,
                detach,
                &shutdown_token,
            )
            .await
        }
        Err(err) => Err(err),
    };
    server.abort();
    (result, guest)
}

#[tokio::test]
async fn legacy_bootstrap_fallback_auto_starts_container_and_respects_cancellation() {
    let (result, served) = run_with_legacy_start_guest(true, true, CancellationToken::new()).await;
    let outcome = result.expect("legacy detached auto_start fallback must succeed");
    assert!(
        outcome.started,
        "legacy fallback with auto_start=true and detach=true must report started=true"
    );
    assert_eq!(
        (
            *served.inner.guest_init_calls.lock().unwrap(),
            *served.inner.container_init_calls.lock().unwrap(),
            *served.container_start_calls.lock().unwrap(),
        ),
        (1, 1, 1),
        "legacy fallback with auto_start=true and detach=true must call Container.Start"
    );

    let (result, served) = run_with_legacy_start_guest(true, false, CancellationToken::new()).await;
    let outcome = result.expect("legacy non-detached auto_start fallback must succeed");
    assert!(
        !outcome.started,
        "legacy fallback with auto_start=true and detach=false must report started=false"
    );
    assert_eq!(
        *served.container_start_calls.lock().unwrap(),
        0,
        "legacy fallback with auto_start=true and detach=false must not call Container.Start"
    );

    let (result, served) = run_with_legacy_start_guest(false, true, CancellationToken::new()).await;
    let outcome = result.expect("legacy non-auto-start fallback must succeed");
    assert!(!outcome.started);
    assert_eq!(
        *served.container_start_calls.lock().unwrap(),
        0,
        "legacy fallback with auto_start=false must not call Container.Start"
    );

    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let (result, served) = run_with_legacy_start_guest(true, true, cancelled).await;
    assert!(
        matches!(result, Err(BoxliteError::Stopped(_))),
        "cancelled token must abort legacy fallback with Stopped: {result:?}"
    );
    assert_eq!(
        *served.container_start_calls.lock().unwrap(),
        0,
        "cancelled token must not call Container.Start"
    );
}

#[derive(Clone)]
struct HangingPingGuest {
    inner: VersionedGuest,
    ping_entered: Arc<tokio::sync::Notify>,
}

#[tonic::async_trait]
impl boxlite_shared::Guest for HangingPingGuest {
    async fn bootstrap(
        &self,
        request: tonic::Request<GuestBootstrapRequest>,
    ) -> Result<tonic::Response<boxlite_shared::GuestBootstrapResponse>, tonic::Status> {
        self.inner.bootstrap(request).await
    }

    async fn init(
        &self,
        request: tonic::Request<boxlite_shared::GuestInitRequest>,
    ) -> Result<tonic::Response<boxlite_shared::GuestInitResponse>, tonic::Status> {
        self.inner.init(request).await
    }

    async fn ping(
        &self,
        _: tonic::Request<boxlite_shared::PingRequest>,
    ) -> Result<tonic::Response<boxlite_shared::PingResponse>, tonic::Status> {
        self.ping_entered.notify_one();
        std::future::pending::<()>().await;
        unreachable!()
    }

    async fn sync_clock(
        &self,
        request: tonic::Request<boxlite_shared::SyncClockRequest>,
    ) -> Result<tonic::Response<boxlite_shared::SyncClockResponse>, tonic::Status> {
        self.inner.sync_clock(request).await
    }

    async fn shutdown(
        &self,
        request: tonic::Request<boxlite_shared::ShutdownRequest>,
    ) -> Result<tonic::Response<boxlite_shared::ShutdownResponse>, tonic::Status> {
        self.inner.shutdown(request).await
    }

    async fn quiesce(
        &self,
        request: tonic::Request<boxlite_shared::QuiesceRequest>,
    ) -> Result<tonic::Response<boxlite_shared::QuiesceResponse>, tonic::Status> {
        self.inner.quiesce(request).await
    }

    async fn thaw(
        &self,
        request: tonic::Request<boxlite_shared::ThawRequest>,
    ) -> Result<tonic::Response<boxlite_shared::ThawResponse>, tonic::Status> {
        self.inner.thaw(request).await
    }

    async fn cpu_resources(
        &self,
        _: tonic::Request<boxlite_shared::CpuResourcesRequest>,
    ) -> Result<tonic::Response<boxlite_shared::CpuResourcesResponse>, tonic::Status> {
        Err(tonic::Status::unimplemented("CPU resources"))
    }

    async fn set_online_cpus(
        &self,
        _: tonic::Request<boxlite_shared::SetOnlineCpusRequest>,
    ) -> Result<tonic::Response<boxlite_shared::SetOnlineCpusResponse>, tonic::Status> {
        Err(tonic::Status::unimplemented("unused"))
    }

    async fn memory_observation(
        &self,
        request: tonic::Request<boxlite_shared::MemoryObservationRequest>,
    ) -> Result<tonic::Response<boxlite_shared::MemoryObservationResponse>, tonic::Status> {
        self.inner.memory_observation(request).await
    }

    async fn set_container_memory_limit(
        &self,
        request: tonic::Request<boxlite_shared::SetContainerMemoryLimitRequest>,
    ) -> Result<tonic::Response<boxlite_shared::SetContainerMemoryLimitResponse>, tonic::Status>
    {
        self.inner.set_container_memory_limit(request).await
    }

    async fn resize_filesystem(
        &self,
        request: tonic::Request<boxlite_shared::ResizeFilesystemRequest>,
    ) -> Result<tonic::Response<boxlite_shared::ResizeFilesystemResponse>, tonic::Status> {
        self.inner.resize_filesystem(request).await
    }

    async fn get_metrics(
        &self,
        request: tonic::Request<boxlite_shared::GetMetricsRequest>,
    ) -> Result<tonic::Response<boxlite_shared::GetMetricsResponse>, tonic::Status> {
        self.inner.get_metrics(request).await
    }
}

#[tokio::test]
async fn cancellation_during_hung_ping_probe_returns_stopped_immediately() {
    let ping_entered = Arc::new(tokio::sync::Notify::new());
    let guest = HangingPingGuest {
        inner: guest_with_bootstrap("0.14.0", true, tonic::Code::Unimplemented),
        ping_entered: Arc::clone(&ping_entered),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        tonic::transport::Server::builder()
            .add_service(boxlite_shared::GuestServer::new(guest))
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener))
            .await
            .unwrap();
    });

    let guest_session =
        crate::portal::GuestSession::new(boxlite_shared::BoxTransport::tcp(addr.port()));
    let guest_interface = guest_session.guest().await.unwrap();
    let shutdown_token = CancellationToken::new();
    let task_token = shutdown_token.clone();

    let handle = tokio::spawn(async move {
        run_guest_init_with_interface(
            guest_session,
            guest_interface,
            bootstrap_for_version_gate(),
            true,
            true,
            &task_token,
        )
        .await
    });

    ping_entered.notified().await;
    shutdown_token.cancel();

    let result = tokio::time::timeout(std::time::Duration::from_secs(2), handle)
        .await
        .expect("cancelling during hung Ping must not time out")
        .expect("guest init task must not panic");
    assert!(
        matches!(result, Err(BoxliteError::Stopped(_))),
        "cancelling during hung Ping must return Err(Stopped): {result:?}"
    );
    server.abort();
}
