//! Common inputs and control surface shared by the host and shim.
use super::{InstanceSpec, VmmKind};
use std::{fs::File, io, path::PathBuf, sync::Arc, time::Duration};

pub enum NetworkIntent<'a> {
    Disabled,
    Enabled(&'a crate::net::NetworkBackendSpec),
    Default,
}

impl InstanceSpec {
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
    pub shared_rootfs: bool,
    pub clock_sync: bool,
    pub nested_virtualization: bool,
    pub disk_resize: bool,
    pub hot_mounts: bool,
    pub dynamic_memory: bool,
    pub dynamic_vcpus: bool,
    pub online_disk_snapshot: bool,
    pub checkpoint_export: bool,
    pub checkpoint_restore: bool,
}

impl EngineCapabilities {
    pub fn for_engine(kind: VmmKind) -> Self {
        let krun = kind == VmmKind::Libkrun;
        let native =
            kind == VmmKind::Native && cfg!(all(target_os = "linux", target_arch = "x86_64"));
        Self {
            builtin_kernel: krun,
            disk_rootfs: krun || native,
            shared_rootfs: krun,
            clock_sync: native,
            nested_virtualization: krun
                && cfg!(any(
                    all(target_os = "linux", target_arch = "x86_64"),
                    all(target_os = "macos", target_arch = "aarch64")
                )),
            disk_resize: native,
            hot_mounts: native && cfg!(feature = "native"),
            online_disk_snapshot: krun,
            ..Self::default()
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
/// A missing implementation must never acknowledge a control request.
macro_rules! unsupported_controls {
    ([$($mode:ident)*] $name:ident($($arg:ident: $ty:ty),*) -> $out:ty) => {
        $($mode)* fn $name(&self, $($arg: $ty),*) -> VmmResult<$out> {
            Err(VmmError::Unsupported(stringify!($name)))
        }
    };
}

macro_rules! optional_controls {
    ($($mode:ident)*) => {
        unsupported_controls!([$($mode)*] pause(_timeout: Duration) -> ());
        unsupported_controls!([$($mode)*] resume() -> ());
        unsupported_controls!([$($mode)*] set_memory_target_mib(_total_mib: u32, _timeout: Duration) -> ());
        unsupported_controls!([$($mode)*] memory_status(_timeout: Duration) -> MemoryStatus);
        unsupported_controls!([$($mode)*] set_vcpu_count(_count: u32, _timeout: Duration) -> ());
        unsupported_controls!([$($mode)*] vcpu_status() -> VcpuStatus);
    };
}

macro_rules! unsupported_mounts {
    ($($mode:ident)*) => {
        unsupported_controls!([$($mode)*] register_mount(_request: MountRegistration, _directory: File) -> ControlMount);
        unsupported_controls!([$($mode)*] find_registered_mount(_id: MountRequestId) -> Option<ControlMount>);
        unsupported_controls!([$($mode)*] list_mounts() -> Vec<ControlMount>);
        unsupported_controls!([$($mode)*] remove_mount(_export: &str) -> ());
    };
}

/// Shared across the shim's control and signal threads. Stop submits a request.
pub trait VmControl: Send + Sync {
    optional_controls!();
    unsupported_mounts!();
    unsupported_controls!([] status() -> VmStatus);
    unsupported_controls!([] stop() -> ());
    unsupported_controls!([] resize_disk(_block_id: &str, _bytes: u64, _timeout: Duration) -> u64);
    unsupported_controls!([] save_checkpoint(_target: &CheckpointTarget) -> ());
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
