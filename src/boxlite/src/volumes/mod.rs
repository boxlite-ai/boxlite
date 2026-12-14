//! Volume management for guest VM and containers.
//!
//! Provides:
//! - `GuestVolumeManager` for virtiofs shares and block devices
//! - `ContainerVolumeManager` for container bind mounts
//! - `VolumeInfo` metadata for named volumes and the local filesystem backend

mod container_volume;
mod guest_volume;
mod local_store;
mod runner;
mod share;
mod staging;
mod store;
pub use container_volume::{ContainerMount, ContainerVolumeManager};
pub(crate) use container_volume::{ContainerMountPayload, MountRecord};
pub use guest_volume::GuestVolumeManager;
#[cfg(all(feature = "native", target_os = "linux", target_arch = "x86_64"))]
pub(crate) use local_store::validate_sub_path_syntax;
pub(crate) use local_store::{
    LocalVolumeStore, ResolvedLocalMount, ResolvedLocalMountPayload, VolumeReferenceMode,
};
pub(crate) use runner::{RUNNER_MOUNT_DIR, runner_mounts};
pub use share::{VolumeShare, classify_volume_share};
pub use staging::stage_single_file;
pub use store::VolumeInfo;
