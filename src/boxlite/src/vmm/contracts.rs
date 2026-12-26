//! Common inputs and control surface shared by the host and shim.
use super::{InstanceSpec, VmmKind};
use crate::rootfs::guest::Strategy;
use std::{fs::File, io, path::PathBuf, sync::Arc, time::Duration};

pub enum NetworkIntent<'a> {
    Disabled,
    Enabled(&'a crate::net::NetworkBackendSpec),
    Default,
}

impl InstanceSpec {
    /// Check static boot requirements before handing the original spec to a factory.
    pub(super) fn validate_capabilities(&self) -> VmmResult<()> {
        if self.cpus == Some(0) || self.memory_mib == Some(0) {
            return Err(boxlite_shared::BoxliteError::InvalidArgument(
                "boot CPU count and memory must be positive".into(),
            )
            .into());
        }
        let caps = EngineCapabilities::for_engine(self.engine);
        if self.hotplug_mib != 0 && !caps.dynamic_memory {
            return Err(VmmError::Unsupported("memory hotplug reserve"));
        }
        if self.checkpoint_restore.is_some() {
            if !caps.checkpoint_restore {
                return Err(VmmError::Unsupported("checkpoint restore"));
            }
            if self.nested_virtualization {
                return Err(VmmError::Unsupported(
                    "checkpoint restore with nested virtualization",
                ));
            }
        }
        if self.nested_virtualization && !caps.nested_virtualization {
            return Err(VmmError::Unsupported("nested virtualization"));
        }
        let is_restore = self.checkpoint_restore.is_some();
        match self.guest_rootfs.as_ref().map(|rootfs| &rootfs.strategy) {
            Some(Strategy::Disk { .. }) if caps.disk_rootfs || is_restore => {}
            Some(Strategy::Disk { .. }) => return Err(VmmError::Unsupported("disk rootfs")),
            Some(_) if caps.shared_rootfs => {}
            Some(_) if !caps.builtin_kernel && self.kernel.is_none() => {
                return Err(VmmError::Unsupported(
                    "booting without advanced.kernel and a virtio-fs root",
                ));
            }
            Some(_) => return Err(VmmError::Unsupported("shared rootfs")),
            None if caps.builtin_initramfs => {}
            None => return Err(VmmError::Unsupported("builtin initramfs")),
        }
        if self.kernel.is_none() && !caps.builtin_kernel {
            return Err(VmmError::Unsupported("builtin kernel"));
        }
        Ok(())
    }

    pub fn network(&self) -> NetworkIntent<'_> {
        match &self.network_backend_spec {
            Some(spec) => NetworkIntent::Enabled(spec),
            None if self.disable_network => NetworkIntent::Disabled,
            None => NetworkIntent::Default,
        }
    }
}

/// Preparation hints. The target shim still checks its build and devices.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct EngineCapabilities {
    pub builtin_kernel: bool,
    pub disk_rootfs: bool,
    pub builtin_initramfs: bool,
    pub shared_rootfs: bool,
    /// Stop requests can be sent over the shim's `vmm.sock` control listener.
    pub control_stop: bool,
    pub clock_sync: bool,
    pub nested_virtualization: bool,
    pub disk_resize: bool,
    /// Boot shares use a single aggregate export instead of individual exports.
    pub aggregate_mounts: bool,
    /// Boot preparation reads stored directory declarations.
    pub persisted_mounts: bool,
    pub hot_mounts: bool,
    pub dynamic_memory: bool,
    pub dynamic_vcpus: bool,
    pub online_disk_snapshot: bool,
    pub checkpoint_export: bool,
    pub checkpoint_restore: bool,
}

impl EngineCapabilities {
    pub(super) fn for_engine(kind: VmmKind) -> Self {
        let linux_x86 = cfg!(all(target_os = "linux", target_arch = "x86_64"));
        match kind {
            VmmKind::Libkrun => Self {
                builtin_kernel: true,
                disk_rootfs: true,
                shared_rootfs: true,
                nested_virtualization: linux_x86
                    || cfg!(all(target_os = "macos", target_arch = "aarch64")),
                online_disk_snapshot: true,
                ..Self::default()
            },
            VmmKind::Native => Self {
                builtin_kernel: linux_x86,
                control_stop: true,
                builtin_initramfs: linux_x86,
                clock_sync: linux_x86,
                aggregate_mounts: linux_x86,
                persisted_mounts: linux_x86,
                nested_virtualization: linux_x86,
                disk_resize: linux_x86,
                dynamic_memory: linux_x86,
                dynamic_vcpus: linux_x86,
                hot_mounts: linux_x86 && cfg!(feature = "native"),
                checkpoint_export: linux_x86 && cfg!(feature = "native"),
                checkpoint_restore: linux_x86 && cfg!(feature = "native"),
                ..Self::default()
            },
            VmmKind::Firecracker => Self::default(),
        }
    }
}

impl From<VmmError> for boxlite_shared::BoxliteError {
    fn from(error: VmmError) -> Self {
        match error {
            VmmError::Runtime(err) => err,
            VmmError::Unsupported(reason) => Self::Unsupported(reason.into()),
            VmmError::PauseCancelled(message) => Self::Engine(message),
            VmmError::Io(err) | VmmError::Unavailable(err) => err.into(),
            VmmError::Worker(err) => Self::Internal(err.to_string()),
        }
    }
}

pub type VmmResult<T> = Result<T, VmmError>;

#[derive(Debug, thiserror::Error)]
pub enum VmmError {
    #[error("unsupported operation: {0}")]
    Unsupported(&'static str),
    #[error("{0}")]
    PauseCancelled(String),
    #[error("control unavailable: {0}")]
    Unavailable(#[source] io::Error),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Runtime(#[from] boxlite_shared::BoxliteError),
    #[error(transparent)]
    Worker(#[from] tokio::task::JoinError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VmStatus {
    Created,
    Running,
    Pausing,
    Paused,
    Stopping,
    Exited,
}

pub type MountRequestId = [u8; 16];

pub struct MountRegistration {
    pub source: String,
    pub target: String,
    pub read_only: bool,
    pub request_id: MountRequestId,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ControlMount {
    pub export: String,
    pub source: String,
    pub target: String,
    pub read_only: bool,
}

/// Hotplug-window memory state relative to boot RAM, in MiB.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemoryStatus {
    pub requested_mib: u32,
    pub plugged_mib: u32,
    pub mapped_mib: u32,
    pub retained_empty_mib: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct VcpuStatus {
    /// Number of vCPUs currently granted by the VMM.
    pub target: u32,
    pub online: Option<u32>,
}

/// Dual-file checkpoint paths (`state` metadata + raw guest `memory`) shared
/// by the host launcher, shim sandbox, and VMM restore path.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CheckpointFiles {
    pub state_path: PathBuf,
    pub memory_path: PathBuf,
}

impl CheckpointFiles {
    pub fn in_dir(dir: impl AsRef<std::path::Path>) -> Self {
        let dir = dir.as_ref();
        Self {
            state_path: dir.join(crate::litebox::archive::STATE_FILENAME),
            memory_path: dir.join(crate::litebox::archive::MEMORY_FILENAME),
        }
    }
}

/// Dual-file output paths allocated for a single checkpoint capture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckpointTarget {
    pub state_path: PathBuf,
    pub memory_path: PathBuf,
}

impl CheckpointTarget {
    #[allow(dead_code, reason = "used by native checkpoint capture wiring")]
    pub fn new(state_path: PathBuf, memory_path: PathBuf) -> Self {
        Self {
            state_path,
            memory_path,
        }
    }

    pub fn in_dir(dir: impl AsRef<std::path::Path>) -> Self {
        let dir = dir.as_ref();
        Self {
            state_path: dir.join(crate::litebox::archive::STATE_FILENAME),
            memory_path: dir.join(crate::litebox::archive::MEMORY_FILENAME),
        }
    }
}

/// Shared across the shim's control and signal threads.
/// Each operation returns `Unsupported` unless the engine implements it.
pub trait VmControl: Send + Sync {
    fn status(&self) -> VmmResult<VmStatus> {
        Err(VmmError::Unsupported("status"))
    }

    fn pause(&self, _timeout: Duration) -> VmmResult<()> {
        Err(VmmError::Unsupported("pause"))
    }

    fn resume(&self) -> VmmResult<()> {
        Err(VmmError::Unsupported("resume"))
    }

    /// Success acknowledges a shutdown request. The host still owns process exit and reaping.
    fn stop(&self) -> VmmResult<()> {
        Err(VmmError::Unsupported("stop"))
    }

    fn resize_disk(&self, _block_id: &str, _bytes: u64, _timeout: Duration) -> VmmResult<u64> {
        Err(VmmError::Unsupported("resize_disk"))
    }

    fn register_mount(
        &self,
        _request: MountRegistration,
        _directory: File,
    ) -> VmmResult<ControlMount> {
        Err(VmmError::Unsupported("register_mount"))
    }

    fn find_registered_mount(
        &self,
        _request_id: MountRequestId,
    ) -> VmmResult<Option<ControlMount>> {
        Err(VmmError::Unsupported("find_registered_mount"))
    }

    fn list_mounts(&self) -> VmmResult<Vec<ControlMount>> {
        Err(VmmError::Unsupported("list_mounts"))
    }

    fn remove_mount(&self, _export: &str) -> VmmResult<()> {
        Err(VmmError::Unsupported("remove_mount"))
    }

    /// Publish a hotplug memory target relative to boot RAM, in MiB.
    fn set_memory_target_mib(&self, _added_mib: u32, _timeout: Duration) -> VmmResult<()> {
        Err(VmmError::Unsupported("set_memory_target_mib"))
    }

    /// Query hotplug-window memory state relative to boot RAM, in MiB.
    fn memory_status(&self, _timeout: Duration) -> VmmResult<MemoryStatus> {
        Err(VmmError::Unsupported("memory_status"))
    }

    fn set_vcpu_count(&self, _count: u32, _timeout: Duration) -> VmmResult<()> {
        Err(VmmError::Unsupported("set_vcpu_count"))
    }

    fn vcpu_status(&self) -> VmmResult<VcpuStatus> {
        Err(VmmError::Unsupported("vcpu_status"))
    }

    fn save_checkpoint(&self, _target: &CheckpointTarget) -> VmmResult<()> {
        Err(VmmError::Unsupported("save_checkpoint"))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VmExitReason {
    StopRequested,
    GuestShutdown,
    GuestReset,
    Unknown,
}

/// Blocking execution stays on the owning thread. A successful process takeover
/// may never return and need not register a control object.
pub trait VmInstance {
    fn create(spec: InstanceSpec) -> VmmResult<Self>
    where
        Self: Sized;
    fn run(self: Box<Self>, ctx: RunContext) -> VmmResult<VmExitReason>;
}

pub struct RunContext(Box<dyn FnOnce(Arc<dyn VmControl>) -> VmmResult<()>>);

impl RunContext {
    pub fn new(register: impl FnOnce(Arc<dyn VmControl>) -> VmmResult<()> + 'static) -> Self {
        Self(Box::new(register))
    }

    /// The shim can retain a clone for signals before starting a fallible listener.
    pub fn register_control(self, control: Arc<dyn VmControl>) -> VmmResult<()> {
        (self.0)(control)
    }
}

#[path = "handle.rs"]
mod handle;
pub use handle::{VmHandle, VmIdentity};

#[cfg(test)]
#[path = "tests/contracts.rs"]
mod tests;
