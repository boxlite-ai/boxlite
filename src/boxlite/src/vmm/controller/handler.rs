//! VmmHandler - Runtime operations on a running VM.

use super::VmmMetrics;
use boxlite_shared::errors::{BoxliteError, BoxliteResult};

/// Trait for runtime operations on a running VM.
///
/// Separates runtime operations (stop, metrics) from spawning operations (VmmController).
/// This allows reconnection to existing VMs by creating a handler directly from PID.
///
/// The handler is purely about VM lifecycle management:
/// - Stop the VM
/// - Get VM metrics
/// - Check if running
/// - Get process ID
///
/// Other metadata (transport, boot duration) is stored in BoxConfig/BoxMetrics.
///
/// The box lifecycle holds a [`crate::vmm::VmHandle`] instead, which carries the
/// recorded identity of one shim run; this trait stays the engine-agnostic
/// entry for callers that only know a PID.
pub trait VmmHandler: Send {
    /// The handle of the recorded shim run, when this handler manages one.
    fn vm_handle(&self) -> Option<crate::vmm::VmHandle> {
        None
    }

    /// Stop the VM and sweep any box-scoped process tree (e.g. cgroup).
    fn stop(&mut self) -> BoxliteResult<()>;

    /// Initiate a non-blocking graceful stop (e.g. send `SIGTERM` without sleeping).
    ///
    /// Return values:
    /// - `Ok(None)`: non-blocking two-phase stop is unsupported; caller should run [`Self::stop`]
    ///   on a blocking thread.
    /// - `Ok(Some(true))`: process is already stopped; caller should finalize via
    ///   [`Self::finish_stop`].
    /// - `Ok(Some(false))`: graceful stop signal sent; caller should asynchronously poll
    ///   [`Self::poll_stopped`] until exit or timeout, then call [`Self::finish_stop`].
    fn request_graceful_stop(&mut self) -> BoxliteResult<Option<bool>> {
        Ok(None)
    }

    /// Non-blocking check whether a VM whose graceful stop was requested has exited.
    fn poll_stopped(&mut self) -> BoxliteResult<bool> {
        Ok(!self.is_running())
    }

    /// Finalize stop after the graceful wait completes or times out (escalate to `SIGKILL`,
    /// reap process, sweep any box-level cgroup, and mark stopped).
    fn finish_stop(&mut self) -> BoxliteResult<()> {
        self.stop()
    }
    /// Capture VM memory for a full checkpoint in the destination directory.
    fn capture_memory_checkpoint(&self, _dest_dir: &std::path::Path) -> BoxliteResult<()> {
        Err(BoxliteError::Unsupported(
            "full memory checkpoint capture is not supported by this VMM backend".into(),
        ))
    }

    /// Get VM metrics (CPU, memory, disk usage).
    fn metrics(&self) -> BoxliteResult<VmmMetrics>;

    /// Check if the VM is still running.
    fn is_running(&self) -> bool;

    /// Get the process ID of the running VM.
    fn pid(&self) -> u32;
}
