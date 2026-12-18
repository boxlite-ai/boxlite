//! Shared VMM runtime path derivation helpers.

use std::path::PathBuf;

use boxlite_shared::errors::{BoxliteError, BoxliteResult};

use crate::rootfs::guest::Strategy;
use crate::runtime::layout::dirs as layout_dirs;
use crate::vmm::InstanceSpec;

/// Resolved host paths derived from an [`InstanceSpec`] for VMM control and
/// checkpoint operations.
#[allow(
    dead_code,
    reason = "fields other than vmm_socket_path are used by checkpoint capture in subsequent PRs"
)]
pub(crate) struct VmmRuntimePaths {
    pub(crate) vmm_socket_path: PathBuf,
    pub(crate) box_tmp_dir: PathBuf,
    pub(crate) container_disk_path: Option<PathBuf>,
    pub(crate) guest_rootfs_path: Option<PathBuf>,
}

/// Derive the VMM control socket, per-box temp directory, and primary disk
/// paths from `spec`.
#[allow(
    dead_code,
    reason = "called on Linux native engine and in subsequent checkpoint PRs"
)]
pub(crate) fn resolve_vmm_paths(spec: &InstanceSpec) -> BoxliteResult<VmmRuntimePaths> {
    let box_dir = spec
        .exit_file
        .parent()
        .ok_or_else(|| BoxliteError::Engine("the exit file has no box directory".into()))?;
    let vmm_socket_path = crate::net::socket_path::BoxSockets::new(
        spec.box_id.clone(),
        box_dir.join(layout_dirs::SOCKETS_DIR),
    )
    .vmm_sock();
    let box_tmp_dir = box_dir.join("tmp");
    let container_disk_path = spec
        .block_devices
        .devices()
        .iter()
        .find(|d| d.block_id == "vda")
        .map(|d| d.disk_path.clone());
    let guest_rootfs_path = spec
        .block_devices
        .devices()
        .iter()
        .find(|d| d.block_id == "vdb")
        .map(|d| d.disk_path.clone())
        .or_else(|| {
            spec.guest_rootfs
                .as_ref()
                .and_then(|rootfs| match &rootfs.strategy {
                    Strategy::Disk { disk_path, .. } => Some(disk_path.clone()),
                    _ => None,
                })
        });

    Ok(VmmRuntimePaths {
        vmm_socket_path,
        box_tmp_dir,
        container_disk_path,
        guest_rootfs_path,
    })
}

#[cfg(test)]
#[path = "tests/checkpoint.rs"]
mod tests;
