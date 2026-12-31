//! Subprocess-based Box controller management.
//!
//! This module provides the `ShimController` which manages Box lifecycle
//! by spawning `boxlite-shim` in a subprocess. The subprocess isolation
//! ensures that process takeover doesn't affect the host application.
//!
//! ## Architecture
//!
//! - **ShimController**: Spawning operations, returning a `VmHandle`
//! - **VmHandle**: Runtime operations on a running VM (stop, metrics, devices)
//!
//! This separation enables:
//! - Reconnection to existing VMs (`VmHandle::attach`, `VmHandle::reconnect`)
//! - Clear lifecycle boundaries (spawn vs runtime)
//! - Caller-controlled GuestSession creation

mod handler;
#[cfg(target_os = "linux")]
pub(crate) mod linux_spawn;
#[cfg(all(feature = "native", target_os = "linux", target_arch = "x86_64"))]
pub mod mount_control;
mod shim;
mod spawn;
pub mod watchdog;

use crate::vmm::InstanceSpec;
#[cfg(test)]
use crate::{
    BoxID,
    runtime::layout::BoxFilesystemLayout,
    util::{PidFileWriter, PidRecord, ShimPidRecord},
    vmm::{VmHandle, VmIdentity, VmmKind},
};
use boxlite_shared::BoxliteResult;
pub use handler::VmmHandler;
pub(crate) use shim::StartError;
pub use shim::{ShimController, ShimHandler};
#[cfg(test)]
pub(crate) use spawn::{ShimSpawner, SpawnedChild, SpawnedShim};

/// Start a stand-in shim for lifecycle tests: `sleep`, recorded in the box's
/// `shim.pid` the way a spawn records a shim, with the handle recovery attaches.
///
/// The returned child is the caller's to keep alive or reap.
#[cfg(test)]
pub(crate) fn stand_in_shim(
    layout: &BoxFilesystemLayout,
    box_id: &BoxID,
    engine: VmmKind,
) -> (std::process::Child, VmHandle) {
    let child = std::process::Command::new("sleep")
        .arg("60")
        .spawn()
        .expect("spawn stand-in shim");
    let vm = attach_stand_in_shim(&child, layout, box_id, engine);
    (child, vm)
}

/// Record `shim` in the box's `shim.pid` and attach to it as recovery does.
#[cfg(test)]
pub(crate) fn attach_stand_in_shim(
    shim: &std::process::Child,
    layout: &BoxFilesystemLayout,
    box_id: &BoxID,
    engine: VmmKind,
) -> VmHandle {
    let pid = shim.id();
    let start_time = crate::util::process_start_time(pid).expect("OS reports start_time");
    let process = PidRecord {
        pid,
        start_time: Some(start_time),
    };
    std::fs::create_dir_all(layout.root()).expect("create box home");
    PidFileWriter::at(&layout.pid_file_path())
        .expect("create PID writer")
        .write_shim(&ShimPidRecord::with_runtime_port_control(process))
        .expect("write shim.pid");
    VmHandle::attach(VmIdentity {
        box_id: box_id.clone(),
        layout: layout.clone(),
        engine,
        process,
    })
    .expect("attach stand-in shim")
}

/// Raw metrics collected from Box processes.
#[derive(Clone, Debug, Default)]
pub struct VmmMetrics {
    pub cpu_percent: Option<f32>,
    pub memory_bytes: Option<u64>,
    pub disk_bytes: Option<u64>,
}

/// Trait for spawning VMs.
///
/// Controllers handle the spawn/attach operation and return a VmmHandler
/// for runtime operations. The caller creates the GuestSession separately.
#[allow(
    clippy::double_must_use,
    reason = "async_trait generates a must-use boxed future"
)]
#[async_trait::async_trait]
pub trait VmmController: Send {
    /// Spawn a new VM and return a handler for runtime operations.
    ///
    /// # Returns
    /// - `VmmHandler`: Handler providing runtime operations (stop, metrics, etc.)
    ///
    /// # Note
    /// Caller must create GuestSession using handler.guest_transport()
    async fn start(&mut self, bundle: &InstanceSpec) -> BoxliteResult<Box<dyn VmmHandler>>;
}
