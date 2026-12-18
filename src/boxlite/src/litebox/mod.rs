//! LiteBox - Individual box lifecycle management
//!
//! Provides lazy initialization and execution capabilities for isolated boxes.

pub(crate) mod archive;
mod attach;
pub(crate) mod box_impl;
mod clone_export;
pub(crate) mod config;
pub mod copy;
mod crash_report;
mod exec;
mod executions;
mod init;
pub(crate) mod local_snapshot;
mod manager;
pub(crate) mod mounts;
mod network;
pub(crate) mod ports;
#[doc(hidden)]
pub mod protected_boot;
#[doc(hidden)]
pub mod protected_outbound;
mod resize;
mod snapshot;
pub(crate) mod snapshot_mgr;
mod ssh;
mod state;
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
    /// Create a LiteBox from backend implementations.
    pub(crate) fn new(
        box_backend: Arc<dyn BoxBackend>,
        network_backend: Arc<dyn BoxNetworkBackend>,
        snapshot_backend: Arc<dyn SnapshotBackend>,
    ) -> Self {
        let id = box_backend.id().clone();
        let name = box_backend.name().map(|s| s.to_string());
        Self {
            id,
            name,
            box_backend,
            network_backend,
            snapshot_backend,
        }
    }

    pub fn id(&self) -> &BoxID {
        &self.id
    }

    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    /// Get metadata for this box.
    pub async fn info(&self) -> BoxliteResult<BoxInfo> {
        self.box_backend.info().await
    }

    /// Start the box (initialize VM).
    ///
    /// For Configured boxes: initializes VM for the first time.
    /// For Stopped boxes: restarts the VM.
    ///
    /// A Running VM may still have an unstarted container; this starts its main command once.
    /// Also called implicitly by exec() if the box is not running.
    pub async fn start(&self) -> BoxliteResult<()> {
        self.box_backend.start().await
    }

    /// Grow a running native Linux box's root disk, or query its allocation.
    ///
    /// Explicit targets are 1–1024 GiB and cannot shrink the disk. The runtime
    /// saves the target in box state after device and guest filesystem growth succeed.
    ///
    /// Retry the same target after a partial or uncertain result. The operation
    /// continues if the caller cancels its wait.
    pub async fn resize(&self, options: ResizeOptions) -> BoxliteResult<BoxResources> {
        options.validate()?;
        let backend = Arc::clone(&self.box_backend);
        tokio::spawn(async move { backend.resize(options).await })
            .await
            .map_err(|error| BoxliteError::Internal(format!("resize task failed: {error}")))?
    }

    /// Launch through the local, trusted Runner's protected bootstrap path.
    #[doc(hidden)]
    pub async fn bootstrap_protected(
        &self,
        request: protected_boot::ProtectedBootRequest,
    ) -> BoxliteResult<protected_boot::ProtectedBootReceipt> {
        self.protected_backend()?
            .bootstrap_protected(request, None)
            .await
    }

    /// Start a verified migration import under its new boot attempt.
    #[doc(hidden)]
    pub async fn bootstrap_migrated(
        &self,
        request: protected_boot::ProtectedBootRequest,
        migration_attempt: crate::net::OutboundRevision,
    ) -> BoxliteResult<protected_boot::ProtectedBootReceipt> {
        self.protected_backend()?
            .bootstrap_protected(request, Some(migration_attempt))
            .await
    }

    /// Read the immutable local Runner allocation identity without starting a Guest.
    #[doc(hidden)]
    pub fn runner_allocation(&self) -> Option<crate::net::OutboundRevision> {
        self.protected_backend()
            .ok()
            .and_then(|backend| backend.runner_allocation())
    }

    /// Observe exact durable and live bootstrap evidence without starting a Guest.
    #[doc(hidden)]
    pub async fn protected_boot_receipt(
        &self,
        key: &protected_boot::ProtectedBootKey,
    ) -> BoxliteResult<protected_boot::ProtectedBootReceipt> {
        self.protected_backend()?.protected_boot_receipt(key).await
    }

    /// Persist replay protection for an attempt whose child has terminated.
    #[doc(hidden)]
    pub async fn retire_protected_boot(
        &self,
        key: protected_boot::ProtectedBootKey,
    ) -> BoxliteResult<protected_boot::ProtectedBootReceipt> {
        self.protected_backend()?.retire_protected_boot(key).await
    }

    /// Stop and retire only the exact locally owned protected allocation.
    #[doc(hidden)]
    pub async fn stop_and_retire_protected(
        &self,
        key: protected_boot::ProtectedBootKey,
    ) -> BoxliteResult<protected_boot::ProtectedBootReceipt> {
        self.protected_backend()?
            .stop_and_retire_protected(key, None)
            .await
    }

    /// Require a known boot epoch to match before stopping or replaying retirement.
    #[doc(hidden)]
    pub async fn stop_and_retire_protected_at_epoch(
        &self,
        key: protected_boot::ProtectedBootKey,
        epoch: crate::net::OutboundRevision,
    ) -> BoxliteResult<protected_boot::ProtectedBootReceipt> {
        self.protected_backend()?
            .stop_and_retire_protected(key, Some(epoch))
            .await
    }

    /// Remove the native allocation after the Runner journals this receipt.
    #[doc(hidden)]
    pub async fn remove_retired_allocation(
        &self,
        receipt: &protected_boot::ProtectedBootReceipt,
    ) -> BoxliteResult<()> {
        self.protected_backend()?
            .remove_retired_allocation(receipt)
            .await
    }

    /// Check whether legacy destructive entry points must defer to the coordinator.
    #[doc(hidden)]
    pub async fn has_protected_boot(&self) -> BoxliteResult<bool> {
        self.protected_backend()?.has_protected_boot().await
    }

    /// Change the gate for an exact protected boot through the local Runner.
    #[doc(hidden)]
    pub async fn change_protected_boot_gate(
        &self,
        request: protected_boot::ProtectedGateRequest,
        seal: bool,
    ) -> BoxliteResult<protected_boot::ProtectedGateReceipt> {
        let action = if seal {
            crate::net::gvproxy::RecoveryGateAction::Seal
        } else {
            crate::net::gvproxy::RecoveryGateAction::Release
        };
        self.protected_backend()?
            .change_protected_gate(request, action)
            .await
    }

    /// Apply an ordinary replacement stamped by the control plane under its Box lock.
    #[doc(hidden)]
    pub async fn runner_update_outbound(
        &self,
        policy: crate::runtime::options::OutboundNetworkConfig,
        updated_at_ms: u64,
    ) -> BoxliteResult<()> {
        self.protected_backend()?
            .update_ordinary_outbound(policy, Some(updated_at_ms))
            .await
    }

    /// Apply or read the complete managed route over the local Runner boundary.
    #[doc(hidden)]
    pub async fn protected_outbound(
        &self,
        request: protected_outbound::ProtectedRouteRequest,
    ) -> BoxliteResult<protected_outbound::ProtectedRouteReceipt> {
        self.protected_backend()?.protected_outbound(request).await
    }

    fn protected_backend(&self) -> BoxliteResult<Arc<box_impl::BoxImpl>> {
        self.box_backend
            .clone()
            .as_any_arc()
            .downcast::<box_impl::BoxImpl>()
            .map_err(|_| {
                BoxliteError::Unsupported("Protected bootstrap requires the local backend".into())
            })
    }

    pub async fn exec(&self, command: BoxCommand) -> BoxliteResult<Execution> {
        self.box_backend.exec(command).await
    }

    /// Run a non-interactive command to completion with a 1 MiB capture limit per stream.
    /// The command timeout defaults to 30 seconds.
    pub async fn exec_sync(&self, command: BoxCommand) -> BoxliteResult<SyncExecResult> {
        self.box_backend.exec_sync(command, None).await
    }

    /// Run a non-interactive command with a custom capture limit per stream.
    /// The limit must be between 1 KiB and 10 MiB, inclusive.
    pub async fn exec_sync_with_limit(
        &self,
        command: BoxCommand,
        max_output_bytes: usize,
    ) -> BoxliteResult<SyncExecResult> {
        self.box_backend
            .exec_sync(command, Some(max_output_bytes))
            .await
    }

    /// Get the live execution namespace without starting the box.
    /// See [`ExecutionsHandle`].
    pub fn executions(&self) -> ExecutionsHandle {
        ExecutionsHandle::new(Arc::clone(&self.box_backend))
    }

    /// Manage persistent host directories without starting the box. See [`MountHandle`].
    pub fn mount(&self) -> MountHandle {
        MountHandle::new(Arc::clone(&self.box_backend))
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
        self.box_backend.attach(options).await
    }

    pub async fn metrics(&self) -> BoxliteResult<BoxMetrics> {
        self.box_backend.metrics().await
    }

    pub async fn stop(&self) -> BoxliteResult<()> {
        self.box_backend.stop().await
    }

    /// Copy files/directories from host into the container rootfs.
    pub async fn copy_into(
        &self,
        host_src: impl AsRef<Path>,
        container_dst: impl AsRef<str>,
        opts: copy::CopyOptions,
    ) -> BoxliteResult<()> {
        self.box_backend
            .copy_into(host_src.as_ref(), container_dst.as_ref(), opts)
            .await
    }

    /// Copy files/directories from container rootfs to host.
    pub async fn copy_out(
        &self,
        container_src: impl AsRef<str>,
        host_dst: impl AsRef<Path>,
        opts: copy::CopyOptions,
    ) -> BoxliteResult<()> {
        self.box_backend
            .copy_out(container_src.as_ref(), host_dst.as_ref(), opts)
            .await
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
        Box::pin(async move { backend.copy_in_stream(Box::pin(stream), dst, opts).await })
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
        Box::pin(async move { backend.copy_out_stream(src, opts).await })
    }

    /// Get the agent namespace without starting the Box.
    pub fn agents(&self) -> crate::Agents {
        crate::Agents::new(
            Arc::clone(&self.box_backend),
            Arc::clone(&self.network_backend),
        )
    }

    /// Get a network handle for raw tunnel operations.
    pub fn network(&self) -> NetworkHandle {
        NetworkHandle::new(Arc::clone(&self.network_backend))
    }

    /// Create an SSH control handle without starting the box.
    /// Only `configure()` may implicitly start it; see [`SshHandle`].
    pub fn ssh(&self) -> SshHandle {
        SshHandle::new(Arc::clone(&self.box_backend))
    }

    /// Get a snapshot handle for snapshot operations.
    pub fn snapshots(&self) -> SnapshotHandle {
        SnapshotHandle::new(Arc::clone(&self.snapshot_backend))
    }

    /// Clone this box, creating a new box with a copy of its disks.
    pub async fn clone_box(
        &self,
        options: CloneOptions,
        name: Option<String>,
    ) -> BoxliteResult<LiteBox> {
        self.box_backend.clone_box(options, name).await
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
        self.box_backend.clone_boxes(options, count, names).await
    }

    /// Export this box as a portable `.boxlite` archive.
    pub async fn export(&self, options: ExportOptions, dest: &Path) -> BoxliteResult<BoxArchive> {
        self.box_backend.export_box(options, dest).await
    }
}

// ============================================================================
// THREAD SAFETY ASSERTIONS
// ============================================================================

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    let _ = assert_send_sync::<LiteBox>;
};
