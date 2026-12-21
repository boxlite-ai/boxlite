//! Common inputs and control surface shared by the host and shim.
use super::{InstanceSpec, VmmKind};
use crate::rootfs::guest::Strategy;
use std::{fs::File, io, path::PathBuf, sync::Arc, time::Duration};

/// Engine-neutral network attachment requested for a VM instance.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstanceNetwork {
    /// Leave the guest with no network interface.
    #[default]
    Disabled,
    /// Provision and attach a host-managed network backend (gvproxy).
    Backend(crate::net::NetworkBackendSpec),
    /// Use the engine's implicit default networking when no backend is configured.
    EngineDefault,
}

impl InstanceNetwork {
    /// Returns the backend provisioning spec when [`Self::Backend`] is selected.
    pub fn backend_spec(&self) -> Option<&crate::net::NetworkBackendSpec> {
        match self {
            Self::Backend(spec) => Some(spec),
            Self::Disabled | Self::EngineDefault => None,
        }
    }
}

/// Resolved network configuration consumed by VMM adapters inside the shim.
#[derive(Debug)]
pub enum ResolvedNetwork<'a> {
    /// No guest network interface; disable any implicit engine networking.
    Disabled,
    /// Attach the provisioned host network endpoint.
    Endpoint(&'a crate::net::NetworkBackendEndpoint),
    /// Use the engine's implicit default networking when supported.
    EngineDefault,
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
        if self.hotplug_mib != 0 {
            return Err(VmmError::Unsupported("memory hotplug reserve"));
        }
        if self.checkpoint_restore.is_some() && !caps.checkpoint_restore {
            return Err(VmmError::Unsupported("checkpoint restore"));
        }
        if self.nested_virtualization && !caps.nested_virtualization {
            return Err(VmmError::Unsupported("nested virtualization"));
        }
        match self.guest_rootfs.strategy {
            Strategy::Disk { .. } if caps.disk_rootfs => Ok(()),
            Strategy::Disk { .. } => Err(VmmError::Unsupported("disk rootfs")),
            _ if caps.shared_rootfs => Ok(()),
            _ if !caps.builtin_kernel && self.kernel.is_none() => Err(VmmError::Unsupported(
                "booting without advanced.kernel and a virtio-fs root",
            )),
            _ => Err(VmmError::Unsupported("shared rootfs")),
        }
    }

    /// Resolve the requested network attachment against any shim-provisioned endpoint.
    pub fn resolved_network(&self) -> VmmResult<ResolvedNetwork<'_>> {
        match (&self.network, &self.network_backend_endpoint) {
            (InstanceNetwork::Disabled, None) => Ok(ResolvedNetwork::Disabled),
            (InstanceNetwork::Disabled, Some(_)) => {
                Err(boxlite_shared::BoxliteError::InvalidArgument(
                    "network is disabled but a backend endpoint was provided".into(),
                )
                .into())
            }
            (InstanceNetwork::Backend(_), Some(endpoint)) => {
                Ok(ResolvedNetwork::Endpoint(endpoint))
            }
            (InstanceNetwork::Backend(_), None) => {
                Err(boxlite_shared::BoxliteError::InvalidArgument(
                    "network backend requested without a provisioned endpoint".into(),
                )
                .into())
            }
            (InstanceNetwork::EngineDefault, Some(endpoint)) => {
                Ok(ResolvedNetwork::Endpoint(endpoint))
            }
            (InstanceNetwork::EngineDefault, None) => Ok(ResolvedNetwork::EngineDefault),
        }
    }
}

/// Preparation hints. The target shim still checks its build and devices.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct EngineCapabilities {
    pub builtin_kernel: bool,
    pub disk_rootfs: bool,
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
                disk_rootfs: linux_x86,
                control_stop: true,
                clock_sync: linux_x86,
                aggregate_mounts: linux_x86,
                persisted_mounts: linux_x86,
                nested_virtualization: linux_x86,
                disk_resize: linux_x86,
                hot_mounts: linux_x86 && cfg!(feature = "native"),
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

/// Absolute whole-VM totals. Missing observations are unknown.
pub struct MemoryStatus {
    pub boot_mib: u32,
    pub max_mib: u32,
    pub target_mib: u32,
    pub plugged_mib: Option<u32>,
    pub mapped_mib: Option<u32>,
}

pub struct VcpuStatus {
    pub target: u32,
    pub online: Option<u32>,
}

/// An exclusive staging directory allocated by the host for one export.
pub struct CheckpointTarget(pub PathBuf);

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

    fn set_memory_target_mib(&self, _total_mib: u32, _timeout: Duration) -> VmmResult<()> {
        Err(VmmError::Unsupported("set_memory_target_mib"))
    }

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

impl VmHandle {
    /// Host-side isolation requirements for a shim running `kind`.
    ///
    /// This is the single place translating `VmmKind` into jailer policy so
    /// sandbox and staging code stays engine-agnostic.
    pub fn shim_runtime_policy(kind: VmmKind) -> crate::jailer::ShimRuntimePolicy {
        use crate::jailer::{SeccompProfile, ShimRuntimePolicy};
        match kind {
            VmmKind::Libkrun => ShimRuntimePolicy {
                companion_lib_prefix: Some("libkrunfw."),
                protected_companion_lib_prefix: Some("libkrunfw."),
                forwarded_env_vars: &["KRUN_USE_THP"],
                seccomp_profile: SeccompProfile::StandardVmm,
            },
            VmmKind::Native => ShimRuntimePolicy {
                companion_lib_prefix: None,
                protected_companion_lib_prefix: Some("libkrunfw."),
                forwarded_env_vars: &[],
                seccomp_profile: SeccompProfile::NativeVmm,
            },
            VmmKind::Firecracker => ShimRuntimePolicy::default(),
        }
    }
}

#[cfg(test)]
#[path = "tests/contracts.rs"]
mod tests;
