use super::GuestInterface;
use boxlite_shared::errors::BoxliteError;
use std::sync::{Arc, Mutex};
use tonic::transport::Channel;
use tonic::{Request, Response, Status};

type Reply = Result<boxlite_shared::GetMetricsResponse, Status>;

struct MockGuest {
    reply: Arc<Mutex<Reply>>,
    last_container_id: Arc<Mutex<Option<Option<String>>>>,
}

#[tonic::async_trait]
impl boxlite_shared::Guest for MockGuest {
    async fn bootstrap(
        &self,
        _: Request<boxlite_shared::GuestBootstrapRequest>,
    ) -> Result<Response<boxlite_shared::GuestBootstrapResponse>, Status> {
        Err(Status::unimplemented("unused"))
    }
    async fn init(
        &self,
        _: Request<boxlite_shared::GuestInitRequest>,
    ) -> Result<Response<boxlite_shared::GuestInitResponse>, Status> {
        Err(Status::unimplemented("unused"))
    }
    async fn ping(
        &self,
        _: Request<boxlite_shared::PingRequest>,
    ) -> Result<Response<boxlite_shared::PingResponse>, Status> {
        Err(Status::unimplemented("unused"))
    }
    async fn shutdown(
        &self,
        _: Request<boxlite_shared::ShutdownRequest>,
    ) -> Result<Response<boxlite_shared::ShutdownResponse>, Status> {
        Err(Status::unimplemented("unused"))
    }
    async fn quiesce(
        &self,
        _: Request<boxlite_shared::QuiesceRequest>,
    ) -> Result<Response<boxlite_shared::QuiesceResponse>, Status> {
        Err(Status::unimplemented("unused"))
    }
    async fn thaw(
        &self,
        _: Request<boxlite_shared::ThawRequest>,
    ) -> Result<Response<boxlite_shared::ThawResponse>, Status> {
        Err(Status::unimplemented("unused"))
    }
    async fn sync_clock(
        &self,
        _: Request<boxlite_shared::SyncClockRequest>,
    ) -> Result<Response<boxlite_shared::SyncClockResponse>, Status> {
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
    async fn resize_filesystem(
        &self,
        _: Request<boxlite_shared::ResizeFilesystemRequest>,
    ) -> Result<Response<boxlite_shared::ResizeFilesystemResponse>, Status> {
        Err(Status::unimplemented("unused"))
    }
    async fn get_metrics(
        &self,
        request: Request<boxlite_shared::GetMetricsRequest>,
    ) -> Result<Response<boxlite_shared::GetMetricsResponse>, Status> {
        *self.last_container_id.lock().unwrap() = Some(request.into_inner().container_id);
        self.reply.lock().unwrap().clone().map(Response::new)
    }
}

#[tokio::test]
async fn get_metrics_handles_responses_and_status_codes() {
    let reply = Arc::new(Mutex::new(Ok(boxlite_shared::GetMetricsResponse {
        memory_used_bytes: Some(128 << 20),
        memory_total_bytes: Some(512 << 20),
        ..Default::default()
    })));
    let last_container_id = Arc::new(Mutex::new(None));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let svc = MockGuest {
        reply: Arc::clone(&reply),
        last_container_id: Arc::clone(&last_container_id),
    };
    let server = tokio::spawn(async move {
        tonic::transport::Server::builder()
            .add_service(boxlite_shared::GuestServer::new(svc))
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener))
            .await
            .unwrap();
    });

    let channel = Channel::from_shared(format!("http://{addr}"))
        .unwrap()
        .connect()
        .await
        .unwrap();
    let mut guest = GuestInterface::new(channel);

    let metrics = guest
        .get_metrics(Some("container-1".into()))
        .await
        .unwrap()
        .expect("populated metrics");
    assert_eq!(metrics.memory_used_bytes, Some(128 << 20));
    assert_eq!(
        *last_container_id.lock().unwrap(),
        Some(Some("container-1".to_string()))
    );

    *reply.lock().unwrap() = Err(Status::unimplemented("legacy guest"));
    assert!(guest.get_metrics(None).await.unwrap().is_none());

    *reply.lock().unwrap() = Err(Status::internal("boom"));
    assert!(matches!(
        guest.get_metrics(None).await,
        Err(BoxliteError::Engine(_))
    ));

    server.abort();
}
