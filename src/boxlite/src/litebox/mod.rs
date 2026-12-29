//! LiteBox - Individual box lifecycle management
//!
//! Provides lazy initialization and execution capabilities for isolated boxes.

pub(crate) mod archive;
mod attach;
use crate::telemetry::usage::{Operation, options as usage_options};
pub(crate) mod box_impl;
pub(crate) mod checkpoint;
mod clone_export;
pub(crate) mod config;
pub mod copy;
mod crash_report;
mod exec;
mod executions;
mod init;
pub(crate) mod local_snapshot;
mod manager;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod memory_resize;
pub(crate) mod migration;
pub(crate) mod mounts;
mod network;
pub(crate) mod ports;
mod resize;
mod snapshot;
pub(crate) mod snapshot_mgr;
mod ssh;
pub(crate) mod state;
mod watcher;

pub use attach::AttachOptions;
pub use copy::CopyOptions;
pub(crate) use crash_report::CrashReport;
pub use exec::{
    BoxCommand, DEFAULT_SYNC_EXEC_MAX_OUTPUT_BYTES, DEFAULT_SYNC_EXEC_TIMEOUT_SECS, ExecResult,
    ExecStderr, ExecStdin, ExecStdout, Execution, ExecutionId, ExecutionInfo,
    MAX_SYNC_EXEC_MAX_OUTPUT_BYTES, MAX_SYNC_EXEC_TIMEOUT_SECS, MIN_SYNC_EXEC_MAX_OUTPUT_BYTES,
    MIN_SYNC_EXEC_TIMEOUT_SECS, SyncExecResult, collect_sync_execution, validate_sync_exec,
};
pub use executions::ExecutionsHandle;
pub(crate) use manager::BoxManager;
pub use mounts::{MountHandle, MountInfo, MountOptions, MountState};
pub use network::{
    BoxConnection, BoxReader, BoxTunnel, BoxWriter, NetworkHandle, SocketAddress, TunnelForwarder,
    TunnelOptions,
};
pub use resize::ResizeOptions;
pub use snapshot::SnapshotHandle;
pub use ssh::{
    SshAccount, SshCaConfig, SshConfig, SshHandle, SshStatus, SshUsageBatch, SshUsageEvent,
};
pub use state::{BoxResources, BoxState, BoxStatus, HealthState, HealthStatus};

pub(crate) use box_impl::SharedBoxImpl;
pub(crate) use init::BoxBuilder;
pub(crate) use local_snapshot::LocalSnapshotBackend;
pub(crate) use watcher::BoxWatchers;

use std::path::Path;
use std::sync::Arc;

use crate::metrics::BoxMetrics;
use crate::runtime::backend::{BoxBackend, BoxNetworkBackend, SnapshotBackend};
use crate::runtime::options::{BoxArchive, CloneOptions, ExportOptions};
use crate::{BoxID, BoxInfo};
use boxlite_shared::errors::{BoxliteError, BoxliteResult};
pub use config::BoxConfig;

/// LiteBox - Handle to a box.
///
/// Thin wrapper delegating to a `BoxBackend` implementation.
/// Local backend: `BoxImpl` (VM-backed). REST backend: `RestBox` (HTTP-backed).
///
/// Following the same pattern as BoxliteRuntime wrapping RuntimeBackend.
pub struct LiteBox {
    usage: crate::telemetry::usage::Usage,
    /// Box ID for quick access without locking.
    id: BoxID,
    /// Box name for quick access without locking.
    name: Option<String>,
    /// Backend for lifecycle/exec/file operations.
    box_backend: Arc<dyn BoxBackend>,
    /// Backend for network operations.
    network_backend: Arc<dyn BoxNetworkBackend>,
    /// Backend for snapshot lifecycle operations.
    snapshot_backend: Arc<dyn SnapshotBackend>,
}

impl LiteBox {
    #[cfg(feature = "runner-internal")]
    fn migration_box(&self) -> BoxliteResult<Arc<box_impl::BoxImpl>> {
        Arc::clone(&self.box_backend)
            .as_any_arc()
            .downcast::<box_impl::BoxImpl>()
            .map_err(|_| BoxliteError::Unsupported("migration requires a local box".into()))
    }

    /// Inspect the effective mount declarations without exporting secret values.
    #[cfg(feature = "runner-internal")]
    #[doc(hidden)]
    pub async fn runner_migration_source(&self) -> BoxliteResult<serde_json::Value> {
        let local = self.migration_box()?;
        let options = local
            .options_with_mounts(crate::db::Mounts::apply_to_migration)
            .await?;
        let mut fields = serde_json::json!({
            "volumes": options.volumes,
            "mounts": options.mounts,
            "secretNames": options.secrets.iter().map(|s| &s.name).collect::<Vec<_>>(),
        });
        if let Some(restart) = local.migration_restart().await? {
            fields["cachedRestartPin"] = restart.image.into();
        }
        Ok(fields)
    }

    /// Keep the source offline for this Runner transfer, independently of its archive.
    #[cfg(feature = "runner-internal")]
    #[doc(hidden)]
    pub async fn runner_export(&self, dest: &Path, key: &str) -> BoxliteResult<BoxArchive> {
        self.migration_box()?.export_disk(dest, Some(key)).await
    }

    /// An empty key checks start admission. A transfer key checks capture ownership.
    #[cfg(feature = "runner-internal")]
    #[doc(hidden)]
    pub async fn runner_check_migration(&self, key: &str) -> BoxliteResult<()> {
        self.migration_box()?.check_migration(key).await
    }

    #[cfg(feature = "runner-internal")]
    #[doc(hidden)]
    pub async fn runner_release_migration(&self, key: &str) -> BoxliteResult<()> {
        self.migration_box()?.release_migration(key).await
    }

    #[cfg(feature = "runner-internal")]
    #[doc(hidden)]
    pub async fn runner_remove_migration(&self, key: &str) -> BoxliteResult<()> {
        self.migration_box()?.remove_migration(key).await
    }

    /// Check host-only restore provenance against this exact native identity.
    #[cfg(feature = "runner-internal")]
    #[doc(hidden)]
    pub fn matches_runner_restore(&self, key: &str) -> bool {
        let Ok(local) = Arc::clone(&self.box_backend)
            .as_any_arc()
            .downcast::<box_impl::BoxImpl>()
        else {
            return false;
        };
        local
            .runtime
            .box_manager
            .store()
            .matches_restore(self.id(), key)
            .unwrap_or(false)
    }

    /// Create a LiteBox from backend implementations.
    pub(crate) fn new(
        box_backend: Arc<dyn BoxBackend>,
        network_backend: Arc<dyn BoxNetworkBackend>,
        snapshot_backend: Arc<dyn SnapshotBackend>,
    ) -> Self {
        let id = box_backend.id().clone();
        let name = box_backend.name().map(|s| s.to_string());
        Self {
            usage: Default::default(),
            id,
            name,
            box_backend,
            network_backend,
            snapshot_backend,
        }
    }

    pub(crate) fn with_usage(mut self, usage: &crate::telemetry::usage::Usage) -> Self {
        self.usage = usage.clone();
        self
    }

    pub fn id(&self) -> &BoxID {
        &self.id
    }

    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    /// Get metadata for this box.
    pub async fn info(&self) -> BoxliteResult<BoxInfo> {
        self.box_backend
            .info()
            .await
            .inspect(|_| self.usage.count(&["box.inspect"]))
    }

    /// Start the box (initialize VM).
    ///
    /// For Configured boxes: initializes VM for the first time.
    /// For Stopped boxes: restarts the VM.
    ///
    /// A Running VM may still have an unstarted container; this starts its main command once.
    /// Also called implicitly by exec() if the box is not running.
    pub async fn start(&self) -> BoxliteResult<()> {
        self.start_inner(None).await
    }

    /// Reserve hotplug capacity for a cold boot. Zero keeps the local default.
    #[cfg(feature = "runner-internal")]
    #[doc(hidden)]
    pub async fn start_with_limits(&self, cpus: u8, memory_mib: u32) -> BoxliteResult<()> {
        self.start_inner(Some(state::BootLimits { cpus, memory_mib }))
            .await
    }

    async fn start_inner(&self, limits: Option<state::BootLimits>) -> BoxliteResult<()> {
        self.box_backend.start(limits).await?;
        self.usage.operation(Operation::Start(&self.id));
        Ok(())
    }

    /// Resize a native Linux x86_64 Box (running or stopped) or query its resources.
    ///
    /// Explicit disk targets are 1–1024 GiB and cannot shrink the disk. Multiple
    /// dimensions (`memory_mib`, `cpus`, `disk_size_gb`) may be passed in one
    /// call and are applied sequentially (`memory → cpu → disk`), persisting
    /// each completed step immediately. On a stopped or configured box, changes
    /// are persisted (and the QCOW2 root disk grown offline if present) to take
    /// effect on the next `start()`.
    ///
    /// Retry the same target after a partial or uncertain result. The operation
    /// continues if the caller cancels its wait.
    pub async fn resize(&self, options: ResizeOptions) -> BoxliteResult<BoxResources> {
        let backend = Arc::clone(&self.box_backend);
        tokio::spawn(async move { backend.resize(options).await })
            .await
            .map_err(|error| BoxliteError::Internal(format!("resize task failed: {error}")))?
            .inspect(|_| self.usage.count(&["box.resize"]))
    }

    pub async fn exec(&self, command: BoxCommand) -> BoxliteResult<Execution> {
        let keys = usage_options::exec(&command, false, false);
        let mut execution = self.box_backend.exec(command).await?;
        self.usage.count(&keys);
        execution.usage = self.usage.clone();
        Ok(execution)
    }

    /// Run a non-interactive command to completion with a 1 MiB capture limit per stream.
    /// The command timeout defaults to 30 seconds.
    pub async fn exec_sync(&self, command: BoxCommand) -> BoxliteResult<SyncExecResult> {
        self.run_sync(command, None).await
    }

    /// Run a non-interactive command with a custom capture limit per stream.
    /// The limit must be between 1 KiB and 10 MiB, inclusive.
    pub async fn exec_sync_with_limit(
        &self,
        command: BoxCommand,
        max_output_bytes: usize,
    ) -> BoxliteResult<SyncExecResult> {
        self.run_sync(command, Some(max_output_bytes)).await
    }

    async fn run_sync(
        &self,
        command: BoxCommand,
        limit: Option<usize>,
    ) -> BoxliteResult<SyncExecResult> {
        let keys = usage_options::exec(&command, true, limit.is_some());
        let result = self.box_backend.exec_sync(command, limit).await?;
        self.usage.count(&keys);
        Ok(result)
    }

    /// Get the live execution namespace without starting the box.
    /// See [`ExecutionsHandle`].
    pub fn executions(&self) -> ExecutionsHandle {
        ExecutionsHandle::new(Arc::clone(&self.box_backend), self.usage.clone())
    }

    /// Manage persistent host directories without starting the box. See [`MountHandle`].
    pub fn mount(&self) -> MountHandle {
        MountHandle::new(Arc::clone(&self.box_backend), &self.usage)
    }

    /// Attach to a session in the box.
    ///
    /// [`AttachOptions::main`] follows the box's main command session (`run
    /// IMAGE COMMAND` runs COMMAND *as* the container init, docker semantics;
    /// the unqualified verb follows `docker attach` / `podman attach` / CRI
    /// `Attach`). This boots the box but does not run the command — call
    /// `start()` after. That is docker's create → attach → start: attach first,
    /// so a command that finishes instantly cannot outrun the stream and take
    /// its output and exit code with it.
    ///
    /// [`AttachOptions::execution`] attaches to an existing guest session,
    /// including the main command, without booting or restarting the box.
    /// Only one output reader is allowed. An eager pump from an existing exec
    /// handle may still own it; that conflict is returned at this await point.
    /// Use `executions().get(id)` for controls independently of output ownership.
    ///
    /// [`AttachOptions::read_only`] attaches without stdin — docker's
    /// `--no-stdin`. The returned `Execution` has no stdin sender.
    pub async fn attach(&self, options: AttachOptions) -> BoxliteResult<Execution> {
        let keys = usage_options::attach(&options);
        let mut exec = self.box_backend.attach(options).await?;
        self.usage.count(&keys);
        exec.usage = self.usage.clone();
        Ok(exec)
    }

    pub async fn metrics(&self) -> BoxliteResult<BoxMetrics> {
        self.box_backend
            .metrics()
            .await
            .inspect(|_| self.usage.count(&["box.metrics"]))
    }

    pub async fn stop(&self) -> BoxliteResult<()> {
        self.box_backend.stop().await?;
        self.usage.operation(Operation::Stop(&self.id));
        Ok(())
    }

    /// Copy files/directories from host into the container rootfs.
    pub async fn copy_into(
        &self,
        host_src: impl AsRef<Path>,
        container_dst: impl AsRef<str>,
        opts: copy::CopyOptions,
    ) -> BoxliteResult<()> {
        let keys = usage_options::copy(&opts, true, false);
        self.box_backend
            .copy_into(host_src.as_ref(), container_dst.as_ref(), opts)
            .await
            .inspect(|_| self.usage.count(&keys))
    }

    /// Copy files/directories from container rootfs to host.
    pub async fn copy_out(
        &self,
        container_src: impl AsRef<str>,
        host_dst: impl AsRef<Path>,
        opts: copy::CopyOptions,
    ) -> BoxliteResult<()> {
        let keys = usage_options::copy(&opts, false, false);
        self.box_backend
            .copy_out(container_src.as_ref(), host_dst.as_ref(), opts)
            .await
            .inspect(|_| self.usage.count(&keys))
    }

    /// Stream tar bytes into the container at `container_dst`, landed by the
    /// archive's first entry, through either the local or REST backend.
    /// REST uploads reject `overwrite=false` before consuming the stream.
    ///
    /// Returns a `BoxFuture` (rather than being an `async fn`) so the future
    /// owns the backend and never borrows `&self` across an await —
    /// which avoids an HRTB `Send` bound on `&LiteBox`.
    pub fn copy_in_stream<S>(
        &self,
        stream: S,
        container_dst: &str,
        opts: copy::CopyOptions,
    ) -> futures::future::BoxFuture<'static, BoxliteResult<()>>
    where
        S: futures::Stream<Item = std::io::Result<Vec<u8>>> + Send + 'static,
    {
        let backend = self.box_backend.clone();
        let dst = container_dst.to_string();
        let usage = self.usage.clone();
        Box::pin(async move {
            let keys = usage_options::copy(&opts, true, true);
            backend
                .copy_in_stream(Box::pin(stream), dst, opts)
                .await
                .inspect(|_| usage.count(&keys))
        })
    }

    /// Download `container_src` as a tar byte stream through either backend.
    /// REST downloads use the server's copy options; local downloads honor
    /// `opts.follow_symlinks`.
    pub fn copy_out_stream(
        &self,
        container_src: &str,
        opts: copy::CopyOptions,
    ) -> futures::future::BoxFuture<'static, BoxliteResult<boxlite_shared::BoxByteStream>> {
        let backend = self.box_backend.clone();
        let src = container_src.to_string();
        let usage = self.usage.clone();
        Box::pin(async move {
            let keys = usage_options::copy(&opts, false, true);
            backend
                .copy_out_stream(src, opts)
                .await
                .inspect(|_| usage.count(&keys))
        })
    }

    /// Get the agent namespace without starting the Box.
    pub fn agents(&self) -> crate::Agents {
        crate::Agents::new(
            Arc::clone(&self.box_backend),
            Arc::clone(&self.network_backend),
            &self.usage,
        )
    }

    /// Get a network handle for raw tunnel operations.
    pub fn network(&self) -> NetworkHandle {
        NetworkHandle::new(Arc::clone(&self.network_backend), &self.usage)
    }

    /// Create an SSH control handle without starting the box.
    /// Only `configure()` may implicitly start it; see [`SshHandle`].
    pub fn ssh(&self) -> SshHandle {
        SshHandle::new(Arc::clone(&self.box_backend), &self.usage)
    }

    /// Get a snapshot handle for snapshot operations.
    pub fn snapshots(&self) -> SnapshotHandle {
        SnapshotHandle::new(
            Arc::clone(&self.snapshot_backend),
            self.usage.clone(),
            self.id.clone(),
        )
    }

    /// Clone this box, creating a new box with a copy of its disks.
    pub async fn clone_box(
        &self,
        options: CloneOptions,
        name: Option<String>,
    ) -> BoxliteResult<LiteBox> {
        let bx = self.box_backend.clone_box(options, name).await?;
        self.usage.operation(Operation::Clone(bx.id()));
        Ok(bx.with_usage(&self.usage))
    }

    /// Batch clone: create N clones sharing a single base disk copy.
    ///
    /// More efficient than calling `clone_box` N times: source disks are copied
    /// once into a shared base, then each clone gets a thin overlay (~64KB).
    pub async fn clone_boxes(
        &self,
        options: CloneOptions,
        count: usize,
        names: Vec<String>,
    ) -> BoxliteResult<Vec<LiteBox>> {
        let boxes = self.box_backend.clone_boxes(options, count, names).await?;
        self.usage.operation(Operation::CloneBatch(&boxes));
        Ok(boxes
            .into_iter()
            .map(|bx| bx.with_usage(&self.usage))
            .collect())
    }

    /// Export this box as a portable `.boxlite` archive.
    pub async fn export(&self, options: ExportOptions, dest: &Path) -> BoxliteResult<BoxArchive> {
        self.box_backend
            .export_box(options, dest)
            .await
            .inspect(|_| self.usage.count(&["box.export"]))
    }
}

// ============================================================================
// THREAD SAFETY ASSERTIONS
// ============================================================================

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    let _ = assert_send_sync::<LiteBox>;
};
