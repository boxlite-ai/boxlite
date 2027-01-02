//! Guest service implementation.
//!
//! Handles guest initialization and management (Bootstrap, Init, Ping,
//! Shutdown, Quiesce, Thaw, SyncClock, SetOnlineCpus, GetMetrics and ResizeFilesystem RPCs).

use crate::service::metrics::collect_metrics;
use crate::service::server::GuestServer;
use boxlite_shared::{
    container_init_response, guest_init_response, Container as ContainerService, GetMetricsRequest,
    GetMetricsResponse, Guest as GuestService, GuestBootstrapRequest, GuestBootstrapResponse,
    GuestInitError, GuestInitRequest, GuestInitResponse, GuestInitSuccess, PingRequest,
    PingResponse, QuiesceRequest, QuiesceResponse, ResizeFilesystemRequest,
    ResizeFilesystemResponse, SetContainerMemoryLimitRequest, SetContainerMemoryLimitResponse,
    SetOnlineCpusRequest, SetOnlineCpusResponse, ShutdownRequest, ShutdownResponse,
    SyncClockRequest, SyncClockResponse, ThawRequest, ThawResponse,
};
use std::{path::PathBuf, sync::Arc, time::Duration};
use tokio::sync::Semaphore;
use tonic::{Request, Response, Status};
use tracing::{debug, error, info, warn};

/// The longest one SetOnlineCpus call takes. Onlining a CPU the host has not
/// granted blocks in the kernel for about 10 seconds before it fails.
const SET_ONLINE_CPUS_TIMEOUT: Duration = Duration::from_secs(15);

/// Why a SetOnlineCpus call failed.
#[derive(Debug)]
enum SetOnlineCpusError {
    /// Another CPU write is still in flight.
    Busy,
    /// The CPUs did not change within this time.
    TimedOut(Duration),
    /// The count is outside one to the number of present CPUs.
    InvalidCount(String),
    /// Reading or writing sysfs failed.
    Failed(String),
}

impl From<SetOnlineCpusError> for Status {
    fn from(error: SetOnlineCpusError) -> Self {
        match error {
            SetOnlineCpusError::Busy => Status::unavailable("a CPU resize is still in progress"),
            SetOnlineCpusError::TimedOut(timeout) => Status::deadline_exceeded(format!(
                "CPUs did not change within {timeout:?}; has the host granted them?"
            )),
            SetOnlineCpusError::InvalidCount(reason) => Status::invalid_argument(reason),
            SetOnlineCpusError::Failed(reason) => Status::internal(reason),
        }
    }
}

/// Sets the online CPU count under the sysfs CPU directory `root`, giving up
/// after `timeout`. A write still blocked in the kernel finishes on its own.
async fn set_online_cpus_at(
    resize: Arc<Semaphore>,
    root: PathBuf,
    count: u32,
    timeout: Duration,
) -> Result<Vec<u32>, SetOnlineCpusError> {
    let count = usize::try_from(count)
        .map_err(|_| SetOnlineCpusError::InvalidCount(format!("{count} CPUs")))?;
    let permit = resize
        .try_acquire_owned()
        .map_err(|_| SetOnlineCpusError::Busy)?;
    let work = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        crate::cpus::Cpus::new(root).set_online_count(count)
    });
    match tokio::time::timeout(timeout, work).await {
        Err(_) => Err(SetOnlineCpusError::TimedOut(timeout)),
        Ok(Err(join)) => Err(SetOnlineCpusError::Failed(join.to_string())),
        Ok(Ok(Err(error))) if error.kind() == std::io::ErrorKind::InvalidInput => {
            Err(SetOnlineCpusError::InvalidCount(error.to_string()))
        }
        Ok(Ok(Err(error))) => Err(SetOnlineCpusError::Failed(error.to_string())),
        Ok(Ok(Ok(online))) => Ok(online),
    }
}

fn guest_info() -> PingResponse {
    PingResponse {
        version: env!("CARGO_PKG_VERSION").to_string(),
        safe_managed_volume_sub_path: true,
        records_boot_mounts: crate::storage::attach::identifies_namespaces(),
        ipv6: None,
    }
}

#[tonic::async_trait]
impl GuestService for GuestServer {
    async fn bootstrap(
        &self,
        request: Request<GuestBootstrapRequest>,
    ) -> Result<Response<GuestBootstrapResponse>, Status> {
        let req = request.into_inner();
        let guest_init = req
            .guest_init
            .ok_or_else(|| Status::invalid_argument("Missing guest_init in Bootstrap request"))?;
        let container_init = req.container_init.ok_or_else(|| {
            Status::invalid_argument("Missing container_init in Bootstrap request")
        })?;
        let info = guest_info();
        let mut response = GuestBootstrapResponse {
            guest_version: info.version,
            safe_volume_sub_path: info.safe_managed_volume_sub_path,
            ..Default::default()
        };

        match GuestService::init(self, Request::new(guest_init))
            .await?
            .into_inner()
            .result
        {
            Some(guest_init_response::Result::Success(_)) => {}
            Some(guest_init_response::Result::Error(error)) => {
                response.error = format!("Guest init failed: {}", error.reason);
                return Ok(Response::new(response));
            }
            None => return Err(Status::internal("GuestInit response missing result")),
        }

        let init = ContainerService::init(self, Request::new(container_init))
            .await
            .map_err(|status| {
                // Unimplemented on Bootstrap itself is the legacy fallback
                // signal, not something to return after Guest.Init has run.
                if status.code() == tonic::Code::Unimplemented {
                    Status::failed_precondition(status.message())
                } else {
                    status
                }
            })?
            .into_inner();
        if req.auto_start {
            if let Some(container_init_response::Result::Success(success)) = &init.result {
                match self.run_container_init(&success.container_id).await {
                    Ok(()) => response.started = true,
                    Err(error) => response.error = error,
                }
            }
        }
        response.container_init = Some(init);
        Ok(Response::new(response))
    }

    /// Initialize guest environment.
    ///
    /// This must be called first after connection. It:
    /// 1. Mounts all volumes (virtiofs + block devices)
    /// 2. Configures network (if specified)
    ///
    /// Note: Rootfs setup is handled by Container.Init.
    async fn init(
        &self,
        request: Request<GuestInitRequest>,
    ) -> Result<Response<GuestInitResponse>, Status> {
        let req = request.into_inner();
        info!("Received guest init request");

        // Check if already initialized
        let mut init_state = self.init_state.lock().await;
        if init_state.initialized {
            error!("Guest already initialized (Init can only be called once)");
            return Ok(Response::new(GuestInitResponse {
                result: Some(guest_init_response::Result::Error(GuestInitError {
                    reason: "Guest already initialized (Init can only be called once)".to_string(),
                })),
            }));
        }

        // Step 1: Mount all volumes (virtiofs + block devices)
        // Empty mount_point = guest determines path from tag
        info!("Mounting {} volumes", req.volumes.len());
        let mounted = match crate::storage::mount_initial_volumes(&req.volumes) {
            Ok(mounted) => mounted,
            Err(e) => {
                error!("Failed to mount volumes: {}", e);
                return Ok(Response::new(GuestInitResponse {
                    result: Some(guest_init_response::Result::Error(GuestInitError {
                        reason: format!("Failed to mount volumes: {}", e),
                    })),
                }));
            }
        };

        // Step 2: Configure network (if specified)
        if let Some(network) = req.network {
            info!("Configuring network interface: {}", network.interface);
            if let Err(e) = crate::network::configure_network_from_config(
                &network.interface,
                network.ip.as_deref(),
                network.gateway.as_deref(),
            )
            .await
            {
                error!("Failed to configure network: {}", e);
                return Ok(Response::new(GuestInitResponse {
                    result: Some(guest_init_response::Result::Error(GuestInitError {
                        reason: format!("Failed to configure network: {}", e),
                    })),
                }));
            }
        }

        if let Some(plan) = &req.ipv6 {
            crate::network::ipv6::configure(plan)
                .await
                .map_err(|e| Status::failed_precondition(e.to_string()))?;
        }

        // Mark as initialized
        init_state.initialized = true;
        mounted.commit();

        info!("✅ Guest initialized successfully");
        Ok(Response::new(GuestInitResponse {
            result: Some(guest_init_response::Result::Success(GuestInitSuccess {
                ipv6: req.ipv6,
            })),
        }))
    }

    async fn ping(&self, request: Request<PingRequest>) -> Result<Response<PingResponse>, Status> {
        debug!("Received ping request");
        let mut info = guest_info();
        if let Some(plan) = request.into_inner().ipv6 {
            if crate::network::ipv6::verify(&plan).await.unwrap_or(false) {
                info.ipv6 = Some(plan);
            }
        }
        Ok(Response::new(info))
    }

    async fn shutdown(
        &self,
        _request: Request<ShutdownRequest>,
    ) -> Result<Response<ShutdownResponse>, Status> {
        info!("Received shutdown request - graceful shutdown starting");

        // Host owns this teardown — tell the reaper's init-exit action to
        // stand down (it would otherwise race us with its own VM power-off).
        self.shutting_down
            .store(true, std::sync::atomic::Ordering::SeqCst);

        // Run teardown on a detached task so a caller timeout (dropping this
        // RPC future) cannot abort container shutdown, exit-record writes, or sync().
        let ssh_manager = std::sync::Arc::clone(&self.ssh_manager);
        let registry = self.registry.clone();
        let containers = std::sync::Arc::clone(&self.containers);
        let init_exits = std::sync::Arc::clone(&self.init_exits);
        let layout = self.layout.clone();

        tokio::spawn(async move {
            // Close SSH before draining the execution registry. The SSH lock
            // serializes draining with admitted configuration and restore calls.
            // Best-effort: a stuck session must not strand containers or skip the
            // filesystem sync that COW disk consistency on restart depends on.
            // `shutting_down` is already set, so nothing else would finish the
            // teardown if this returned.
            let quiesce = ssh_manager.shutdown().await.inspect_err(|error| {
                error!(%error, "SSH sessions did not quiesce; continuing guest teardown");
            });

            // Step 1: Gracefully stop all running executions (defer drain release
            // until after container shutdown and filesystem sync).
            info!("Stopping running executions...");
            registry
                .stop_all_processes(crate::service::exec::registry::SHUTDOWN_TIMEOUT_MS)
                .await;

            // Step 2: Gracefully shutdown all containers
            const CONTAINER_SHUTDOWN_TIMEOUT_MS: u64 = 2000;
            info!("Stopping containers...");
            let containers = containers.lock().await;
            for (container_id, container_arc) in containers.iter() {
                info!(container_id = %container_id, "Shutting down container");
                let container = container_arc.clone().lock_owned().await;
                match tokio::task::spawn_blocking(move || {
                    container.shutdown(CONTAINER_SHUTDOWN_TIMEOUT_MS)
                })
                .await
                {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => {
                        error!(container_id = %container_id, error = %e, "Failed to shutdown container");
                    }
                    Err(e) => {
                        error!(container_id = %container_id, error = %e, "Container shutdown task failed");
                    }
                }
            }
            drop(containers);

            // Step 2b: write each init's exit record before answering the host.
            //
            // Killing init above gets it reaped and its exit slot filled. The
            // reaper's action writes this record too, but on its own task, with
            // nothing here to wait for it — so this RPC writes the record itself.
            // Both writers derive it from the same level-triggered slot, so the
            // bytes agree whichever runs first; what this write adds is ordering:
            // the record is on disk before the RPC returns and the host reads the
            // exit file (its `stop()` reports that code as the box's exit status —
            // docker leaves ExitCode 137 after a `docker stop`).
            let init_exits: Vec<_> = init_exits
                .lock()
                .await
                .iter()
                .map(|(id, slot)| (id.clone(), slot.clone()))
                .collect();
            for (container_id, exit_slot) in init_exits {
                match tokio::time::timeout(
                    std::time::Duration::from_millis(CONTAINER_SHUTDOWN_TIMEOUT_MS),
                    exit_slot.get(),
                )
                .await
                {
                    Ok(status) => {
                        let record = boxlite_shared::layout::ExitRecord {
                            exit_code: status.shell_code(),
                        };
                        let exit_file = layout.shared().container(&container_id).exit_file();
                        if let Err(e) = record.write(&exit_file) {
                            warn!(container_id = %container_id, error = %e, "failed to write exit file");
                        }
                    }
                    Err(_) => {
                        warn!(container_id = %container_id, "init exit not observed in time; no exit record written")
                    }
                }
            }

            // Step 3: Sync all filesystems to ensure data is flushed to disk.
            // This is critical for COW disks to be in consistent state on restart.
            // Run before waiting for the optional log handoff so a stalled observer
            // cannot push sync past the shim's 3-second shutdown deadline.
            info!("Syncing filesystems...");
            unsafe {
                nix::libc::sync();
            }

            // Step 4: Release any remaining exec drains (now that container teardown
            // closed PID-namespace descendants) and complete the log handoff.
            registry.release_remaining_states().await;
            registry.logs.finish().await;

            // Report the degraded quiesce only now that containers are stopped,
            // exit records are written and the filesystems are synced.
            if let Err(error) = quiesce {
                return Err(Status::deadline_exceeded(format!(
                    "guest teardown completed but SSH sessions did not quiesce: {error}"
                )));
            }

            info!("Graceful shutdown complete");
            Ok(Response::new(ShutdownResponse {}))
        })
        .await
        .map_err(|error| Status::internal(format!("guest teardown task failed: {error}")))?
    }

    /// Quiesce all writable filesystems (FIFREEZE ioctl).
    ///
    /// Atomically flushes dirty pages and blocks new writes on each filesystem.
    /// Follows QEMU guest-agent's `guest-fsfreeze-freeze` protocol.
    async fn quiesce(
        &self,
        _request: Request<QuiesceRequest>,
    ) -> Result<Response<QuiesceResponse>, Status> {
        info!("Received quiesce request — freezing filesystems");

        // Hold the lock across freeze so concurrent quiesce/thaw calls are
        // serialized and previously frozen mount points are never overwritten.
        let mut stored = self.frozen_mounts.lock().await;
        let frozen_count = crate::storage::fsfreeze::freeze_filesystems_into(&mut stored);

        Ok(Response::new(QuiesceResponse { frozen_count }))
    }

    /// Thaw previously quiesced filesystems (FITHAW ioctl).
    ///
    /// Unblocks writes on all filesystems frozen by the last Quiesce call.
    async fn thaw(&self, _request: Request<ThawRequest>) -> Result<Response<ThawResponse>, Status> {
        info!("Received thaw request — thawing filesystems");

        let mut stored = self.frozen_mounts.lock().await;
        let thawed_count = crate::storage::fsfreeze::thaw_filesystems(&stored);
        stored.clear();

        Ok(Response::new(ThawResponse { thawed_count }))
    }

    async fn cpu_resources(
        &self,
        request: Request<boxlite_shared::CpuResourcesRequest>,
    ) -> Result<Response<boxlite_shared::CpuResourcesResponse>, Status> {
        let request = request.into_inner();
        let permit = self
            .cpu_resize
            .clone()
            .try_acquire_owned()
            .map_err(|_| Status::unavailable("CPU operation in progress"))?;
        let task = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let runner = crate::container::zygote::ZYGOTE
                .get()
                .ok_or("container runner unavailable")?;
            runner
                .set_cpu_quota(request.container_id, request.quota_us)
                .map_err(|e| e.to_string())?;
            let online = crate::cpus::Cpus::new(crate::cpus::SYSFS_CPUS)
                .set_online_count(request.online_count as usize)
                .map_err(|e| e.to_string())?;
            Ok::<_, String>(Response::new(boxlite_shared::CpuResourcesResponse {
                online,
            }))
        });
        tokio::time::timeout(SET_ONLINE_CPUS_TIMEOUT, task)
            .await
            .map_err(|_| Status::deadline_exceeded("CPU resources timed out"))?
            .map_err(|e| Status::internal(e.to_string()))?
            .map_err(Status::failed_precondition)
    }

    /// Brings CPUs online or offline so the lowest `count` are online.
    async fn set_online_cpus(
        &self,
        request: Request<SetOnlineCpusRequest>,
    ) -> Result<Response<SetOnlineCpusResponse>, Status> {
        let count = request.into_inner().count;
        info!(count, "Setting online CPUs");
        let online = set_online_cpus_at(
            self.cpu_resize.clone(),
            crate::cpus::SYSFS_CPUS.into(),
            count,
            SET_ONLINE_CPUS_TIMEOUT,
        )
        .await
        .map_err(Status::from)?;
        Ok(Response::new(SetOnlineCpusResponse { online }))
    }

    /// Correct CLOCK_REALTIME from host-sampled UTC when drift exceeds 100ms.
    ///
    /// Success means no adjustment was needed or the kernel accepted the
    /// setting. Validation, clock reads, and clock setting failures propagate
    /// to the host.
    async fn sync_clock(
        &self,
        request: Request<SyncClockRequest>,
    ) -> Result<Response<SyncClockResponse>, Status> {
        if !self.host_vsock {
            return Err(Status::permission_denied("clock sync requires host vsock"));
        }
        let ts = match sync_clock_timespec(request.into_inner()) {
            Ok(ts) => ts,
            Err(reject) => return Err(Status::invalid_argument(reject.reason())),
        };
        let mut current = nix::libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: current is a valid writable timespec for clock_gettime.
        if unsafe { nix::libc::clock_gettime(nix::libc::CLOCK_REALTIME, &mut current) } != 0 {
            let error = std::io::Error::last_os_error();
            error!(%error, "clock_gettime(CLOCK_REALTIME) failed");
            return Err(Status::internal(format!(
                "clock_gettime(CLOCK_REALTIME) failed: {error}"
            )));
        }
        if !clock_correction_needed(&ts, &current) {
            return Ok(Response::new(SyncClockResponse {}));
        }
        if let Err(error) = set_system_clock(&ts) {
            error!(%error, "clock_settime(CLOCK_REALTIME) rejected the host time");
            return Err(clock_settime_status(&error));
        }
        info!(
            sec = ts.tv_sec,
            nsec = ts.tv_nsec,
            "Guest system clock set to host UTC"
        );
        Ok(Response::new(SyncClockResponse {}))
    }

    async fn memory_observation(
        &self,
        request: Request<boxlite_shared::MemoryObservationRequest>,
    ) -> Result<Response<boxlite_shared::MemoryObservationResponse>, Status> {
        if !self.host_vsock {
            return Err(Status::permission_denied(
                "memory observation requires host vsock",
            ));
        }
        if request.into_inner().qualify && !supports_memory_observation() {
            return Err(Status::failed_precondition(
                "online memory resize requires the qualified BoxLite kernel, a bound virtio-mem driver, 128 MiB blocks and automatic onlining",
            ));
        }
        let managed_bytes = nix::sys::sysinfo::sysinfo()
            .map_err(|error| Status::internal(error.to_string()))?
            .ram_total();
        Ok(Response::new(boxlite_shared::MemoryObservationResponse {
            version: 2,
            managed_bytes,
        }))
    }

    async fn set_container_memory_limit(
        &self,
        request: Request<SetContainerMemoryLimitRequest>,
    ) -> Result<Response<SetContainerMemoryLimitResponse>, Status> {
        if !self.host_vsock {
            return Err(Status::permission_denied(
                "container memory limit update requires host vsock",
            ));
        }
        let req = request.into_inner();
        if req.container_id.is_empty() || req.memory_limit_bytes == 0 {
            return Err(Status::invalid_argument(
                "container_id must be non-empty and memory_limit_bytes must be positive",
            ));
        }
        let container_arc = {
            let containers = self.containers.lock().await;
            containers.get(&req.container_id).cloned()
        }
        .ok_or_else(|| Status::not_found(format!("container {} not found", req.container_id)))?;
        let limit_bytes = req.memory_limit_bytes;
        let container = container_arc.lock_owned().await;
        tokio::task::spawn_blocking(move || container.set_memory_max(limit_bytes))
            .await
            .map_err(|error| {
                Status::internal(format!("container memory limit task failed: {error}"))
            })?
            .map_err(|error| match error {
                boxlite_shared::BoxliteError::InvalidArgument(msg) => Status::invalid_argument(msg),
                boxlite_shared::BoxliteError::NotFound(msg) => Status::not_found(msg),
                boxlite_shared::BoxliteError::Unsupported(msg) => Status::failed_precondition(msg),
                other => {
                    Status::internal(format!("failed to update container memory limit: {other}"))
                }
            })?;
        Ok(Response::new(SetContainerMemoryLimitResponse {}))
    }

    async fn resize_filesystem(
        &self,
        request: Request<ResizeFilesystemRequest>,
    ) -> Result<Response<ResizeFilesystemResponse>, Status> {
        use std::os::unix::fs::FileTypeExt;
        use std::path::Path;
        use std::time::Duration;

        let request = request.into_inner();
        if request.device != "/dev/vda"
            || request.minimum_bytes == 0
            || !request.minimum_bytes.is_multiple_of(512)
        {
            return Err(Status::invalid_argument(
                "resize requires /dev/vda and a positive sector-aligned capacity",
            ));
        }
        let initialized = self.init_state.lock().await.initialized;
        if !initialized || self.shutting_down.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(Status::failed_precondition(
                "guest must be initialized and running",
            ));
        }
        // Let resize2fs finish and be reaped even if the RPC is cancelled.
        tokio::spawn(async move {
            let device = Path::new("/dev/vda");
            let metadata = tokio::fs::symlink_metadata(device).await.map_err(|error| {
                Status::failed_precondition(format!("root disk unavailable: {error}"))
            })?;
            if !metadata.file_type().is_block_device() {
                return Err(Status::failed_precondition(
                    "root disk must be a block device",
                ));
            }
            wait_for_disk_capacity(
                Path::new("/sys/class/block/vda/size"),
                request.minimum_bytes,
                Duration::from_secs(10),
            )
            .await
            .map_err(|error| *error)?;
            info!(device = %device.display(), "Resizing ext4 to fill disk");
            let output = crate::service::exec::executor::GuestExecutor
                .run_command(
                    format!("{}/resize2fs", boxlite_shared::layout::BIN_DIR),
                    vec![request.device],
                )
                .await
                .map_err(|error| Status::internal(error.to_string()))?;
            if !output.status.success() {
                return Err(Status::internal(format!(
                    "resize2fs failed on {} (exit {}): {}",
                    device.display(),
                    output.status.shell_code(),
                    String::from_utf8_lossy(&output.stderr).trim()
                )));
            }
            info!(
                "Filesystem resize completed: {}",
                String::from_utf8_lossy(&output.stdout).trim()
            );
            Ok(Response::new(ResizeFilesystemResponse {}))
        })
        .await
        .map_err(|error| Status::internal(format!("resize task failed: {error}")))?
    }

    async fn get_metrics(
        &self,
        request: Request<GetMetricsRequest>,
    ) -> Result<Response<GetMetricsResponse>, Status> {
        let request = request.into_inner();
        let requested_id = request.container_id.filter(|id| !id.is_empty());
        let selected = {
            let containers = self.containers.lock().await;
            match requested_id {
                Some(id) => containers.get(&id).cloned(),
                None if containers.len() == 1 => containers.values().next().cloned(),
                None => None,
            }
        };
        let disk_rootfs = match selected {
            Some(container) => container
                .lock()
                .await
                .disk_rootfs()
                .map(std::path::Path::to_path_buf),
            None => None,
        };
        let response = tokio::task::spawn_blocking(move || collect_metrics(disk_rootfs.as_deref()))
            .await
            .map_err(|error| Status::internal(format!("metrics task failed: {error}")))?;
        Ok(Response::new(response))
    }
}

/// Why a host-supplied timestamp was rejected.
///
/// The host is the clock authority: the RPC arrives over the host control
/// socket with a stamp the host sampled, and a guest-side ahead bound could
/// only reject legitimate corrections after long host suspends. Validation
/// stays structural.
#[derive(Debug)]
enum SyncClockReject {
    NanosOutOfRange(i32),
    BeforeEpoch,
}

impl SyncClockReject {
    fn reason(&self) -> String {
        match self {
            Self::NanosOutOfRange(nanos) => {
                format!("nanos out of range 0-999999999: {nanos}")
            }
            Self::BeforeEpoch => "unix_sec must be after the Unix epoch".into(),
        }
    }
}

fn supports_memory_observation() -> bool {
    supports_memory_observation_in(std::path::Path::new("/proc"), std::path::Path::new("/sys"))
}

fn supports_memory_observation_in(proc_root: &std::path::Path, sys_root: &std::path::Path) -> bool {
    let release =
        std::fs::read_to_string(proc_root.join("sys/kernel/osrelease")).unwrap_or_default();
    let block_size =
        std::fs::read_to_string(sys_root.join("devices/system/memory/block_size_bytes"))
            .ok()
            .and_then(|value| u64::from_str_radix(value.trim(), 16).ok());
    let auto_online =
        std::fs::read_to_string(sys_root.join("devices/system/memory/auto_online_blocks"))
            .unwrap_or_default();
    let driver_bound =
        std::fs::read_dir(sys_root.join("bus/virtio/drivers/virtio_mem")).is_ok_and(|entries| {
            entries.flatten().any(|entry| {
                entry.file_name().to_str().is_some_and(|name| {
                    name.strip_prefix("virtio")
                        .is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
                })
            })
        });
    release.trim().split('-').next() == Some("6.12.110")
        && block_size == Some(128 << 20)
        && matches!(
            auto_online.trim(),
            "online" | "online_movable" | "online_kernel"
        )
        && driver_bound
}

/// Validate a host-supplied UTC instant into a `timespec`.
///
/// Structural bounds only: the nanosecond part must be a valid subsecond
/// offset and the instant must sit after the epoch. The host is the clock
/// authority — the stamp is what the host sampled — and a guest-side bound
/// on how far ahead it may sit would reject legitimate corrections after
/// long host suspends, so any post-epoch instant is accepted.
fn sync_clock_timespec(request: SyncClockRequest) -> Result<nix::libc::timespec, SyncClockReject> {
    const NANOS_UPPER_BOUND: i32 = 999_999_999;

    let SyncClockRequest { unix_sec, nanos } = request;
    if !(0..=NANOS_UPPER_BOUND).contains(&nanos) {
        return Err(SyncClockReject::NanosOutOfRange(nanos));
    }
    if unix_sec <= 0 {
        return Err(SyncClockReject::BeforeEpoch);
    }
    Ok(nix::libc::timespec {
        tv_sec: unix_sec,
        tv_nsec: i64::from(nanos),
    })
}

fn clock_correction_needed(host: &nix::libc::timespec, guest: &nix::libc::timespec) -> bool {
    let delta = (i128::from(host.tv_sec) - i128::from(guest.tv_sec)) * 1_000_000_000
        + i128::from(host.tv_nsec)
        - i128::from(guest.tv_nsec);
    delta.abs() > 100_000_000
}

/// Set the guest system clock. Returns the raw OS error for callers to map.
fn set_system_clock(ts: &nix::libc::timespec) -> Result<(), std::io::Error> {
    // SAFETY: clock_settime only reads the timespec; there are no other inputs.
    let rc = unsafe { nix::libc::clock_settime(nix::libc::CLOCK_REALTIME, ts) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Map a `clock_settime` failure to the RPC status the host should see.
fn clock_settime_status(error: &std::io::Error) -> Status {
    match error.kind() {
        std::io::ErrorKind::PermissionDenied => Status::permission_denied(format!(
            "the guest agent lacks permission to set the system clock: {error}"
        )),
        std::io::ErrorKind::InvalidInput => {
            Status::invalid_argument(format!("the kernel rejected the timestamp: {error}"))
        }
        _ => Status::internal(format!("clock_settime(CLOCK_REALTIME) failed: {error}")),
    }
}

async fn wait_for_disk_capacity(
    size_path: &std::path::Path,
    minimum_bytes: u64,
    timeout: std::time::Duration,
) -> Result<(), Box<Status>> {
    tokio::time::timeout(timeout, async {
        loop {
            let text = tokio::fs::read_to_string(size_path)
                .await
                .map_err(|error| Status::internal(format!("read root disk capacity: {error}")))?;
            let bytes = text
                .trim()
                .parse::<u64>()
                .ok()
                .and_then(|sectors| sectors.checked_mul(512))
                .ok_or_else(|| Status::internal("invalid root disk capacity"))?;
            if bytes >= minimum_bytes {
                return Ok::<(), Box<Status>>(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| Status::deadline_exceeded("kernel has not observed the grown root disk"))?
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;
    use crate::layout::GuestLayout;
    use crate::reaper::ExitSlot;
    use crate::service::exec::exec_handle::ExitStatus;

    #[tokio::test]
    async fn resize_filesystem_rejects_other_devices_and_uninitialized_guests() {
        let root = tempfile::tempdir().unwrap();
        let server = GuestServer::new(GuestLayout::with_base(root.path()));
        for (device, minimum_bytes) in [
            ("/dev/vdb", 1024),
            ("/dev/../dev/vda", 1024),
            ("/tmp/disk", 1024),
            ("/dev/vda", 0),
            ("/dev/vda", 513),
        ] {
            let error = server
                .resize_filesystem(Request::new(ResizeFilesystemRequest {
                    device: device.into(),
                    minimum_bytes,
                }))
                .await
                .unwrap_err();
            assert_eq!(error.code(), tonic::Code::InvalidArgument);
        }
        let error = server
            .resize_filesystem(Request::new(ResizeFilesystemRequest {
                device: "/dev/vda".into(),
                minimum_bytes: 1024,
            }))
            .await
            .unwrap_err();
        assert_eq!(error.code(), tonic::Code::FailedPrecondition);
    }

    #[tokio::test]
    async fn resize_filesystem_waits_for_kernel_capacity_and_bounds_the_wait() {
        use std::time::Duration;
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("size");
        tokio::fs::write(&path, "2\n").await.unwrap();
        let wait = wait_for_disk_capacity(&path, 2048, Duration::from_secs(1));
        tokio::pin!(wait);
        assert!(tokio::time::timeout(Duration::from_millis(30), &mut wait)
            .await
            .is_err());
        tokio::fs::write(&path, "4\n").await.unwrap();
        wait.await.unwrap();
        assert_eq!(
            wait_for_disk_capacity(&path, 4096, Duration::from_millis(20))
                .await
                .unwrap_err()
                .code(),
            tonic::Code::DeadlineExceeded
        );
        for invalid in ["garbage", "18446744073709551615"] {
            tokio::fs::write(&path, invalid).await.unwrap();
            assert_eq!(
                wait_for_disk_capacity(&path, 2048, Duration::from_secs(1))
                    .await
                    .unwrap_err()
                    .code(),
                tonic::Code::Internal
            );
        }
    }

    /// A quiesce that fails must not strand the rest of the teardown: the exit
    /// record still reaches disk, and the failure is reported afterwards.
    #[tokio::test]
    async fn shutdown_writes_exit_records_when_ssh_fails_to_quiesce() {
        crate::test_syscalls::deny(nix::libc::SYS_sync);
        let root = tempfile::tempdir().expect("tempdir");
        let server = GuestServer::new(GuestLayout::with_base(root.path()));
        let exit_file = server.layout.shared().container("c1").exit_file();
        std::fs::create_dir_all(exit_file.parent().expect("container root"))
            .expect("container dir");
        server
            .init_exits
            .lock()
            .await
            .insert("c1".to_string(), ExitSlot::settled(ExitStatus::Code(7)));

        let _cleanup = server.ssh_manager.pending_cleanup_for_test().await;
        let status = server
            .shutdown(Request::new(ShutdownRequest {}))
            .await
            .expect_err("a failed quiesce is reported to the host");

        assert_eq!(status.code(), tonic::Code::DeadlineExceeded);
        let written = boxlite_shared::layout::ExitRecord::read(&exit_file);
        assert_eq!(written.map(|record| record.exit_code), Some(7));
    }

    /// Cancelling the Shutdown RPC future mid-flight (e.g. host RPC timeout)
    /// must not abort background teardown or skip writing exit records.
    #[tokio::test]
    async fn shutdown_completes_teardown_when_rpc_future_is_dropped() {
        crate::test_syscalls::deny(nix::libc::SYS_sync);
        let root = tempfile::tempdir().expect("tempdir");
        let server = GuestServer::new(GuestLayout::with_base(root.path()));
        let exit_file = server.layout.shared().container("c1").exit_file();
        std::fs::create_dir_all(exit_file.parent().expect("container root"))
            .expect("container dir");
        server
            .init_exits
            .lock()
            .await
            .insert("c1".to_string(), ExitSlot::settled(ExitStatus::Code(7)));

        let cleanup = server.ssh_manager.pending_cleanup_for_test().await;
        tokio::select! {
            biased;
            res = server.shutdown(Request::new(ShutdownRequest {})) => {
                panic!("shutdown completed before cancellation: {res:?}");
            }
            _ = tokio::time::sleep(std::time::Duration::from_millis(20)) => {}
        }
        assert!(server
            .shutting_down
            .load(std::sync::atomic::Ordering::SeqCst));
        drop(cleanup);

        let record = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if let Some(record) = boxlite_shared::layout::ExitRecord::read(&exit_file) {
                    return record;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("teardown should finish and write exit record after RPC cancellation");
        assert_eq!(record.exit_code, 7);
    }

    /// Shutdown must keep `init_exits` populated so concurrent or subsequent
    /// `init_exit_code` lookups still observe the container's exit status.
    #[tokio::test]
    async fn shutdown_preserves_init_exits_after_writing_exit_records() {
        crate::test_syscalls::deny(nix::libc::SYS_sync);
        let root = tempfile::tempdir().expect("tempdir");
        let server = GuestServer::new(GuestLayout::with_base(root.path()));
        let exit_file = server.layout.shared().container("c1").exit_file();
        std::fs::create_dir_all(exit_file.parent().expect("container root"))
            .expect("container dir");
        server
            .init_exits
            .lock()
            .await
            .insert("c1".to_string(), ExitSlot::settled(ExitStatus::Code(7)));

        server
            .shutdown(Request::new(ShutdownRequest {}))
            .await
            .expect("shutdown succeeds");

        assert_eq!(server.init_exit_code("c1").await, Some(7));
        let written = boxlite_shared::layout::ExitRecord::read(&exit_file);
        assert_eq!(written.map(|record| record.exit_code), Some(7));
    }

    /// Structural bounds only: a bad subsecond part or a pre-epoch instant
    /// are rejected, while past instants, today's host time, and stamps far
    /// ahead (a long host suspend) are accepted unchanged.
    #[test]
    fn sync_clock_rejects_invalid_timestamps() {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock is after the epoch")
            .as_secs() as i64;

        for (unix_sec, nanos) in [(1, -1), (1, 1_000_000_000)] {
            assert!(matches!(
                sync_clock_timespec(SyncClockRequest { unix_sec, nanos }),
                Err(SyncClockReject::NanosOutOfRange(_))
            ));
        }
        for unix_sec in [0, -5] {
            assert!(matches!(
                sync_clock_timespec(SyncClockRequest { unix_sec, nanos: 0 }),
                Err(SyncClockReject::BeforeEpoch)
            ));
        }
        // A host that slept longer than a day is still authoritative; the
        // stamp far ahead of the guest clock must be accepted.
        let long_suspend = sync_clock_timespec(SyncClockRequest {
            unix_sec: now + 90_000,
            nanos: 0,
        })
        .expect("a host stamp ahead by more than a day is accepted");
        assert_eq!(long_suspend.tv_sec, now + 90_000);

        let behind = sync_clock_timespec(SyncClockRequest {
            unix_sec: now - 100_000,
            nanos: 500,
        })
        .expect("a past host instant is accepted");
        assert_eq!(behind.tv_sec, now - 100_000);
        let fresh = sync_clock_timespec(SyncClockRequest {
            unix_sec: now,
            nanos: 0,
        })
        .expect("the host's current instant is accepted");
        assert_eq!((fresh.tv_sec, fresh.tv_nsec), (now, 0));
    }

    #[test]
    fn sync_clock_corrects_only_beyond_100ms_in_both_directions() {
        // Include a second boundary and timestamps near the i64 limit to
        // exercise subtraction without overflowing seconds or nanoseconds.
        for (seconds, nanos) in [(10, 500_000_000), (10, 950_000_000), (i64::MAX - 1, 0)] {
            let earlier = nix::libc::timespec {
                tv_sec: seconds,
                tv_nsec: nanos,
            };
            for delta in [0, 99_999_999, 100_000_000, 100_000_001] {
                let later = nix::libc::timespec {
                    tv_sec: seconds + (nanos + delta) / 1_000_000_000,
                    tv_nsec: (nanos + delta) % 1_000_000_000,
                };
                let expected = delta > 100_000_000;
                assert_eq!(clock_correction_needed(&later, &earlier), expected);
                assert_eq!(clock_correction_needed(&earlier, &later), expected);
            }
        }
    }

    #[tokio::test]
    async fn memory_observation_rejects_a_live_unix_transport() {
        let root = tempfile::tempdir().unwrap();
        let socket = root.path().join("guest.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let server = std::sync::Arc::new(GuestServer::new(GuestLayout::with_base(root.path())));
        assert!(!server.host_vsock);
        let task = tokio::spawn(async move {
            tonic::transport::Server::builder()
                .add_service(boxlite_shared::GuestServer::from_arc(server))
                .serve_with_incoming(tokio_stream::wrappers::UnixListenerStream::new(listener))
                .await
        });
        let result = tokio::time::timeout(std::time::Duration::from_secs(5), async move {
            let channel = tonic::transport::Endpoint::from_static("http://[::1]:50051")
                .connect_with_connector(tower::service_fn(move |_| {
                    let socket = socket.clone();
                    async move {
                        tokio::net::UnixStream::connect(socket)
                            .await
                            .map(hyper_util::rt::TokioIo::new)
                    }
                }))
                .await
                .unwrap();
            let mut guest = boxlite_shared::GuestClient::new(channel);
            guest
                .ping(boxlite_shared::PingRequest::default())
                .await
                .unwrap();
            guest
                .memory_observation(boxlite_shared::MemoryObservationRequest { qualify: false })
                .await
        })
        .await;
        task.abort();
        assert_eq!(
            result.unwrap().unwrap_err().code(),
            tonic::Code::PermissionDenied
        );
    }

    fn write_memory_observation_sysfs(
        proc_root: &std::path::Path,
        sys_root: &std::path::Path,
        osrelease: Option<&str>,
        block_size_hex: Option<&str>,
        auto_online: Option<&str>,
        driver_entries: &[&str],
    ) {
        if let Some(release) = osrelease {
            let path = proc_root.join("sys/kernel/osrelease");
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, release).unwrap();
        }
        let memory_dir = sys_root.join("devices/system/memory");
        std::fs::create_dir_all(&memory_dir).unwrap();
        if let Some(block_size) = block_size_hex {
            std::fs::write(memory_dir.join("block_size_bytes"), block_size).unwrap();
        }
        if let Some(policy) = auto_online {
            std::fs::write(memory_dir.join("auto_online_blocks"), policy).unwrap();
        }
        if !driver_entries.is_empty() {
            let driver_dir = sys_root.join("bus/virtio/drivers/virtio_mem");
            std::fs::create_dir_all(&driver_dir).unwrap();
            for entry in driver_entries {
                std::fs::write(driver_dir.join(entry), "").unwrap();
            }
        }
    }

    #[test]
    fn supports_memory_observation_in_checks_all_qualification_gates() {
        for (release, policy) in [
            ("6.12.110\n", "online\n"),
            ("6.12.110-boxlite\n", "online_movable\n"),
            ("6.12.110-1\n", "online_kernel\n"),
        ] {
            let root = tempfile::tempdir().unwrap();
            let proc_root = root.path().join("proc");
            let sys_root = root.path().join("sys");
            write_memory_observation_sysfs(
                &proc_root,
                &sys_root,
                Some(release),
                Some("8000000\n"),
                Some(policy),
                &["virtio0"],
            );
            assert!(
                supports_memory_observation_in(&proc_root, &sys_root),
                "expected {release:?} with {policy:?} to qualify"
            );
        }

        struct QualificationFailureCase<'a> {
            name: &'a str,
            release: Option<&'a str>,
            block_size: Option<&'a str>,
            policy: Option<&'a str>,
            drivers: &'a [&'a str],
        }
        let failure_cases = [
            QualificationFailureCase {
                name: "old kernel",
                release: Some("6.12.109\n"),
                block_size: Some("8000000\n"),
                policy: Some("online\n"),
                drivers: &["virtio0"],
            },
            QualificationFailureCase {
                name: "unparseable kernel",
                release: Some("invalid\n"),
                block_size: Some("8000000\n"),
                policy: Some("online\n"),
                drivers: &["virtio0"],
            },
            QualificationFailureCase {
                name: "missing osrelease",
                release: None,
                block_size: Some("8000000\n"),
                policy: Some("online\n"),
                drivers: &["virtio0"],
            },
            QualificationFailureCase {
                name: "missing virtio_mem",
                release: Some("6.12.110\n"),
                block_size: Some("8000000\n"),
                policy: Some("online\n"),
                drivers: &[],
            },
            QualificationFailureCase {
                name: "non-device driver entries",
                release: Some("6.12.110\n"),
                block_size: Some("8000000\n"),
                policy: Some("online\n"),
                drivers: &["virtio", "virtioabc", "module"],
            },
            QualificationFailureCase {
                name: "wrong block size",
                release: Some("6.12.110\n"),
                block_size: Some("4000000\n"),
                policy: Some("online\n"),
                drivers: &["virtio0"],
            },
            QualificationFailureCase {
                name: "invalid block size hex",
                release: Some("6.12.110\n"),
                block_size: Some("not-hex\n"),
                policy: Some("online\n"),
                drivers: &["virtio0"],
            },
            QualificationFailureCase {
                name: "missing block size",
                release: Some("6.12.110\n"),
                block_size: None,
                policy: Some("online\n"),
                drivers: &["virtio0"],
            },
            QualificationFailureCase {
                name: "offline auto_online_blocks",
                release: Some("6.12.110\n"),
                block_size: Some("8000000\n"),
                policy: Some("offline\n"),
                drivers: &["virtio0"],
            },
            QualificationFailureCase {
                name: "missing auto_online_blocks",
                release: Some("6.12.110\n"),
                block_size: Some("8000000\n"),
                policy: None,
                drivers: &["virtio0"],
            },
        ];
        for case in failure_cases {
            let root = tempfile::tempdir().unwrap();
            let proc_root = root.path().join("proc");
            let sys_root = root.path().join("sys");
            write_memory_observation_sysfs(
                &proc_root,
                &sys_root,
                case.release,
                case.block_size,
                case.policy,
                case.drivers,
            );
            assert!(
                !supports_memory_observation_in(&proc_root, &sys_root),
                "expected failure case {} to return false",
                case.name
            );
        }
    }

    #[tokio::test]
    async fn memory_observation_returns_total_ram_and_enforces_qualification() {
        let root = tempfile::tempdir().unwrap();
        let mut server = GuestServer::new(GuestLayout::with_base(root.path()));
        server.host_vsock = true;

        let response = server
            .memory_observation(Request::new(boxlite_shared::MemoryObservationRequest {
                qualify: false,
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(response.version, 2);
        assert!(response.managed_bytes > 0);

        if !supports_memory_observation() {
            let status = server
                .memory_observation(Request::new(boxlite_shared::MemoryObservationRequest {
                    qualify: true,
                }))
                .await
                .unwrap_err();
            assert_eq!(status.code(), tonic::Code::FailedPrecondition);
        }
    }

    #[tokio::test]
    async fn sync_clock_within_tolerance_succeeds_without_clock_permission() {
        crate::test_syscalls::deny(nix::libc::SYS_clock_settime);
        let root = tempfile::tempdir().expect("tempdir");
        let mut server = GuestServer::new(GuestLayout::with_base(root.path()));
        server.host_vsock = true;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock after epoch");
        server
            .sync_clock(Request::new(SyncClockRequest {
                unix_sec: now.as_secs() as i64,
                nanos: now.subsec_nanos() as i32,
            }))
            .await
            .expect("a current timestamp needs no clock_settime permission");
    }

    #[tokio::test]
    async fn sync_clock_rejects_invalid_requests_before_setting_clock() {
        crate::test_syscalls::deny(nix::libc::SYS_clock_settime);
        let root = tempfile::tempdir().expect("tempdir");
        let mut server = GuestServer::new(GuestLayout::with_base(root.path()));
        server.host_vsock = true;
        for (unix_sec, nanos) in [(1, -1), (1, 1_000_000_000), (0, 0), (-1, 0)] {
            let status = server
                .sync_clock(Request::new(SyncClockRequest { unix_sec, nanos }))
                .await
                .expect_err("invalid timestamps must fail before clock_settime");
            assert_eq!(status.code(), tonic::Code::InvalidArgument);
        }
    }

    /// A guest that cannot set the clock (here: seccomp EPERM, standing in
    /// for the non-root agent) must fail the RPC instead of reporting a
    /// correction it did not apply.
    #[tokio::test]
    async fn sync_clock_propagates_clock_settime_denial() {
        crate::test_syscalls::deny(nix::libc::SYS_clock_settime);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock is after the epoch")
            .as_secs() as i64;

        let root = tempfile::tempdir().expect("tempdir");
        let mut server = GuestServer::new(GuestLayout::with_base(root.path()));
        server.host_vsock = true;
        let status = server
            .sync_clock(Request::new(SyncClockRequest {
                unix_sec: now + 90_000,
                nanos: 0,
            }))
            .await
            .expect_err("a denied clock_settime must fail the RPC");

        assert_eq!(status.code(), tonic::Code::PermissionDenied);
    }

    #[tokio::test]
    async fn get_metrics_omits_disk_for_non_disk_container_and_reports_for_disk() {
        let root = tempfile::tempdir().expect("tempdir");
        let server = GuestServer::new(GuestLayout::with_base(root.path()));

        // No container registered: omits disk metrics.
        let empty = server
            .get_metrics(Request::new(GetMetricsRequest::default()))
            .await
            .expect("empty guest get_metrics succeeds")
            .into_inner();
        assert_eq!(empty.disk_used_bytes, None);
        assert_eq!(empty.disk_total_bytes, None);

        // Register a container with Disk strategy pointing to a real directory.
        let disk_dir = root.path().join("shared_rootfs");
        std::fs::create_dir_all(&disk_dir).unwrap();
        let mut container = crate::container::Container::for_unit_test(
            "c1",
            disk_dir.clone(),
            root.path().join("bundle"),
        );
        container.set_disk_rootfs(disk_dir);
        server.containers.lock().await.insert(
            "c1".into(),
            std::sync::Arc::new(tokio::sync::Mutex::new(container)),
        );

        let with_disk = server
            .get_metrics(Request::new(GetMetricsRequest::default()))
            .await
            .expect("disk guest get_metrics succeeds")
            .into_inner();
        assert!(with_disk.disk_total_bytes.is_some());
        assert!(with_disk.disk_used_bytes.is_some());
    }

    #[tokio::test]
    async fn set_container_memory_limit_rejects_non_host_vsock_invalid_args_and_unknown_container()
    {
        let root = tempfile::tempdir().expect("tempdir");
        let mut server = GuestServer::new(GuestLayout::with_base(root.path()));
        assert!(!server.host_vsock);

        let denied = server
            .set_container_memory_limit(Request::new(SetContainerMemoryLimitRequest {
                container_id: "c1".into(),
                memory_limit_bytes: 256 << 20,
            }))
            .await
            .expect_err("non-host-vsock peer must be rejected");
        assert_eq!(denied.code(), tonic::Code::PermissionDenied);

        server.host_vsock = true;

        for (container_id, memory_limit_bytes) in [("", 256 << 20), ("c1", 0), ("", 0)] {
            let invalid = server
                .set_container_memory_limit(Request::new(SetContainerMemoryLimitRequest {
                    container_id: container_id.into(),
                    memory_limit_bytes,
                }))
                .await
                .expect_err("empty container_id or zero limit must be rejected");
            assert_eq!(invalid.code(), tonic::Code::InvalidArgument);
        }

        let missing = server
            .set_container_memory_limit(Request::new(SetContainerMemoryLimitRequest {
                container_id: "missing".into(),
                memory_limit_bytes: 256 << 20,
            }))
            .await
            .expect_err("unknown container_id must be rejected");
        assert_eq!(missing.code(), tonic::Code::NotFound);
    }
}

#[cfg(test)]
#[path = "../tests/set_online_cpus.rs"]
mod set_online_cpus_tests;
