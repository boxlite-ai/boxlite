//! Container service interface.

use boxlite_shared::{
    BindMount, BindMountKind, BoxliteError, BoxliteResult, CaCert,
    ContainerAdvancedOptions as ProtoContainerAdvancedOptions,
    ContainerCapabilities as ProtoContainerCapabilities, ContainerClient,
    ContainerConfig as ProtoContainerConfig, ContainerDevice, ContainerInitErrorKind,
    ContainerInitRequest, ContainerInitResponse, ContainerPostRestoreMount,
    ContainerPostRestoreRequest, ContainerResources, DiskRootfs, LinuxOptions, MergedRootfs,
    MountOptions, OverlayRootfs, RootfsInit, container_init_response,
};
use std::collections::HashMap;
use tonic::transport::Channel;

use crate::images::ContainerImageConfig;
use crate::runtime::advanced_options::{
    ContainerCapabilities, ResolvedContainerSecurityConfig, ResolvedLinuxSecurity,
    ResolvedMountSecurity,
};
use crate::volumes::ContainerMount;

/// Container rootfs initialization strategy.
/// Guest constructs paths from container_id using its own layout knowledge.
#[derive(Debug, Clone)]
pub enum ContainerRootfsInitConfig {
    /// Single merged rootfs - guest constructs path from container_id
    #[allow(dead_code)] // Reserved for future merged rootfs mode
    Merged,
    /// Overlayfs from multiple layers - guest constructs paths from container_id and layer_names
    #[allow(dead_code)] // Reserved for future overlayfs mode
    Overlay {
        /// Layer directory names (e.g., "sha256-abc123")
        layer_names: Vec<String>,
        /// Whether to copy layers to disk before overlayfs (default: true)
        copy_layers: bool,
    },
    /// Disk-based rootfs - block device mounted directly as container rootfs
    DiskImage {
        /// Block device path (e.g., "/dev/vda")
        device: String,
        /// Whether to format the device before mounting
        need_format: bool,
        /// Whether to resize filesystem after mounting to fill disk
        need_resize: bool,
    },
}

impl ContainerRootfsInitConfig {
    pub(crate) fn into_proto(self) -> RootfsInit {
        match self {
            ContainerRootfsInitConfig::Merged => RootfsInit {
                strategy: Some(boxlite_shared::rootfs_init::Strategy::Merged(
                    MergedRootfs {},
                )),
            },
            ContainerRootfsInitConfig::Overlay {
                layer_names,
                copy_layers,
            } => RootfsInit {
                strategy: Some(boxlite_shared::rootfs_init::Strategy::Overlay(
                    OverlayRootfs {
                        layer_names,
                        copy_layers,
                    },
                )),
            },
            ContainerRootfsInitConfig::DiskImage {
                device,
                need_format,
                need_resize,
            } => RootfsInit {
                strategy: Some(boxlite_shared::rootfs_init::Strategy::Disk(DiskRootfs {
                    device,
                    need_format,
                    need_resize,
                })),
            },
        }
    }
}

/// Everything needed to create one container in the guest.
///
/// Keeping this as a request object makes the host-to-guest boundary explicit
/// and prevents each new container option from widening [`ContainerInterface::init`].
pub struct ContainerInitConfig {
    pub container_id: String,
    pub image: ContainerImageConfig,
    pub rootfs: ContainerRootfsInitConfig,
    pub mounts: Vec<ContainerMount>,
    pub ca_certs: Vec<String>,
    pub tty: bool,
    /// Guest device nodes to reproduce inside the OCI workload.
    pub devices: Vec<ContainerDevice>,
    /// Box limits the guest writes to the container cgroup.
    pub resources: ContainerResources,
    pub advanced: ContainerAdvancedConfig,
}

#[derive(Debug, Clone, Default)]
pub struct ContainerAdvancedConfig {
    pub capabilities: ContainerCapabilities,
    pub(crate) linux: ResolvedLinuxSecurity,
    pub(crate) mount: ResolvedMountSecurity,
}

impl From<ResolvedContainerSecurityConfig> for ContainerAdvancedConfig {
    fn from(value: ResolvedContainerSecurityConfig) -> Self {
        Self {
            capabilities: value.capabilities,
            linux: value.linux,
            mount: value.mount,
        }
    }
}

impl From<ContainerInitConfig> for ContainerInitRequest {
    fn from(config: ContainerInitConfig) -> Self {
        let ContainerInitConfig {
            container_id,
            image,
            rootfs,
            mounts,
            ca_certs,
            tty,
            devices,
            resources,
            advanced,
        } = config;

        let proto_config = ProtoContainerConfig {
            entrypoint: image.final_cmd(),
            env: image.env.clone(),
            workdir: image.working_dir.clone(),
            user: image.user.clone(),
            // Not an image property: `run -t` decides it, and init is the
            // process it applies to (OCI `process.terminal`).
            tty,
            advanced: Some(ProtoContainerAdvancedOptions {
                capabilities: Some(ProtoContainerCapabilities {
                    add: advanced.capabilities.add,
                    drop: advanced.capabilities.drop,
                }),
                linux: Some(LinuxOptions {
                    readonly_paths: advanced.linux.readonly_paths,
                    cgroup_namespace: advanced.linux.cgroup_namespace,
                }),
                mount: Some(MountOptions {
                    // The only guest-side mount host policy ever overrides
                    // today (see `advanced_options::mount_options`).
                    source: "/sys".to_string(),
                    destination: "/sys".to_string(),
                    options: advanced.mount.options,
                }),
            }),
        };

        // Convert ContainerMount to proto BindMount
        // Uses convention-based paths - guest will construct full path from volume_name
        let proto_mounts: Vec<BindMount> = mounts
            .into_iter()
            .map(|m| {
                let (kind, subpath, create_missing) = match m.payload {
                    crate::volumes::ContainerMountPayload::WholeDirectory => {
                        (BindMountKind::WholeDirectory, String::new(), false)
                    }
                    crate::volumes::ContainerMountPayload::SingleFile { file_name } => {
                        (BindMountKind::SingleFile, file_name, false)
                    }
                    crate::volumes::ContainerMountPayload::ManagedSubDirectory {
                        sub_path,
                        create_missing,
                    } => (BindMountKind::ManagedSubDirectory, sub_path, create_missing),
                };
                // The runtime mounts a recorded mount as its kind says; the
                // guest then records the mount it made under the key.
                let (record_key, added) = m
                    .record
                    .as_ref()
                    .map(|record| (record.key.clone(), record.added))
                    .unwrap_or_default();
                BindMount {
                    volume_name: m.volume_name,
                    destination: m.destination,
                    read_only: m.read_only,
                    owner_uid: m.owner_uid,
                    owner_gid: m.owner_gid,
                    kind: kind as i32,
                    subpath,
                    record_key,
                    added,
                    create_missing,
                }
            })
            .collect();

        tracing::debug!(container_id = %container_id, "Sending ContainerInit request");
        tracing::trace!(
            container_id = %container_id,
            entrypoint = ?image.entrypoint,
            cmd = ?image.cmd,
            user = %image.user,
            workdir = %image.working_dir,
            env_count = image.env.len(),
            advanced = ?proto_config.advanced,
            rootfs = ?rootfs,
            mounts_count = proto_mounts.len(),
            device_count = devices.len(),
            "Container configuration"
        );

        Self {
            container_id: container_id.clone(),
            container_config: Some(proto_config),
            rootfs: Some(rootfs.into_proto()),
            mounts: proto_mounts,
            ca_certs: ca_certs.into_iter().map(|pem| CaCert { pem }).collect(),
            // Init's session id = container_id. The host declares it here so
            // `LiteBox::attach()` can address the main command with the same id
            // it sent, instead of both sides separately hard-coding it.
            execution_id: container_id,
            devices,
            resources: Some(resources),
        }
    }
}

/// Container service interface.
pub struct ContainerInterface {
    client: ContainerClient<Channel>,
}

impl ContainerInterface {
    /// Create from a channel.
    pub fn new(channel: Channel) -> Self {
        Self {
            client: ContainerClient::new(channel),
        }
    }

    /// Create the container without running init, returning its ID.
    pub async fn init(
        &mut self,
        request: impl Into<ContainerInitRequest>,
    ) -> BoxliteResult<String> {
        let request = request.into();
        let container_id = request.container_id.clone();
        let response = self
            .client
            .init(request)
            .await
            .map_err(map_container_init_status)?
            .into_inner();
        Self::decode_init_response(&container_id, response)
    }

    pub(super) fn decode_init_response(
        container_id: &str,
        response: ContainerInitResponse,
    ) -> BoxliteResult<String> {
        match response.result {
            Some(container_init_response::Result::Success(success)) => {
                tracing::debug!(container_id = %success.container_id, "Container initialized");
                Ok(success.container_id)
            }
            Some(container_init_response::Result::Error(err)) => {
                tracing::error!(container_id = %container_id, "Container init failed: {}", err.reason);
                let reason = format!("Container init failed: {}", err.reason);
                match ContainerInitErrorKind::try_from(err.kind) {
                    Ok(ContainerInitErrorKind::Unsupported) => {
                        Err(BoxliteError::Unsupported(reason))
                    }
                    Ok(ContainerInitErrorKind::InvalidArgument) => {
                        Err(BoxliteError::InvalidArgument(reason))
                    }
                    Ok(ContainerInitErrorKind::NotFound) => Err(BoxliteError::NotFound(reason)),
                    _ => Err(BoxliteError::Internal(reason)),
                }
            }
            None => Err(BoxliteError::Internal(
                "ContainerInit response missing result".to_string(),
            )),
        }
    }

    /// Run the init process of a created container.
    ///
    /// The second half of docker's create → attach → start: the caller has
    /// attached to the main command's session, so nothing it prints and no code
    /// it exits with can be missed, however fast it finishes.
    pub async fn start(&mut self, container_id: &str) -> BoxliteResult<()> {
        use boxlite_shared::{ContainerStartRequest, container_start_response};

        let response = match self
            .client
            .start(ContainerStartRequest {
                container_id: container_id.to_string(),
            })
            .await
        {
            Ok(response) => response.into_inner(),
            // A guest agent that predates #988 has no `Container.Start`; tonic
            // answers the unknown method with `Unimplemented`. On that agent the
            // fused `Container.Init` — still called on every boot — already
            // started the container, so `Start` is a redundant no-op here.
            // Treat it as started rather than surfacing a cryptic gRPC error;
            // the code must be read before `?` flattens it into `Rpc(String)`.
            // (Recreate the box to regain attach-before-start semantics.)
            Err(status) if status.code() == tonic::Code::Unimplemented => {
                tracing::warn!(
                    container_id = %container_id,
                    "guest agent predates Container.Start (pre-#988); its Init already \
                     started the container — treating as started"
                );
                return Ok(());
            }
            Err(status) => return Err(status.into()),
        };

        match response.result {
            Some(container_start_response::Result::Success(_)) => {
                tracing::debug!(container_id = %container_id, "Container started");
                Ok(())
            }
            Some(container_start_response::Result::Error(err)) => {
                tracing::error!(container_id = %container_id, "Container start failed: {}", err.reason);
                Err(BoxliteError::Internal(format!(
                    "Container start failed: {}",
                    err.reason
                )))
            }
            None => Err(BoxliteError::Internal(
                "ContainerStart response missing result".to_string(),
            )),
        }
    }

    /// Mount the share folder `source` read-only at `destination` in the
    /// running container. The guest refuses a destination that has entries.
    pub async fn mount(
        &mut self,
        container_id: &str,
        source: &str,
        destination: &str,
    ) -> BoxliteResult<()> {
        self.client
            .mount(boxlite_shared::ContainerMountRequest {
                container_id: container_id.to_string(),
                source: source.to_string(),
                destination: destination.to_string(),
                read_only: true,
                // Legacy share delivery only; aggregate delivery carries
                // export_key and device_tag (M6 runtime coordination).
                export_key: String::new(),
                device_tag: String::new(),
            })
            .await?;
        Ok(())
    }

    /// M6 aggregate delivery: bind the export `export_key` beneath the
    /// aggregate root of `device_tag` at `destination` in the running
    /// container. `read_only` gates the guest bind mode; content policy
    /// stays with the host backend.
    pub async fn mount_aggregate(
        &mut self,
        container_id: &str,
        export_key: &str,
        device_tag: &str,
        destination: &str,
        read_only: bool,
    ) -> BoxliteResult<()> {
        self.client
            .mount(boxlite_shared::ContainerMountRequest {
                container_id: container_id.to_string(),
                source: String::new(),
                destination: destination.to_string(),
                read_only,
                export_key: export_key.to_string(),
                device_tag: device_tag.to_string(),
            })
            .await
            .map_err(map_mount_status)?;
        Ok(())
    }

    /// Lazily detach the runtime mount at `destination`: the destination
    /// leaves the container mount table while descriptors opened before the
    /// detach keep working.
    pub async fn detach(
        &mut self,
        container_id: &str,
        destination: &str,
        export_key: &str,
    ) -> BoxliteResult<()> {
        self.client
            .detach(boxlite_shared::ContainerDetachRequest {
                container_id: container_id.to_string(),
                destination: destination.to_string(),
                export_key: export_key.to_string(),
            })
            .await
            .map_err(map_mount_status)?;
        Ok(())
    }

    /// Attach per-box aggregate virtio-fs volumes and inject environment
    /// overrides into a container restored from an app snapshot template.
    pub async fn post_restore(
        &mut self,
        container_id: &str,
        mounts: Vec<ContainerPostRestoreMount>,
        env: HashMap<String, String>,
    ) -> BoxliteResult<()> {
        self.client
            .post_restore(ContainerPostRestoreRequest {
                container_id: container_id.to_string(),
                mounts,
                env,
            })
            .await
            .map_err(map_mount_status)?;
        Ok(())
    }
}

pub(super) fn map_container_init_status(status: tonic::Status) -> BoxliteError {
    if status.code() == tonic::Code::InvalidArgument {
        return BoxliteError::InvalidArgument(status.message().to_owned());
    }
    status.into()
}

/// Keep the categories the guest refuses a mount or a detach with. Anything
/// else is a transport or guest failure, whose outcome is unknown.
fn map_mount_status(status: tonic::Status) -> BoxliteError {
    match status.code() {
        tonic::Code::Unimplemented => BoxliteError::Unsupported(status.message().to_owned()),
        tonic::Code::FailedPrecondition => BoxliteError::InvalidState(status.message().to_owned()),
        tonic::Code::InvalidArgument => BoxliteError::InvalidArgument(status.message().to_owned()),
        _ => status.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use boxlite_shared::{
        Container as ContainerService, ContainerInitError, ContainerInitRequest,
        ContainerInitResponse, ContainerInitSuccess, ContainerServer, ContainerStartRequest,
        ContainerStartResponse, ContainerStartSuccess, container_init_response,
        container_start_response,
    };
    use std::sync::{Arc, Mutex};
    use tonic::transport::{Endpoint, Server};
    use tonic::{Request, Response, Status};

    #[test]
    fn guest_refusals_keep_their_error_category() {
        assert!(
            matches!(map_mount_status(tonic::Status::unimplemented("CAP_SYS_ADMIN")),
            BoxliteError::Unsupported(message) if message == "CAP_SYS_ADMIN")
        );
        assert!(matches!(
            map_mount_status(Status::failed_precondition("detach runtime descendants first")),
            BoxliteError::InvalidState(message) if message == "detach runtime descendants first"
        ));
        assert!(matches!(
            map_mount_status(Status::invalid_argument("destination mismatch")),
            BoxliteError::InvalidArgument(_)
        ));
        assert!(matches!(
            map_mount_status(tonic::Status::unavailable("guest disconnected")),
            BoxliteError::Rpc(_)
        ));
        // A check the guest ran after it acted: the caller undoes the mount, it does not skip it.
        assert!(matches!(
            map_mount_status(Status::internal("the mount was attached, but unverified")),
            BoxliteError::Rpc(_)
        ));
    }

    #[test]
    fn container_init_preserves_invalid_argument_status() {
        let error = map_container_init_status(Status::invalid_argument(
            "unknown Linux capability 'CAP_FUTURE'",
        ));

        assert!(matches!(error, BoxliteError::InvalidArgument(_)));
        assert_eq!(error.http().0, 400);
    }

    /// How the stub guest answers `Container.Start`.
    #[derive(Clone, Copy)]
    enum StartReply {
        /// Emulates a pre-#988 agent that lacks the method: tonic answers an
        /// unknown method with `Unimplemented` (empty message).
        Unimplemented,
        /// A genuine server-side failure that must NOT be swallowed.
        RealError,
        /// A current agent that starts the container.
        Success,
    }

    struct StubGuest {
        start_reply: StartReply,
        init_error: Option<ContainerInitErrorKind>,
        /// Last `Container.Init` request the stub saw, for wire assertions.
        seen_init: Arc<Mutex<Option<ContainerInitRequest>>>,
        seen_mounts: Arc<Mutex<Vec<boxlite_shared::ContainerMountRequest>>>,
        seen_detaches: Arc<Mutex<Vec<boxlite_shared::ContainerDetachRequest>>>,
        seen_post_restores: Arc<Mutex<Vec<boxlite_shared::ContainerPostRestoreRequest>>>,
    }

    #[tonic::async_trait]
    impl ContainerService for StubGuest {
        async fn init(
            &self,
            request: Request<ContainerInitRequest>,
        ) -> Result<Response<ContainerInitResponse>, Status> {
            let request = request.into_inner();
            let container_id = request.container_id.clone();
            *self.seen_init.lock().unwrap() = Some(request);
            if let Some(kind) = self.init_error {
                return Ok(Response::new(ContainerInitResponse {
                    result: Some(container_init_response::Result::Error(ContainerInitError {
                        reason: format!("injected {kind:?}"),
                        kind: kind.into(),
                    })),
                }));
            }
            Ok(Response::new(ContainerInitResponse {
                result: Some(container_init_response::Result::Success(
                    ContainerInitSuccess { container_id },
                )),
            }))
        }

        async fn start(
            &self,
            request: Request<ContainerStartRequest>,
        ) -> Result<Response<ContainerStartResponse>, Status> {
            let container_id = request.into_inner().container_id;
            match self.start_reply {
                StartReply::Unimplemented => Err(Status::unimplemented("")),
                StartReply::RealError => Err(Status::internal("guest blew up")),
                StartReply::Success => Ok(Response::new(ContainerStartResponse {
                    result: Some(container_start_response::Result::Success(
                        ContainerStartSuccess { container_id },
                    )),
                })),
            }
        }

        async fn mount(
            &self,
            request: Request<boxlite_shared::ContainerMountRequest>,
        ) -> Result<Response<boxlite_shared::ContainerMountResponse>, Status> {
            self.seen_mounts.lock().unwrap().push(request.into_inner());
            Ok(Response::new(boxlite_shared::ContainerMountResponse {}))
        }
        async fn detach(
            &self,
            request: Request<boxlite_shared::ContainerDetachRequest>,
        ) -> Result<Response<boxlite_shared::ContainerDetachResponse>, Status> {
            self.seen_detaches
                .lock()
                .unwrap()
                .push(request.into_inner());
            Ok(Response::new(boxlite_shared::ContainerDetachResponse {}))
        }

        async fn post_restore(
            &self,
            request: Request<boxlite_shared::ContainerPostRestoreRequest>,
        ) -> Result<Response<boxlite_shared::ContainerPostRestoreResponse>, Status> {
            self.seen_post_restores
                .lock()
                .unwrap()
                .push(request.into_inner());
            Ok(Response::new(
                boxlite_shared::ContainerPostRestoreResponse {},
            ))
        }
    }

    /// Serve `StubGuest` on an ephemeral loopback port and return a
    /// `ContainerInterface` wired to it.
    async fn interface_for(start_reply: StartReply) -> ContainerInterface {
        interface_recording(start_reply, None, Arc::new(Mutex::new(None))).await
    }

    async fn interface_recording(
        start_reply: StartReply,
        init_error: Option<ContainerInitErrorKind>,
        seen_init: Arc<Mutex<Option<ContainerInitRequest>>>,
    ) -> ContainerInterface {
        interface_delivering(
            start_reply,
            init_error,
            seen_init,
            Arc::default(),
            Arc::default(),
            Arc::default(),
        )
        .await
    }

    async fn interface_delivering(
        start_reply: StartReply,
        init_error: Option<ContainerInitErrorKind>,
        seen_init: Arc<Mutex<Option<ContainerInitRequest>>>,
        seen_mounts: Arc<Mutex<Vec<boxlite_shared::ContainerMountRequest>>>,
        seen_detaches: Arc<Mutex<Vec<boxlite_shared::ContainerDetachRequest>>>,
        seen_post_restores: Arc<Mutex<Vec<boxlite_shared::ContainerPostRestoreRequest>>>,
    ) -> ContainerInterface {
        // Bind with std to learn a free port, then hand the address to tonic.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);

        tokio::spawn(async move {
            Server::builder()
                .add_service(ContainerServer::new(StubGuest {
                    start_reply,
                    init_error,
                    seen_init,
                    seen_mounts,
                    seen_detaches,
                    seen_post_restores,
                }))
                .serve(addr)
                .await
                .unwrap();
        });

        let endpoint = Endpoint::from_shared(format!("http://{addr}")).unwrap();
        let mut attempts = 0;
        let channel = loop {
            match endpoint.connect().await {
                Ok(channel) => break channel,
                Err(e) => {
                    attempts += 1;
                    assert!(
                        attempts < 100,
                        "stub guest never accepted a connection: {e}"
                    );
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
            }
        };
        ContainerInterface::new(channel)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn delivery_requests_preserve_incarnation_modes_and_legacy_source_on_wire() {
        let mounts = Arc::new(Mutex::new(Vec::new()));
        let detaches = Arc::new(Mutex::new(Vec::new()));
        let post_restores = Arc::new(Mutex::new(Vec::new()));
        let mut iface = interface_delivering(
            StartReply::Success,
            None,
            Arc::default(),
            Arc::clone(&mounts),
            Arc::clone(&detaches),
            Arc::clone(&post_restores),
        )
        .await;
        iface.mount("box", "agents", "/opt/agents").await.unwrap();
        for read_only in [false, true] {
            iface
                .mount_aggregate("box", "export-42", "boxlite", "/data", read_only)
                .await
                .unwrap();
        }
        iface.detach("box", "/data", "export-42").await.unwrap();
        iface
            .post_restore(
                "box",
                vec![ContainerPostRestoreMount {
                    device_tag: "boxlite".into(),
                    export_key: "uservol0".into(),
                    source_subpath: "app.conf".into(),
                    destination: "/etc/app.conf".into(),
                    read_only: true,
                    is_file: true,
                }],
                HashMap::from([("BOXLITE_BOX_ID".into(), "box-1".into())]),
            )
            .await
            .unwrap();
        let mounts = mounts.lock().unwrap();
        assert_eq!(mounts.len(), 3);
        assert_eq!(mounts[0].source, "agents");
        assert!(mounts[0].read_only);
        assert!(mounts[0].export_key.is_empty());
        assert!(mounts[0].device_tag.is_empty());
        for (request, read_only) in mounts[1..].iter().zip([false, true]) {
            assert_eq!(request.container_id, "box");
            assert!(request.source.is_empty());
            assert_eq!(request.export_key, "export-42");
            assert_eq!(request.device_tag, "boxlite");
            assert_eq!(request.destination, "/data");
            assert_eq!(request.read_only, read_only);
        }
        let detaches = detaches.lock().unwrap();
        assert_eq!(detaches.len(), 1);
        assert_eq!(detaches[0].container_id, "box");
        assert_eq!(detaches[0].destination, "/data");
        assert_eq!(detaches[0].export_key, "export-42");
        let post_restores = post_restores.lock().unwrap();
        assert_eq!(post_restores.len(), 1);
        assert_eq!(post_restores[0].container_id, "box");
        assert_eq!(
            post_restores[0].mounts,
            vec![ContainerPostRestoreMount {
                device_tag: "boxlite".into(),
                export_key: "uservol0".into(),
                source_subpath: "app.conf".into(),
                destination: "/etc/app.conf".into(),
                read_only: true,
                is_file: true,
            }]
        );
        assert_eq!(
            post_restores[0].env,
            HashMap::from([("BOXLITE_BOX_ID".into(), "box-1".into())])
        );
    }

    /// #988 regression: a guest agent that predates `Container.Start` answers
    /// with gRPC `Unimplemented`. Its fused `Container.Init` already started the
    /// container, so the host must treat the missing method as "already started"
    /// rather than surfacing `code=16`. Without the degrade this returns
    /// `BoxliteError::Rpc` and the restarted box fails to come up.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn container_start_tolerates_unimplemented_from_legacy_guest() {
        let mut iface = interface_for(StartReply::Unimplemented).await;
        let result = iface.start("box-legacy").await;
        assert!(
            result.is_ok(),
            "legacy guest (Start Unimplemented) must be tolerated, got {result:?}"
        );
    }

    /// The degrade must be narrow: a real server-side error on `Start` still
    /// surfaces as an error, never swallowed as "started".
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn container_start_propagates_real_error() {
        let mut iface = interface_for(StartReply::RealError).await;
        let result = iface.start("box-broken").await;
        assert!(
            result.is_err(),
            "a real Start error must not be swallowed: {result:?}"
        );
    }

    /// Normal path against a current guest is unaffected.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn container_start_ok_on_success() {
        let mut iface = interface_for(StartReply::Success).await;
        assert!(iface.start("box-ok").await.is_ok());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn container_init_sends_explicit_mount_kinds() {
        let seen = Arc::new(Mutex::new(None));
        let mut iface = interface_recording(StartReply::Success, None, Arc::clone(&seen)).await;
        let mount = |payload| ContainerMount {
            volume_name: "uservol0".to_string(),
            destination: "/data".to_string(),
            read_only: false,
            owner_uid: 0,
            owner_gid: 0,
            payload,
            record: None,
        };
        let mut managed = mount(crate::volumes::ContainerMountPayload::ManagedSubDirectory {
            sub_path: "team/backend".to_string(),
            create_missing: false,
        });
        managed.record = Some(crate::volumes::MountRecord {
            key: "delivery-1".to_string(),
            added: true,
        });

        iface
            .init(ContainerInitConfig {
                container_id: "container-1".to_string(),
                image: crate::images::ContainerImageConfig::default(),
                rootfs: ContainerRootfsInitConfig::Merged,
                mounts: vec![
                    mount(crate::volumes::ContainerMountPayload::WholeDirectory),
                    mount(crate::volumes::ContainerMountPayload::SingleFile {
                        file_name: "app.conf".to_string(),
                    }),
                    managed,
                ],
                ca_certs: Vec::new(),
                tty: false,
                devices: Vec::new(),
                resources: ContainerResources::default(),
                advanced: ContainerAdvancedConfig::default(),
            })
            .await
            .unwrap();

        let request = seen.lock().unwrap().take().expect("guest saw Init");
        let expected = [
            (boxlite_shared::BindMountKind::WholeDirectory, ""),
            (boxlite_shared::BindMountKind::SingleFile, "app.conf"),
            (
                boxlite_shared::BindMountKind::ManagedSubDirectory,
                "team/backend",
            ),
        ];
        assert_eq!(request.mounts.len(), expected.len());
        for (mount, (kind, subpath)) in request.mounts.iter().zip(expected) {
            assert_eq!(mount.kind, kind as i32);
            assert_eq!(mount.subpath, subpath);
            let recorded = kind == boxlite_shared::BindMountKind::ManagedSubDirectory;
            assert_eq!(mount.record_key, if recorded { "delivery-1" } else { "" });
            assert_eq!(mount.added, recorded);
        }
    }

    /// Devices are container-scoped, so they must reach the guest on the
    /// request itself rather than inside the process config — and init's
    /// session id must equal the container id, the rule `LiteBox::attach()`
    /// relies on. Asserted on what actually crossed the wire.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn container_init_sends_devices_and_session_id() {
        let seen = Arc::new(Mutex::new(None));
        let mut iface = interface_recording(StartReply::Success, None, Arc::clone(&seen)).await;

        iface
            .init(ContainerInitConfig {
                container_id: "container-1".to_string(),
                image: crate::images::ContainerImageConfig::default(),
                rootfs: ContainerRootfsInitConfig::Merged,
                mounts: Vec::new(),
                ca_certs: Vec::new(),
                tty: true,
                devices: vec![ContainerDevice {
                    source: "/dev/kvm".to_string(),
                    destination: "/dev/kvm".to_string(),
                    file_mode: Some(0o666),
                }],
                resources: ContainerResources {
                    cpu_quota_us: 200_000,
                    cpu_period_us: 100_000,
                    memory_limit_bytes: 3 << 30,
                    pids_limit: 0,
                },
                advanced: ContainerAdvancedConfig {
                    capabilities: crate::runtime::advanced_options::ContainerCapabilities {
                        add: vec!["ALL".into()],
                        ..Default::default()
                    },
                    linux: ResolvedLinuxSecurity {
                        readonly_paths: Vec::new(),
                        cgroup_namespace: false,
                    },
                    mount: ResolvedMountSecurity {
                        options: vec![
                            "rbind".to_string(),
                            "nosuid".to_string(),
                            "noexec".to_string(),
                            "nodev".to_string(),
                        ],
                    },
                },
            })
            .await
            .unwrap();

        let request = seen.lock().unwrap().take().expect("guest saw Init");
        assert_eq!(request.devices.len(), 1);
        assert_eq!(request.devices[0].destination, "/dev/kvm");
        assert_eq!(request.devices[0].file_mode, Some(0o666));
        assert_eq!(request.container_id, "container-1");
        assert_eq!(request.execution_id, "container-1");
        let resources = request.resources.expect("box limits on the wire");
        assert_eq!(
            (
                resources.cpu_quota_us,
                resources.cpu_period_us,
                resources.memory_limit_bytes
            ),
            (200_000, 100_000, 3_221_225_472)
        );
        let container_config = request.container_config.expect("process config");
        // Non-default, so it proves the field is threaded rather than defaulted.
        assert!(container_config.tty);
        let advanced = container_config.advanced.expect("advanced options");
        // Non-default resolved values, so they prove the fields are threaded
        // verbatim rather than defaulted or recomputed on the way to the wire.
        // capabilities is flat on this message (not nested under a process
        // submessage the way linux/mount are) — see ContainerAdvancedOptions
        // in service.proto for why.
        assert_eq!(
            advanced.capabilities.expect("capabilities").add,
            vec!["ALL".to_string()]
        );
        let linux = advanced.linux.expect("linux options");
        assert!(linux.readonly_paths.is_empty());
        // Privileged-shaped request: the resolved `false` reaches the wire.
        assert!(!linux.cgroup_namespace);
        let mount = advanced.mount.expect("mount options");
        assert_eq!(mount.source, "/sys");
        assert_eq!(mount.destination, "/sys");
        assert!(!mount.options.contains(&"rro".to_string()));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn container_init_maps_guest_error_kinds() {
        for kind in [
            ContainerInitErrorKind::InvalidArgument,
            ContainerInitErrorKind::NotFound,
            ContainerInitErrorKind::Unsupported,
        ] {
            let mut iface =
                interface_recording(StartReply::Success, Some(kind), Arc::new(Mutex::new(None)))
                    .await;
            let error = iface
                .init(ContainerInitConfig {
                    container_id: "container-1".to_string(),
                    image: crate::images::ContainerImageConfig::default(),
                    rootfs: ContainerRootfsInitConfig::Merged,
                    mounts: Vec::new(),
                    ca_certs: Vec::new(),
                    tty: false,
                    devices: Vec::new(),
                    resources: ContainerResources::default(),
                    advanced: ContainerAdvancedConfig::default(),
                })
                .await
                .expect_err("injected guest error must reach the caller");
            match kind {
                ContainerInitErrorKind::InvalidArgument => {
                    assert!(matches!(error, BoxliteError::InvalidArgument(_)))
                }
                ContainerInitErrorKind::NotFound => {
                    assert!(matches!(error, BoxliteError::NotFound(_)))
                }
                ContainerInitErrorKind::Unsupported => {
                    assert!(matches!(error, BoxliteError::Unsupported(_)))
                }
                _ => panic!("unexpected test kind"),
            }
        }
    }
}
