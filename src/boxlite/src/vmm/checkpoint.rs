//! Host control paths and exclusive ownership of a paused backend.

use std::path::{Path, PathBuf};

use crate::runtime::layout::dirs as layout_dirs;
use crate::vmm::InstanceSpec;
use boxlite_shared::errors::{BoxliteError, BoxliteResult};

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const VMSTATE_CAPTURE_FILENAME: &str = "vmstate.krun";

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn vmstate_capture_path(box_tmp_dir: &Path) -> PathBuf {
    box_tmp_dir.join(VMSTATE_CAPTURE_FILENAME)
}

pub(crate) struct VmmRuntimePaths {
    #[cfg_attr(
        not(any(
            test,
            all(feature = "native", target_os = "linux", target_arch = "x86_64")
        )),
        allow(dead_code)
    )]
    pub(crate) vmm_socket_path: PathBuf,
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) box_tmp_dir: PathBuf,
}

#[cfg_attr(
    not(all(feature = "native", target_os = "linux", target_arch = "x86_64")),
    allow(dead_code)
)]
pub(crate) fn resolve_vmm_paths(spec: &InstanceSpec) -> BoxliteResult<VmmRuntimePaths> {
    let box_dir = spec
        .exit_file
        .parent()
        .ok_or_else(|| BoxliteError::Engine("the exit file has no box directory".into()))?;
    Ok(VmmRuntimePaths {
        vmm_socket_path: crate::net::socket_path::BoxSockets::new(
            spec.box_id.clone(),
            box_dir.join(layout_dirs::SOCKETS_DIR),
        )
        .vmm_sock(),
        box_tmp_dir: box_dir.join("tmp"),
    })
}

// Backend adapters are intentionally not registered until sandbox and FFI support land.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) mod owner;

#[cfg(test)]
#[path = "tests/checkpoint.rs"]
mod tests;
