//! Host control paths and seccomp-safe atomic dual-file checkpoint capture helper.

use std::ffi::{CStr, CString};
use std::fs::{self, File};
use std::io;
use std::os::fd::IntoRawFd;
#[cfg(target_os = "linux")]
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use crate::litebox::archive::{MEMORY_FILENAME, STATE_FILENAME};
use crate::runtime::layout::dirs as layout_dirs;
use crate::vmm::vmm_socket::ControlError;
use crate::vmm::{CheckpointFiles, CheckpointTarget, InstanceSpec};
use boxlite_shared::errors::{BoxliteError, BoxliteResult};

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const CHECKPOINT_CAPTURE_DIRNAME: &str = "checkpoint";

#[cfg_attr(not(test), allow(dead_code))]
const TEMP_CAPTURE_DIRNAME: &str = ".checkpoint.tmp";

#[cfg_attr(not(test), allow(dead_code))]
const OLD_CAPTURE_DIRNAME: &str = ".checkpoint.old";

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn checkpoint_capture_dir(box_tmp_dir: &Path) -> PathBuf {
    box_tmp_dir.join(CHECKPOINT_CAPTURE_DIRNAME)
}

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn checkpoint_capture_files(box_tmp_dir: &Path) -> CheckpointFiles {
    CheckpointFiles::in_dir(checkpoint_capture_dir(box_tmp_dir))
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

/// Atomically capture dual-file checkpoint output into `{tmp_dir}/checkpoint/{state,memory}`.
///
/// Validates `tmp_dir` ownership and permissions (`O_NOFOLLOW | O_DIRECTORY | O_CLOEXEC`,
/// owned by the current effective UID, no group/world write bits), rejects
/// symlinks at the slot, temporary, or backup directory paths, clears stale
/// temporary/backup directories, creates a fresh `0o700` `.checkpoint.tmp/`, sets
/// `SIGXFSZ` to `SIG_IGN` so file-size limits surface as write errors, verifies
/// both `{state,memory}` outputs are regular non-symlink files, and publishes
/// the directory slot atomically.
///
/// On Linux this uses `SYS_renameat2`, `mkdirat`, and `unlinkat(..., AT_REMOVEDIR)`
/// so it stays within the shim's seccomp filter allowlist.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn capture_checkpoint(
    tmp_dir: &Path,
    write_checkpoint: impl FnOnce(&CheckpointTarget) -> Result<(), ControlError>,
) -> Result<(), ControlError> {
    validate_tmp_dir(tmp_dir).map_err(failed)?;
    let slot_dir = checkpoint_capture_dir(tmp_dir);
    let temp_dir = tmp_dir.join(TEMP_CAPTURE_DIRNAME);
    let old_dir = tmp_dir.join(OLD_CAPTURE_DIRNAME);
    reject_symlink(&slot_dir)?;
    reject_symlink(&temp_dir)?;
    reject_symlink(&old_dir)?;
    remove_capture_dir_ignore_not_found(&temp_dir).map_err(failed)?;
    remove_capture_dir_ignore_not_found(&old_dir).map_err(failed)?;
    create_private_dir(&temp_dir).map_err(failed)?;
    ignore_sigxfsz()?;

    let target = CheckpointTarget::in_dir(&temp_dir);
    let write_result = write_checkpoint(&target);
    if let Err(err) = write_result {
        let _ = remove_capture_dir_ignore_not_found(&temp_dir);
        return Err(err);
    }

    if let Err(err) = validate_regular_file(&target.state_path, STATE_FILENAME)
        .and_then(|()| validate_regular_file(&target.memory_path, MEMORY_FILENAME))
    {
        let _ = remove_capture_dir_ignore_not_found(&temp_dir);
        return Err(err);
    }

    publish_capture_dir(&temp_dir, &slot_dir, &old_dir)
}

#[cfg_attr(not(test), allow(dead_code))]
fn publish_capture_dir(
    temp_dir: &Path,
    slot_dir: &Path,
    old_dir: &Path,
) -> Result<(), ControlError> {
    match atomic_rename(temp_dir, slot_dir) {
        Ok(()) => Ok(()),
        Err(err) => {
            let is_dir_conflict =
                matches!(err.raw_os_error(), Some(libc::EEXIST | libc::ENOTEMPTY))
                    && matches!(
                        fs::symlink_metadata(slot_dir),
                        Ok(meta) if meta.file_type().is_dir()
                    );
            if !is_dir_conflict {
                let _ = remove_capture_dir_ignore_not_found(temp_dir);
                return Err(failed(err));
            }
            if let Err(move_old_err) = atomic_rename(slot_dir, old_dir) {
                let _ = remove_capture_dir_ignore_not_found(temp_dir);
                return Err(failed(move_old_err));
            }
            if let Err(publish_err) = atomic_rename(temp_dir, slot_dir) {
                let _ = atomic_rename(old_dir, slot_dir);
                let _ = remove_capture_dir_ignore_not_found(temp_dir);
                return Err(failed(publish_err));
            }
            let _ = remove_capture_dir_ignore_not_found(old_dir);
            Ok(())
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
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_CLOEXEC)
        .open(path)?;
    let meta = dir.metadata()?;
    // SAFETY: geteuid has no preconditions.
    if meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o022 != 0 {
        return Err(io::Error::other("untrusted VM control directory"));
    }
    Ok(())
}

#[cfg_attr(not(test), allow(dead_code))]
fn validate_regular_file(path: &Path, label: &str) -> Result<(), ControlError> {
    let meta = fs::symlink_metadata(path)
        .map_err(|err| ControlError::Failed(format!("missing checkpoint {label} file: {err}")))?;
    if meta.file_type().is_symlink() {
        return Err(ControlError::InvalidInput(format!(
            "checkpoint {label} file must not be a symlink"
        )));
    }
    if !meta.file_type().is_file() {
        return Err(ControlError::Failed(format!(
            "checkpoint {label} path must be a regular file"
        )));
    }
    Ok(())
}

#[cfg_attr(not(test), allow(dead_code))]
fn reject_symlink(path: &Path) -> Result<(), ControlError> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(ControlError::InvalidInput(
            "checkpoint capture path must not be a symlink".into(),
        )),
        Ok(_) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(failed(err)),
    }
}

#[cfg(target_os = "linux")]
#[cfg_attr(not(test), allow(dead_code))]
fn path_to_cstring(path: &Path) -> io::Result<CString> {
    CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL byte"))
}

#[cfg(target_os = "linux")]
#[cfg_attr(not(test), allow(dead_code))]
fn atomic_rename(src: &Path, dst: &Path) -> io::Result<()> {
    let src = path_to_cstring(src)?;
    let dst = path_to_cstring(dst)?;
    // SAFETY: both paths are valid NUL-terminated C strings.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            src.as_ptr(),
            libc::AT_FDCWD,
            dst.as_ptr(),
            0 as libc::c_uint,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(not(target_os = "linux"))]
#[cfg_attr(not(test), allow(dead_code))]
fn atomic_rename(src: &Path, dst: &Path) -> io::Result<()> {
    fs::rename(src, dst)
}

#[cfg(target_os = "linux")]
#[cfg_attr(not(test), allow(dead_code))]
fn create_private_dir(path: &Path) -> io::Result<()> {
    let c_path = path_to_cstring(path)?;
    // SAFETY: c_path is a valid NUL-terminated C string.
    let rc = unsafe { libc::mkdirat(libc::AT_FDCWD, c_path.as_ptr(), 0o700) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(not(target_os = "linux"))]
#[cfg_attr(not(test), allow(dead_code))]
fn create_private_dir(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new().mode(0o700).create(path)
}

#[cfg_attr(not(test), allow(dead_code))]
fn clear_errno() {
    #[cfg(target_os = "linux")]
    // SAFETY: __errno_location returns the current thread's errno slot.
    unsafe {
        *libc::__errno_location() = 0;
    }
    #[cfg(not(target_os = "linux"))]
    // SAFETY: __error returns the current thread's errno slot on Darwin/BSD.
    unsafe {
        *libc::__error() = 0;
    }
}

#[cfg_attr(not(test), allow(dead_code))]
fn remove_capture_dir_ignore_not_found(dir: &Path) -> io::Result<()> {
    let file = match File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_CLOEXEC)
        .open(dir)
    {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    remove_dir_contents_owned(file.into_raw_fd())?;
    remove_empty_dir(dir)
}

#[cfg_attr(not(test), allow(dead_code))]
fn remove_dir_contents_owned(fd: std::os::fd::RawFd) -> io::Result<()> {
    // SAFETY: caller transfers ownership of an open directory fd to fdopendir.
    let dirp = unsafe { libc::fdopendir(fd) };
    if dirp.is_null() {
        let err = io::Error::last_os_error();
        // SAFETY: fdopendir failed and did not take ownership of fd.
        unsafe { libc::close(fd) };
        return Err(err);
    }

    let result = (|| -> io::Result<()> {
        // SAFETY: dirp is a valid DIR* owned by this scope.
        let dir_fd = unsafe { libc::dirfd(dirp) };
        let mut entries: Vec<(CString, bool)> = Vec::new();
        loop {
            clear_errno();
            // SAFETY: dirp is a valid DIR* owned by this scope.
            let entry = unsafe { libc::readdir(dirp) };
            if entry.is_null() {
                let err = io::Error::last_os_error();
                if err.raw_os_error().unwrap_or(0) != 0 {
                    return Err(err);
                }
                break;
            }
            // SAFETY: d_name is a NUL-terminated entry name valid until next readdir/closedir.
            let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
            let bytes = name.to_bytes();
            if bytes == b"." || bytes == b".." {
                continue;
            }
            // SAFETY: entry is non-null and valid in this loop iteration.
            let d_type = unsafe { (*entry).d_type };
            let is_dir = if d_type == libc::DT_DIR {
                true
            } else if d_type == libc::DT_UNKNOWN {
                let mut stat: libc::stat = unsafe { std::mem::zeroed() };
                // SAFETY: dir_fd is open and name is NUL-terminated.
                let rc = unsafe {
                    libc::fstatat(dir_fd, name.as_ptr(), &mut stat, libc::AT_SYMLINK_NOFOLLOW)
                };
                if rc != 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::NotFound {
                        continue;
                    }
                    return Err(err);
                }
                (stat.st_mode & libc::S_IFMT) == libc::S_IFDIR
            } else {
                false
            };
            entries.push((name.to_owned(), is_dir));
        }

        for (name, is_dir) in entries {
            if is_dir {
                // SAFETY: dir_fd is open and name is NUL-terminated.
                let child_fd = unsafe {
                    libc::openat(
                        dir_fd,
                        name.as_ptr(),
                        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                    )
                };
                if child_fd < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::NotFound {
                        continue;
                    }
                    return Err(err);
                }
                remove_dir_contents_owned(child_fd)?;
                // SAFETY: dir_fd is open and name is NUL-terminated.
                let rc = unsafe { libc::unlinkat(dir_fd, name.as_ptr(), libc::AT_REMOVEDIR) };
                if rc != 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() != io::ErrorKind::NotFound {
                        return Err(err);
                    }
                }
            } else {
                // SAFETY: dir_fd is open and name is NUL-terminated.
                let rc = unsafe { libc::unlinkat(dir_fd, name.as_ptr(), 0) };
                if rc != 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() != io::ErrorKind::NotFound {
                        return Err(err);
                    }
                }
            }
        }
        Ok(())
    })();

    // SAFETY: closes dirp and its underlying fd exactly once.
    unsafe { libc::closedir(dirp) };
    result
}

#[cfg(target_os = "linux")]
#[cfg_attr(not(test), allow(dead_code))]
fn remove_empty_dir(dir: &Path) -> io::Result<()> {
    let c_path = path_to_cstring(dir)?;
    // SAFETY: c_path is a valid NUL-terminated C string.
    let rc = unsafe { libc::unlinkat(libc::AT_FDCWD, c_path.as_ptr(), libc::AT_REMOVEDIR) };
    if rc == 0 {
        Ok(())
    } else {
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::NotFound {
            Ok(())
        } else {
            Err(err)
        }
    }
}

#[cfg(not(target_os = "linux"))]
#[cfg_attr(not(test), allow(dead_code))]
fn remove_empty_dir(dir: &Path) -> io::Result<()> {
    match fs::remove_dir(dir) {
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
