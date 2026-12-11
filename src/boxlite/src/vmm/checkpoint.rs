//! Shared VMM runtime path derivation and paused checkpoint capture helpers.

use std::path::{Path, PathBuf};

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
        .or_else(|| match &spec.guest_rootfs.strategy {
            Strategy::Disk { disk_path, .. } => Some(disk_path.clone()),
            _ => None,
        });

    Ok(VmmRuntimePaths {
        vmm_socket_path,
        box_tmp_dir,
        container_disk_path,
        guest_rootfs_path,
    })
}

#[cfg(unix)]
#[cfg_attr(not(test), allow(dead_code))]
fn resolve_existing_dir(dir: &Path) -> std::io::Result<PathBuf> {
    use std::os::unix::fs::OpenOptionsExt;

    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY)
        .open(dir)?;

    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsRawFd;
        use std::os::unix::ffi::OsStrExt;

        let mut buf = [0u8; libc::PATH_MAX as usize];
        // F_GETPATH resolves the open directory vnode without lstat'ing sandboxed ancestor dirs.
        // SAFETY: `file` is a valid open directory fd and `buf` has length PATH_MAX.
        let rc = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETPATH, buf.as_mut_ptr()) };
        if rc == -1 {
            return Err(std::io::Error::last_os_error());
        }
        let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        Ok(PathBuf::from(std::ffi::OsStr::from_bytes(&buf[..len])))
    }

    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;

        std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        dir.canonicalize()
    }
}

#[cfg(unix)]
#[cfg_attr(not(test), allow(dead_code))]
fn ensure_within_tmp(
    target: &Path,
    box_tmp_dir: &Path,
) -> Result<PathBuf, crate::vmm::vmm_socket::ControlError> {
    use crate::vmm::vmm_socket::ControlError;

    if !target.is_absolute() {
        return Err(ControlError::InvalidInput(format!(
            "checkpoint path must be absolute: {}",
            target.display()
        )));
    }
    if target
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(ControlError::InvalidInput(format!(
            "checkpoint path cannot contain parent traversal: {}",
            target.display()
        )));
    }
    let file_name = target.file_name().ok_or_else(|| {
        ControlError::InvalidInput(format!(
            "checkpoint path has no file name: {}",
            target.display()
        ))
    })?;
    let parent = target.parent().ok_or_else(|| {
        ControlError::InvalidInput(format!(
            "checkpoint path has no parent directory: {}",
            target.display()
        ))
    })?;
    let canon_tmp = resolve_existing_dir(box_tmp_dir).map_err(|e| {
        ControlError::Failed(format!(
            "box tmp directory {} unavailable: {e}",
            box_tmp_dir.display()
        ))
    })?;
    let canon_parent = resolve_existing_dir(parent).map_err(|e| {
        ControlError::InvalidInput(format!(
            "checkpoint parent directory {} unavailable: {e}",
            parent.display()
        ))
    })?;
    if !canon_parent.starts_with(&canon_tmp) {
        return Err(ControlError::InvalidInput(format!(
            "checkpoint path {} must reside under {}",
            target.display(),
            box_tmp_dir.display()
        )));
    }
    let resolved = canon_parent.join(file_name);
    if let Ok(meta) = std::fs::symlink_metadata(&resolved)
        && meta.file_type().is_symlink()
    {
        return Err(ControlError::InvalidInput(format!(
            "checkpoint target cannot be a symlink: {}",
            resolved.display()
        )));
    }
    Ok(resolved)
}

#[cfg(unix)]
#[cfg_attr(not(test), allow(dead_code))]
fn ignore_sigxfsz_once() {
    static IGNORED: std::sync::Once = std::sync::Once::new();
    IGNORED.call_once(|| {
        // SAFETY: Setting SIGXFSZ to SIG_IGN is process-wide and prevents
        // RLIMIT_FSIZE from terminating the shim during checkpoint writes;
        // oversized writes/truncates instead return EFBIG so capture can fail
        // cleanly and resume the running VM.
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = libc::SIG_IGN;
            sa.sa_flags = 0;
            libc::sigemptyset(&mut sa.sa_mask);
            if libc::sigaction(libc::SIGXFSZ, &sa, std::ptr::null_mut()) != 0 {
                tracing::warn!(
                    error = %std::io::Error::last_os_error(),
                    "Failed to ignore SIGXFSZ before checkpoint capture"
                );
            }
        }
    });
}

#[cfg(unix)]
#[cfg_attr(not(test), allow(dead_code))]
fn finalize_capture_checkpoint(
    capture_result: Result<u64, crate::vmm::vmm_socket::ControlError>,
    resume: impl FnOnce() -> Result<(), crate::vmm::vmm_socket::ControlError>,
    guest_rootfs_path: Option<&Path>,
) -> crate::vmm::vmm_socket::ControlResponse {
    use crate::vmm::vmm_socket::{ControlError, ControlReply};

    match capture_result {
        Ok(vm_state_bytes) => {
            resume()?;
            Ok(ControlReply::CheckpointCaptured {
                vm_state_bytes,
                guest_rootfs_path: guest_rootfs_path.map(Path::to_path_buf),
            })
        }
        Err(err @ ControlError::ShimShutdown(_)) => Err(err),
        Err(capture_err) => {
            if let Err(resume_err) = resume() {
                tracing::error!(
                    capture_error = ?capture_err,
                    resume_error = ?resume_err,
                    "Failed to resume VM after checkpoint capture error"
                );
                if matches!(resume_err, ControlError::ShimShutdown(_)) {
                    return Err(resume_err);
                }
            }
            Err(capture_err)
        }
    }
}

/// Captures a paused VM's state and flattened container disk (`vda`).
///
/// Validates output paths under `box_tmp_dir`, ignores `SIGXFSZ` once,
/// pauses the VM, installs a panic-unwind resume guard, saves VM state,
/// flattens `vda`, and resumes the VM before returning.
#[cfg(unix)]
#[cfg_attr(not(test), allow(dead_code))]
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_paused_capture(
    box_tmp_dir: &Path,
    container_disk_path: Option<&Path>,
    guest_rootfs_path: Option<&Path>,
    vm_state_path: &Path,
    disk_dst_path: &Path,
    pause: impl FnOnce() -> Result<(), crate::vmm::vmm_socket::ControlError>,
    save_state: impl FnOnce(&Path) -> Result<(), crate::vmm::vmm_socket::ControlError>,
    resume: impl FnOnce() -> Result<(), crate::vmm::vmm_socket::ControlError>,
) -> crate::vmm::vmm_socket::ControlResponse {
    use crate::disk::Qcow2Helper;
    use crate::vmm::vmm_socket::ControlError;

    struct ResumeOnDrop<F: FnOnce() -> Result<(), ControlError>> {
        resume: Option<F>,
    }

    impl<F: FnOnce() -> Result<(), ControlError>> ResumeOnDrop<F> {
        fn disarm(&mut self) -> Option<F> {
            self.resume.take()
        }
    }

    impl<F: FnOnce() -> Result<(), ControlError>> Drop for ResumeOnDrop<F> {
        fn drop(&mut self) {
            if let Some(resume) = self.resume.take()
                && let Err(error) = resume()
            {
                tracing::error!(
                    %error,
                    "Failed to resume VM after checkpoint capture unwind"
                );
            }
        }
    }

    let vm_state_path = ensure_within_tmp(vm_state_path, box_tmp_dir)?;
    let disk_dst_path = ensure_within_tmp(disk_dst_path, box_tmp_dir)?;
    if vm_state_path == disk_dst_path {
        return Err(ControlError::InvalidInput(
            "checkpoint VM state and disk output paths must differ".into(),
        ));
    }
    let vda_path = container_disk_path.ok_or_else(|| {
        ControlError::Failed("no container disk (vda) configured for checkpoint".into())
    })?;

    ignore_sigxfsz_once();

    pause()?;
    let mut resume_guard = ResumeOnDrop {
        resume: Some(resume),
    };

    let capture_result = (|| -> Result<u64, ControlError> {
        save_state(&vm_state_path)?;

        Qcow2Helper::flatten(vda_path, &disk_dst_path)
            .map_err(|e| ControlError::Failed(format!("disk flatten failed: {e}")))?;

        let vm_state_bytes = std::fs::metadata(&vm_state_path)
            .map_err(|e| ControlError::Failed(format!("failed to stat vmstate file: {e}")))?
            .len();

        Ok(vm_state_bytes)
    })();

    let resume = resume_guard
        .disarm()
        .expect("resume guard must still be armed before finalize");
    finalize_capture_checkpoint(capture_result, resume, guest_rootfs_path)
}

#[cfg(test)]
#[path = "tests/checkpoint.rs"]
mod tests;
