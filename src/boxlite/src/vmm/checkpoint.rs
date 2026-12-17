//! Host control paths and stateless atomic vmstate capture helper.

use std::fs::{self, File};
use std::io;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use crate::runtime::layout::dirs as layout_dirs;
use crate::vmm::InstanceSpec;
use crate::vmm::vmm_socket::ControlError;
use boxlite_shared::errors::{BoxliteError, BoxliteResult};

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const VMSTATE_CAPTURE_FILENAME: &str = "vmstate.krun";

#[cfg_attr(not(test), allow(dead_code))]
const TEMP_VMSTATE_FILENAME: &str = ".vmstate.krun.tmp";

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

/// Atomically capture VM state into `{tmp_dir}/vmstate.krun`.
///
/// Validates `tmp_dir` ownership and permissions (`O_NOFOLLOW | O_DIRECTORY`,
/// owned by the current effective UID, no group/world write bits), rejects
/// symlinks at the target or temporary paths, clears any stale temporary file,
/// sets `SIGXFSZ` to `SIG_IGN` so file-size limits surface as write errors,
/// writes to `{tmp_dir}/.vmstate.krun.tmp`, and publishes via atomic `rename`.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn capture_vmstate(
    tmp_dir: &Path,
    write_vmstate: impl FnOnce(&Path) -> Result<(), ControlError>,
) -> Result<(), ControlError> {
    validate_tmp_dir(tmp_dir).map_err(failed)?;
    let slot_path = vmstate_capture_path(tmp_dir);
    let temp_path = tmp_dir.join(TEMP_VMSTATE_FILENAME);
    reject_symlink(&slot_path)?;
    reject_symlink(&temp_path)?;
    remove_file_ignore_not_found(&temp_path).map_err(failed)?;
    ignore_sigxfsz()?;
    match write_vmstate(&temp_path) {
        Ok(()) => {
            if let Err(err) = fs::rename(&temp_path, &slot_path) {
                let _ = fs::remove_file(&temp_path);
                return Err(failed(err));
            }
            Ok(())
        }
        Err(err) => {
            let _ = fs::remove_file(&temp_path);
            Err(err)
        }
    }
}

#[cfg_attr(not(test), allow(dead_code))]
fn failed(err: io::Error) -> ControlError {
    ControlError::Failed(err.to_string())
}

#[cfg_attr(not(test), allow(dead_code))]
fn validate_tmp_dir(path: &Path) -> io::Result<()> {
    let dir = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
        .open(path)?;
    let meta = dir.metadata()?;
    // SAFETY: geteuid has no preconditions.
    if meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o022 != 0 {
        return Err(io::Error::other("untrusted VM control directory"));
    }
    Ok(())
}

#[cfg_attr(not(test), allow(dead_code))]
fn reject_symlink(path: &Path) -> Result<(), ControlError> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(ControlError::InvalidInput(
            "vmstate capture path must not be a symlink".into(),
        )),
        Ok(_) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(failed(err)),
    }
}

#[cfg_attr(not(test), allow(dead_code))]
fn remove_file_ignore_not_found(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

#[cfg_attr(not(test), allow(dead_code))]
fn ignore_sigxfsz() -> Result<(), ControlError> {
    static IGNORED: OnceLock<bool> = OnceLock::new();
    // SAFETY: process-wide shim policy makes oversized writes report EFBIG.
    if *IGNORED
        .get_or_init(|| unsafe { libc::signal(libc::SIGXFSZ, libc::SIG_IGN) != libc::SIG_ERR })
    {
        Ok(())
    } else {
        Err(ControlError::Failed(
            "could not establish VM save file limit handling".into(),
        ))
    }
}

#[cfg(test)]
#[path = "tests/checkpoint.rs"]
mod tests;
