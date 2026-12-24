//! Guest service interface.

use super::container::{ContainerInterface, map_container_init_status};
use boxlite_shared::{
    BlockDeviceSource, BoxliteError, BoxliteResult, Filesystem, GuestBootstrapRequest,
    GuestBootstrapResponse, GuestClient, GuestInitRequest, NetworkInit, PingRequest,
    QuiesceRequest, ShutdownRequest, SyncClockRequest, ThawRequest, VirtiofsSource, Volume,
    guest_init_response,
};
use tonic::transport::Channel;

struct BootstrapInfo {
    version: String,
    safe_managed_volume_sub_path: bool,
    records_boot_mounts: Option<bool>,
}

/// Guest service interface.
pub struct GuestInterface {
    client: GuestClient<Channel>,
    // Only used during bootstrap; health checks always issue a fresh RPC.
    bootstrap_info: Option<BootstrapInfo>,
}

impl GuestInterface {
    /// Create from a channel.
    pub fn new(channel: Channel) -> Self {
        Self {
            client: GuestClient::new(channel),
            bootstrap_info: None,
        }
    }

    /// Initialize guest environment.
    ///
    /// This must be called first after connection, before Container.Init.
    /// Sets up volumes (virtiofs + block devices) and network.
    pub async fn init(&mut self, request: GuestInitRequest) -> BoxliteResult<()> {
        tracing::debug!("Sending GuestInit request");
        let response = self.client.init(request).await?.into_inner();

        match response.result {
            Some(guest_init_response::Result::Success(_)) => {
                tracing::debug!("Guest initialized");
                Ok(())
            }
            Some(guest_init_response::Result::Error(err)) => {
                tracing::error!("Guest init failed: {}", err.reason);
                Err(BoxliteError::Internal(format!(
                    "Guest init failed: {}",
                    err.reason
                )))
            }
            None => Err(BoxliteError::Internal(
                "GuestInit response missing result".to_string(),
            )),
        }
    }

    /// `None` means the peer predates Bootstrap; no initialization was performed.
    pub async fn bootstrap(
        &mut self,
        request: GuestBootstrapRequest,
    ) -> BoxliteResult<Option<bool>> {
        let container_id = request
            .container_init
            .as_ref()
            .map(|init| init.container_id.clone())
            .unwrap_or_default();
        match self.client.bootstrap(request).await {
            Ok(response) => {
                let response = response.into_inner();
                let records_boot_mounts = self
                    .bootstrap_info
                    .as_ref()
                    .and_then(|info| info.records_boot_mounts);
                self.bootstrap_info = Some(BootstrapInfo {
                    version: response.guest_version.clone(),
                    safe_managed_volume_sub_path: response.safe_volume_sub_path,
                    records_boot_mounts,
                });
                Self::decode_bootstrap_response(&container_id, response).map(Some)
            }
            Err(status) if status.code() == tonic::Code::Unimplemented => Ok(None),
            Err(status) => Err(map_container_init_status(status)),
        }
    }

    fn decode_bootstrap_response(
        container_id: &str,
        response: GuestBootstrapResponse,
    ) -> BoxliteResult<bool> {
        if let Some(init) = response.container_init {
            ContainerInterface::decode_init_response(container_id, init)?;
        } else if response.error.is_empty() {
            return Err(BoxliteError::Internal(
                "Guest.Bootstrap response missing container_init".into(),
            ));
        }
        if !response.error.is_empty() {
            return Err(BoxliteError::Internal(response.error));
        }
        Ok(response.started)
    }

    /// Ping the guest (health check).
    #[allow(dead_code)] // API method for future health checks
    pub async fn ping(&mut self) -> BoxliteResult<()> {
        let _response = self.client.ping(PingRequest {}).await?;
        Ok(())
    }

    async fn bootstrap_info(&mut self) -> BoxliteResult<&BootstrapInfo> {
        if self.bootstrap_info.is_none() {
            let response = self.client.ping(PingRequest {}).await?.into_inner();
            self.bootstrap_info = Some(BootstrapInfo {
                version: response.version,
                safe_managed_volume_sub_path: response.safe_managed_volume_sub_path,
                records_boot_mounts: Some(response.records_boot_mounts),
            });
        }
        Ok(self
            .bootstrap_info
            .as_ref()
            .expect("bootstrap info populated"))
    }

    /// Fail before initialization if the guest predates a required field.
    ///
    /// A guest built before the field existed decodes it as an unknown proto
    /// field and drops it, so the request would appear to succeed while the
    /// setting was never applied. The guest reports its own build version;
    /// gate on that instead of letting the request through.
    pub async fn require_min_version(&mut self, minimum: GuestVersion) -> BoxliteResult<()> {
        ensure_guest_version(&self.bootstrap_info().await?.version, minimum)
    }

    /// Fail before initialization if the guest cannot pin managed-volume subdirectories.
    pub async fn require_safe_volume_sub_path(&mut self) -> BoxliteResult<()> {
        if self.bootstrap_info().await?.safe_managed_volume_sub_path {
            return Ok(());
        }
        Err(BoxliteError::Unsupported(
            "guest does not support safe managed-volume sub_path mounts; recreate the box with the current runtime"
                .into(),
        ))
    }

    /// Fail before initialization if the guest cannot record the mounts the
    /// container runtime makes for declared directories. A directory added at
    /// runtime needs its record, or an online removal could not select it.
    pub async fn require_boot_mount_records(&mut self) -> BoxliteResult<()> {
        let records_boot_mounts = match self
            .bootstrap_info
            .as_ref()
            .and_then(|info| info.records_boot_mounts)
        {
            Some(records) => records,
            None => {
                let response = self.client.ping(PingRequest {}).await?.into_inner();
                let records = response.records_boot_mounts;
                self.bootstrap_info = Some(BootstrapInfo {
                    version: response.version,
                    safe_managed_volume_sub_path: response.safe_managed_volume_sub_path,
                    records_boot_mounts: Some(records),
                });
                records
            }
        };
        if records_boot_mounts {
            return Ok(());
        }
        Err(BoxliteError::Unsupported(
            "the guest cannot record the mounts of declared directories, which a directory added at runtime \
             needs; update the box's guest agent and kernel, or remove those directories"
                .into(),
        ))
    }

    /// Shutdown the guest agent.
    pub async fn shutdown(&mut self) -> BoxliteResult<()> {
        let _response = self.client.shutdown(ShutdownRequest {}).await?;
        Ok(())
    }

    /// Quiesce guest filesystems (FIFREEZE).
    ///
    /// Flushes dirty pages and blocks new writes atomically.
    /// Returns the number of filesystems frozen.
    pub async fn quiesce(&mut self) -> BoxliteResult<u32> {
        let response = self.client.quiesce(QuiesceRequest {}).await?.into_inner();
        Ok(response.frozen_count)
    }

    /// Thaw guest filesystems (FITHAW).
    ///
    /// Unblocks writes on filesystems frozen by the last quiesce call.
    /// Returns the number of filesystems thawed.
    pub async fn thaw(&mut self) -> BoxliteResult<u32> {
        let response = self.client.thaw(ThawRequest {}).await?.into_inner();
        Ok(response.thawed_count)
    }

    /// Correct CLOCK_REALTIME from UTC sampled by the host just before sending.
    ///
    /// The Linux/native shim pushes initially and checks every 2s, pushing on
    /// a >=6s check gap, >=60s since success, no success, or host clock rollback.
    /// It survives detached creator exit and needs no D-Bus. This host-only
    /// operation leaves the RTC and monotonic clock unchanged.
    /// Success means absolute drift <=100ms (no adjustment) or an accepted
    /// clock setting in either direction; 100ms is not a precision guarantee.
    /// Invalid timestamps, clock-read/set failures, and an agent without this
    /// method surface as errors.
    pub async fn sync_clock(&mut self, unix_sec: i64, nanos: i32) -> BoxliteResult<()> {
        let _response = self
            .client
            .sync_clock(SyncClockRequest { unix_sec, nanos })
            .await?;
        Ok(())
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub(crate) async fn managed_memory_bytes(&mut self, qualify: bool) -> BoxliteResult<u64> {
        let observation = self
            .client
            .memory_observation(boxlite_shared::MemoryObservationRequest { qualify })
            .await
            .map_err(|error| match error.code() {
                tonic::Code::Unimplemented | tonic::Code::FailedPrecondition => {
                    BoxliteError::Unsupported(format!(
                        "guest cannot observe hotplug memory: {error}"
                    ))
                }
                _ => BoxliteError::Engine(format!("guest memory observation failed: {error}")),
            })?
            .into_inner();
        if observation.version != 2 || observation.managed_bytes == 0 {
            return Err(BoxliteError::Unsupported(
                "guest does not support memory resize protocol v2".into(),
            ));
        }
        Ok(observation.managed_bytes)
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub(crate) async fn set_container_memory_limit(
        &mut self,
        container_id: &str,
        memory_limit_bytes: u64,
    ) -> BoxliteResult<()> {
        self.client
            .set_container_memory_limit(boxlite_shared::SetContainerMemoryLimitRequest {
                container_id: container_id.to_string(),
                memory_limit_bytes,
            })
            .await
            .map_err(|error| match error.code() {
                tonic::Code::Unimplemented | tonic::Code::FailedPrecondition => {
                    BoxliteError::Unsupported(format!(
                        "guest cannot update container memory limit: {error}"
                    ))
                }
                tonic::Code::InvalidArgument => BoxliteError::InvalidArgument(format!(
                    "invalid container memory limit request: {error}"
                )),
                _ => BoxliteError::Engine(format!(
                    "guest container memory limit update failed: {error}"
                )),
            })?;
        Ok(())
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub(crate) async fn cpu_resources(
        &mut self,
        id: &str,
        online_count: u32,
        quota_us: u64,
    ) -> BoxliteResult<()> {
        let response = self
            .client
            .cpu_resources(boxlite_shared::CpuResourcesRequest {
                container_id: id.into(),
                online_count,
                quota_us,
            })
            .await
            .map_err(|err| BoxliteError::Engine(format!("guest CPU resize failed: {err}")))?
            .into_inner();
        if !response.online.into_iter().eq(0..online_count) {
            return Err(BoxliteError::Engine(
                "guest did not confirm the requested CPUs".into(),
            ));
        }
        Ok(())
    }

    /// Fill the container root disk after the kernel observes its new capacity.
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub(crate) async fn resize_filesystem(&mut self, minimum_bytes: u64) -> BoxliteResult<()> {
        self.client
            .resize_filesystem(boxlite_shared::ResizeFilesystemRequest {
                device: "/dev/vda".into(),
                minimum_bytes,
            })
            .await
            .map_err(|error| {
                if error.code() == tonic::Code::Unimplemented {
                    BoxliteError::Unsupported(
                        "guest has no filesystem resize RPC; restart with the current runtime"
                            .into(),
                    )
                } else {
                    BoxliteError::Engine(format!("guest filesystem resize failed: {error}"))
                }
            })?;
        Ok(())
    }

    /// Sample guest resource metrics.
    ///
    /// Returns `Ok(None)` when the guest predates `GetMetrics` (`UNIMPLEMENTED`).
    pub async fn get_metrics(
        &mut self,
        container_id: Option<String>,
    ) -> BoxliteResult<Option<boxlite_shared::GetMetricsResponse>> {
        match self
            .client
            .get_metrics(boxlite_shared::GetMetricsRequest { container_id })
            .await
        {
            Ok(response) => Ok(Some(response.into_inner())),
            Err(status) if status.code() == tonic::Code::Unimplemented => Ok(None),
            Err(status) => Err(BoxliteError::Engine(format!(
                "guest GetMetrics RPC failed: {status}"
            ))),
        }
    }
}

impl From<GuestInitConfig> for GuestInitRequest {
    fn from(config: GuestInitConfig) -> Self {
        Self {
            volumes: config.volumes.into_iter().map(|v| v.into_proto()).collect(),
            network: config.network.map(|n| NetworkInit {
                interface: n.interface,
                ip: n.ip,
                gateway: n.gateway,
            }),
        }
    }
}

/// A guest agent version as `(major, minor, patch)`.
pub type GuestVersion = (u32, u32, u32);

/// Parse the `major.minor.patch` core of a guest version.
///
/// Any pre-release or build suffix is ignored, so a `0.9.8-rc1` guest counts
/// as 0.9.8: it is built from the tree that carries the field. Anything that
/// does not parse yields `None` and is rejected by the caller.
fn parse_guest_version(version: &str) -> Option<GuestVersion> {
    let mut parts = version.split(['-', '+']).next()?.split('.');
    let mut next = || parts.next()?.parse::<u32>().ok();
    let parsed = (next()?, next()?, next()?);
    parts.next().is_none().then_some(parsed)
}

pub(crate) fn ensure_guest_version(version: &str, minimum: GuestVersion) -> BoxliteResult<()> {
    let (major, minor, patch) = minimum;
    let Some(reported) = parse_guest_version(version) else {
        return Err(BoxliteError::Unsupported(format!(
            "guest reported an unrecognized version '{version}'; {major}.{minor}.{patch} or newer is required"
        )));
    };

    if reported >= minimum {
        return Ok(());
    }

    Err(BoxliteError::Unsupported(format!(
        "guest {version} is older than the required {major}.{minor}.{patch}; recreate the box with the current runtime"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINIMUM: GuestVersion = (0, 9, 8);

    #[test]
    fn aggregate_mount_identity_survives_proto_conversion() {
        let config = VolumeConfig::Virtiofs {
            tag: "BoxLiteShared".into(),
            device_tag: "boxlite".into(),
            export_key: "shared".into(),
            mount_point: String::new(),
            read_only: true,
            container_id: None,
        };
        let encoded = config.into_proto();
        let Some(boxlite_shared::volume::Source::Virtiofs(fs)) = encoded.source else {
            panic!("filesystem source")
        };
        assert_eq!(fs.tag, "BoxLiteShared");
        assert_eq!(fs.device_tag, "boxlite");
        assert_eq!(fs.export_key, "shared");
        assert!(fs.read_only);
        let legacy = VolumeConfig::virtiofs("BoxLiteShared", "", false, None).into_proto();
        let Some(boxlite_shared::volume::Source::Virtiofs(fs)) = legacy.source else {
            panic!("filesystem source")
        };
        assert!(fs.device_tag.is_empty() && fs.export_key.is_empty());
    }

    #[test]
    fn guest_older_than_the_minimum_is_rejected() {
        for version in ["0.9.7", "0.8.9", "0.9.7-rc1"] {
            let error = ensure_guest_version(version, MINIMUM)
                .expect_err("an old guest must not silently drop the field");

            assert!(matches!(error, BoxliteError::Unsupported(_)));
            assert!(
                error.to_string().contains(version) && error.to_string().contains("0.9.8"),
                "error should name both versions: {error}"
            );
        }
    }

    #[test]
    fn guest_at_or_above_the_minimum_is_accepted() {
        for version in ["0.9.8", "0.9.9", "0.10.0", "1.0.0", "0.9.8-rc1"] {
            ensure_guest_version(version, MINIMUM)
                .unwrap_or_else(|error| panic!("{version} should be accepted: {error}"));
        }
    }

    #[test]
    fn unparseable_guest_version_is_rejected() {
        for version in ["", "0.9", "0.9.8.1", "abc", "0.x.8"] {
            let error = ensure_guest_version(version, MINIMUM)
                .expect_err("an unreadable version must fail closed");

            assert!(matches!(error, BoxliteError::Unsupported(_)));
        }
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[tokio::test]
    async fn managed_memory_bytes_handles_responses_and_status_codes() {
        use std::sync::{Arc, Mutex};
        use tonic::{Request, Response, Status};

        type Reply = Result<boxlite_shared::MemoryObservationResponse, Status>;

        struct MockGuest {
            reply: Arc<Mutex<Reply>>,
            last_qualify: Arc<Mutex<Option<bool>>>,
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
            async fn cpu_resources(
                &self,
                _: Request<boxlite_shared::CpuResourcesRequest>,
            ) -> Result<Response<boxlite_shared::CpuResourcesResponse>, Status> {
                Err(Status::unimplemented("unused"))
            }
            async fn set_online_cpus(
                &self,
                _: Request<boxlite_shared::SetOnlineCpusRequest>,
            ) -> Result<Response<boxlite_shared::SetOnlineCpusResponse>, Status> {
                Err(Status::unimplemented("unused"))
            }
            async fn memory_observation(
                &self,
                request: Request<boxlite_shared::MemoryObservationRequest>,
            ) -> Result<Response<boxlite_shared::MemoryObservationResponse>, Status> {
                *self.last_qualify.lock().unwrap() = Some(request.into_inner().qualify);
                self.reply.lock().unwrap().clone().map(Response::new)
            }
            async fn set_container_memory_limit(
                &self,
                _: Request<boxlite_shared::SetContainerMemoryLimitRequest>,
            ) -> Result<Response<boxlite_shared::SetContainerMemoryLimitResponse>, Status>
            {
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
                _: Request<boxlite_shared::GetMetricsRequest>,
            ) -> Result<Response<boxlite_shared::GetMetricsResponse>, Status> {
                Err(Status::unimplemented("unused"))
            }
        }

        let reply = Arc::new(Mutex::new(Ok(boxlite_shared::MemoryObservationResponse {
            version: 2,
            managed_bytes: 512 << 20,
        })));
        let last_qualify = Arc::new(Mutex::new(None));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let svc = MockGuest {
            reply: Arc::clone(&reply),
            last_qualify: Arc::clone(&last_qualify),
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

        assert_eq!(guest.managed_memory_bytes(true).await.unwrap(), 512 << 20);
        assert_eq!(*last_qualify.lock().unwrap(), Some(true));

        for bad in [
            boxlite_shared::MemoryObservationResponse {
                version: 1,
                managed_bytes: 512 << 20,
            },
            boxlite_shared::MemoryObservationResponse {
                version: 3,
                managed_bytes: 512 << 20,
            },
            boxlite_shared::MemoryObservationResponse {
                version: 2,
                managed_bytes: 0,
            },
        ] {
            *reply.lock().unwrap() = Ok(bad);
            assert!(matches!(
                guest.managed_memory_bytes(false).await,
                Err(BoxliteError::Unsupported(_))
            ));
        }

        for code in [tonic::Code::Unimplemented, tonic::Code::FailedPrecondition] {
            *reply.lock().unwrap() = Err(Status::new(code, "unsupported"));
            assert!(matches!(
                guest.managed_memory_bytes(false).await,
                Err(BoxliteError::Unsupported(_))
            ));
        }

        *reply.lock().unwrap() = Err(Status::permission_denied("denied"));
        assert!(matches!(
            guest.managed_memory_bytes(false).await,
            Err(BoxliteError::Engine(_))
        ));

        server.abort();
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[tokio::test]
    async fn set_container_memory_limit_handles_responses_and_status_codes() {
        use std::sync::{Arc, Mutex};
        use tonic::{Request, Response, Status};

        type Reply = Result<boxlite_shared::SetContainerMemoryLimitResponse, Status>;

        struct MockGuest {
            reply: Arc<Mutex<Reply>>,
            last_request: Arc<Mutex<Option<(String, u64)>>>,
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
            async fn cpu_resources(
                &self,
                _: Request<boxlite_shared::CpuResourcesRequest>,
            ) -> Result<Response<boxlite_shared::CpuResourcesResponse>, Status> {
                Err(Status::unimplemented("unused"))
            }
            async fn set_online_cpus(
                &self,
                _: Request<boxlite_shared::SetOnlineCpusRequest>,
            ) -> Result<Response<boxlite_shared::SetOnlineCpusResponse>, Status> {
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
                request: Request<boxlite_shared::SetContainerMemoryLimitRequest>,
            ) -> Result<Response<boxlite_shared::SetContainerMemoryLimitResponse>, Status>
            {
                let req = request.into_inner();
                *self.last_request.lock().unwrap() =
                    Some((req.container_id, req.memory_limit_bytes));
                self.reply.lock().unwrap().clone().map(Response::new)
            }
            async fn resize_filesystem(
                &self,
                _: Request<boxlite_shared::ResizeFilesystemRequest>,
            ) -> Result<Response<boxlite_shared::ResizeFilesystemResponse>, Status> {
                Err(Status::unimplemented("unused"))
            }
            async fn get_metrics(
                &self,
                _: Request<boxlite_shared::GetMetricsRequest>,
            ) -> Result<Response<boxlite_shared::GetMetricsResponse>, Status> {
                Err(Status::unimplemented("unused"))
            }
        }

        let reply = Arc::new(Mutex::new(Ok(
            boxlite_shared::SetContainerMemoryLimitResponse {},
        )));
        let last_request = Arc::new(Mutex::new(None));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let svc = MockGuest {
            reply: Arc::clone(&reply),
            last_request: Arc::clone(&last_request),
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

        guest
            .set_container_memory_limit("container-1", 512 << 20)
            .await
            .unwrap();
        assert_eq!(
            *last_request.lock().unwrap(),
            Some(("container-1".to_string(), 512 << 20))
        );

        for code in [tonic::Code::Unimplemented, tonic::Code::FailedPrecondition] {
            *reply.lock().unwrap() = Err(Status::new(code, "unsupported"));
            assert!(matches!(
                guest
                    .set_container_memory_limit("container-1", 512 << 20)
                    .await,
                Err(BoxliteError::Unsupported(_))
            ));
        }

        *reply.lock().unwrap() = Err(Status::invalid_argument("invalid"));
        assert!(matches!(
            guest.set_container_memory_limit("container-1", 0).await,
            Err(BoxliteError::InvalidArgument(_))
        ));

        for status in [
            Status::permission_denied("denied"),
            Status::not_found("missing"),
            Status::internal("failed"),
        ] {
            *reply.lock().unwrap() = Err(status);
            assert!(matches!(
                guest
                    .set_container_memory_limit("container-1", 512 << 20)
                    .await,
                Err(BoxliteError::Engine(_))
            ));
        }

        server.abort();
    }

    #[tokio::test]
    async fn get_metrics_handles_responses_and_status_codes() {
        use std::sync::{Arc, Mutex};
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
            ) -> Result<Response<boxlite_shared::SetContainerMemoryLimitResponse>, Status>
            {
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
}

/// Configuration for guest initialization.
#[derive(Debug)]
pub struct GuestInitConfig {
    /// Volumes to mount (virtiofs + block devices)
    pub volumes: Vec<VolumeConfig>,
    /// Network configuration (optional)
    pub network: Option<NetworkInitConfig>,
}

/// Volume configuration.
#[derive(Debug, Clone)]
pub enum VolumeConfig {
    /// Virtiofs mount
    Virtiofs {
        /// Virtiofs tag
        tag: String,
        /// Aggregate device tag and export key; empty for legacy mounts.
        device_tag: String,
        export_key: String,
        /// Mount point in guest
        mount_point: String,
        read_only: bool,
        /// Optional container_id for convention-based paths
        container_id: Option<String>,
    },
    /// Block device mount
    BlockDevice {
        /// Device path (e.g., "/dev/vda")
        device: String,
        /// Mount point in guest
        mount_point: String,
        /// Filesystem type
        filesystem: Filesystem,
        /// If true, format device before mounting
        need_format: bool,
        /// If true, resize filesystem after mounting to fill disk
        need_resize: bool,
    },
}

impl VolumeConfig {
    /// Create virtiofs volume config.
    pub fn virtiofs(
        tag: impl Into<String>,
        mount_point: impl Into<String>,
        read_only: bool,
        container_id: Option<String>,
    ) -> Self {
        Self::Virtiofs {
            tag: tag.into(),
            device_tag: String::new(),
            export_key: String::new(),
            mount_point: mount_point.into(),
            read_only,
            container_id,
        }
    }

    /// Create block device volume config.
    pub fn block_device(
        device: impl Into<String>,
        mount_point: impl Into<String>,
        filesystem: Filesystem,
        need_format: bool,
        need_resize: bool,
    ) -> Self {
        Self::BlockDevice {
            device: device.into(),
            mount_point: mount_point.into(),
            filesystem,
            need_format,
            need_resize,
        }
    }

    fn into_proto(self) -> Volume {
        match self {
            VolumeConfig::Virtiofs {
                tag,
                device_tag,
                export_key,
                mount_point,
                read_only,
                container_id,
            } => Volume {
                mount_point,
                source: Some(boxlite_shared::volume::Source::Virtiofs(VirtiofsSource {
                    tag,
                    read_only,
                    device_tag,
                    export_key,
                })),
                container_id: container_id.unwrap_or_default(),
            },
            VolumeConfig::BlockDevice {
                device,
                mount_point,
                filesystem,
                need_format,
                need_resize,
            } => Volume {
                mount_point,
                source: Some(boxlite_shared::volume::Source::BlockDevice(
                    BlockDeviceSource {
                        device,
                        filesystem: filesystem.into(),
                        need_format,
                        need_resize,
                    },
                )),
                container_id: String::new(),
            },
        }
    }
}

/// Network initialization configuration.
#[derive(Debug)]
pub struct NetworkInitConfig {
    /// Interface name (e.g., "eth0")
    pub interface: String,
    /// IP address with prefix (e.g., "192.168.127.2/24")
    pub ip: Option<String>,
    /// Gateway address (e.g., "192.168.127.1")
    pub gateway: Option<String>,
}
