//! VmmHandler - Runtime operations on a running VM.

use super::VmmMetrics;
use boxlite_shared::errors::{BoxliteError, BoxliteResult};

/// The startup guard retains stop authority until the live state is committed.
pub(crate) type SharedVmmHandler = std::sync::Arc<std::sync::Mutex<Box<dyn VmmHandler>>>;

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
pub trait VmmHandler: Send {
    /// Clone the run handle before awaiting guest shutdown without the handler lock.
    fn vm_handle(&self, _session: &crate::GuestSession) -> Option<crate::vmm::VmHandle> {
        None
    }

    /// Stop the VM.
    fn stop(&mut self) -> BoxliteResult<()>;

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
