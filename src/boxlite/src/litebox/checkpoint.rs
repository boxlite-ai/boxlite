//! Export-time disk validation and live full checkpoint capture.

use super::archive::{GUEST_ROOTFS_FILENAME, MEMORY_FILENAME, STATE_FILENAME};
use super::init::tasks::snapshot_template::{TEMPLATE_ROOT_QCOW2_FILE, TEMPLATE_ROOTS_DIR};
use crate::disk::{Qcow2Helper, constants::filenames::CONTAINER_DISK, qcow2};
use crate::runtime::layout::BoxFilesystemLayout;
use crate::runtime::rt_impl::RuntimeImpl;
use crate::util::{PidFileReader, PidRecord};
use crate::vmm::checkpoint::{
    checkpoint_capture_dir, checkpoint_capture_files, remove_capture_dir_ignore_not_found,
};
use crate::vmm::vmm_socket::{self, ControlError, ControlOp, ControlReply, VmCommand, VmReply};
use boxlite_shared::errors::{BoxliteError, BoxliteResult};
use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs::File;
use std::io::Seek;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// Runtime-managed directories permitted to hold backing files for full
/// checkpoint exports.
#[derive(Debug, Clone)]
pub(crate) struct ManagedDiskDirs {
    pub(crate) bases_dir: PathBuf,
    pub(crate) disk_images_dir: PathBuf,
    pub(crate) app_snapshot_roots: Vec<PathBuf>,
}

impl ManagedDiskDirs {
    pub(crate) fn from_runtime(runtime: &RuntimeImpl) -> BoxliteResult<Self> {
        let default_app_root = runtime.layout.app_snapshots_dir();
        let mut app_snapshot_roots = vec![default_app_root.clone()];
        if let Some(custom) = runtime.app_snapshots().dir.as_deref() {
            validate_clean_abs_path(custom, "app-snapshot root")?;
            if custom != default_app_root {
                app_snapshot_roots.push(custom.to_path_buf());
            }
        }
        Ok(Self {
            bases_dir: runtime.layout.bases_dir(),
            disk_images_dir: runtime.layout.image_layout().disk_images_dir(),
            app_snapshot_roots,
        })
    }
}

struct ValidatedExportDisks {
    vda: File,
    vda_id: (u64, u64),
    guest_rootfs: Option<File>,
    backing_files: Vec<(PathBuf, File)>,
}

fn regular_file(path: &Path, label: &str) -> BoxliteResult<File> {
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .map_err(|e| {
            BoxliteError::Storage(format!("failed to open {label} {}: {e}", path.display()))
        })?;
    if !file.metadata()?.is_file() {
        return Err(BoxliteError::InvalidState(format!(
            "{label} is not a regular file: {}",
            path.display()
        )));
    }
    Ok(file)
}

fn optional_regular_file(path: &Path, label: &str) -> BoxliteResult<Option<File>> {
    match File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
    {
        Ok(file) if file.metadata()?.is_file() => Ok(Some(file)),
        Ok(_) => Err(BoxliteError::InvalidState(format!(
            "{label} is not a regular file: {}",
            path.display()
        ))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(BoxliteError::Storage(format!(
            "failed to open {label} {}: {e}",
            path.display()
        ))),
    }
}

pub(in crate::litebox) fn directory(path: &Path, label: &str) -> BoxliteResult<File> {
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_CLOEXEC)
        .open(path)
        .map_err(|e| {
            BoxliteError::Storage(format!(
                "failed to open {label} directory {}: {e}",
                path.display()
            ))
        })?;
    if !file.metadata()?.is_dir() {
        return Err(BoxliteError::InvalidState(format!(
            "{label} is not a directory: {}",
            path.display()
        )));
    }
    Ok(file)
}

fn optional_directory(path: &Path, label: &str) -> BoxliteResult<Option<File>> {
    match File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_CLOEXEC)
        .open(path)
    {
        Ok(file) if file.metadata()?.is_dir() => Ok(Some(file)),
        Ok(_) => Err(BoxliteError::InvalidState(format!(
            "{label} is not a directory: {}",
            path.display()
        ))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(BoxliteError::Storage(format!(
            "failed to open {label} directory {}: {e}",
            path.display()
        ))),
    }
}

/// Reject non-absolute paths, `.`/`..` components, empty segments, and trailing slashes.
fn validate_clean_abs_path(path: &Path, label: &str) -> BoxliteResult<()> {
    let bytes = path.as_os_str().as_bytes();
    if !bytes.starts_with(b"/") || bytes.len() == 1 {
        return Err(BoxliteError::InvalidState(format!(
            "{label} must be an absolute path: {}",
            path.display()
        )));
    }
    if bytes[1..]
        .split(|&b| b == b'/')
        .any(|seg| seg.is_empty() || seg == b"." || seg == b"..")
        || path
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
    {
        return Err(BoxliteError::InvalidState(format!(
            "{label} must not contain '.', '..', empty, or trailing slash components: {}",
            path.display()
        )));
    }
    Ok(())
}

/// Check `boxes/`, `boxes/<id>/`, and `boxes/<id>/disks/` are non-symlink directories
/// while allowing `runtime_home` itself to be an alias (e.g. macOS `/var -> /private/var`).
pub(in crate::litebox) fn box_paths(layout: &BoxFilesystemLayout) -> BoxliteResult<()> {
    let box_root = layout.root();
    let boxes_dir = box_root.parent().ok_or_else(|| {
        BoxliteError::InvalidState(format!(
            "box root {} has no parent directory",
            box_root.display()
        ))
    })?;
    directory(boxes_dir, "boxes")?;
    directory(box_root, "box root")?;
    directory(&layout.disks_dir(), "box disks")?;
    Ok(())
}

fn identity(file: &File) -> BoxliteResult<(u64, u64)> {
    let meta = file.metadata()?;
    Ok((meta.dev(), meta.ino()))
}

fn require_qcow2_magic(file: &File, path: &Path, label: &str) -> BoxliteResult<()> {
    if !qcow2::has_qcow2_magic_from_file(file, path)? {
        return Err(BoxliteError::InvalidState(format!(
            "{label} is not a valid QCOW2 image: {}",
            path.display()
        )));
    }
    Ok(())
}

struct CanonicalManagedDirs {
    bases: Option<PathBuf>,
    disk_images: Option<PathBuf>,
    app_snapshot_roots: Vec<PathBuf>,
}

fn canonicalize_managed_dirs(managed: &ManagedDiskDirs) -> BoxliteResult<CanonicalManagedDirs> {
    let bases = optional_directory(&managed.bases_dir, "managed bases")?
        .map(|_| managed.bases_dir.canonicalize())
        .transpose()
        .map_err(|e| BoxliteError::Storage(format!("failed to canonicalize bases dir: {e}")))?;

    let disk_images = if let Some(images_dir) = managed.disk_images_dir.parent()
        && optional_directory(images_dir, "managed images")?.is_some()
        && optional_directory(&managed.disk_images_dir, "managed disk images")?.is_some()
    {
        Some(managed.disk_images_dir.canonicalize().map_err(|e| {
            BoxliteError::Storage(format!("failed to canonicalize disk-images dir: {e}"))
        })?)
    } else {
        None
    };

    let mut app_snapshot_roots = Vec::new();
    for root in &managed.app_snapshot_roots {
        validate_clean_abs_path(root, "app-snapshot root")?;
        if optional_directory(root, "app-snapshot root")?.is_none() {
            continue;
        }
        let roots_dir = root.join(TEMPLATE_ROOTS_DIR);
        if optional_directory(&roots_dir, "app-snapshot roots")?.is_none() {
            continue;
        }
        let canon = roots_dir.canonicalize().map_err(|e| {
            BoxliteError::Storage(format!(
                "failed to canonicalize app-snapshot roots {}: {e}",
                roots_dir.display()
            ))
        })?;
        if !app_snapshot_roots.contains(&canon) {
            app_snapshot_roots.push(canon);
        }
    }

    Ok(CanonicalManagedDirs {
        bases,
        disk_images,
        app_snapshot_roots,
    })
}

/// Open a backing file if it belongs directly to one of the managed stores.
/// Returns `(file, is_app_template_root)`.
fn open_managed_backing(path: &Path, dirs: &CanonicalManagedDirs) -> BoxliteResult<(File, bool)> {
    validate_clean_abs_path(path, "backing disk path")?;
    let parent = path.parent().ok_or_else(|| {
        BoxliteError::InvalidState(format!(
            "backing disk path has no parent directory: {}",
            path.display()
        ))
    })?;

    if let Some(bases) = &dirs.bases
        && parent == bases
    {
        return Ok((regular_file(path, "backing disk")?, false));
    }
    if let Some(images) = &dirs.disk_images
        && parent == images
    {
        return Ok((regular_file(path, "backing disk")?, false));
    }
    if path.file_name() == Some(OsStr::new(TEMPLATE_ROOT_QCOW2_FILE))
        && let Some(roots_dir) = parent.parent()
        && dirs.app_snapshot_roots.iter().any(|r| r == roots_dir)
    {
        directory(parent, "app-snapshot generation")?;
        return Ok((regular_file(path, "app-snapshot template root disk")?, true));
    }

    Err(BoxliteError::InvalidState(format!(
        "unmanaged backing disk path: {}",
        path.display()
    )))
}

fn validate_export_disks(
    layout: &BoxFilesystemLayout,
    managed: &ManagedDiskDirs,
    expect_guest_rootfs: bool,
) -> BoxliteResult<ValidatedExportDisks> {
    box_paths(layout)?;
    let dirs = canonicalize_managed_dirs(managed)?;

    let vda_path = layout.disk_path();
    let vda = regular_file(&vda_path, "box disk")?;
    require_qcow2_magic(&vda, &vda_path, "box disk")?;
    let vda_id = identity(&vda)?;
    let mut seen = HashSet::from([vda_id]);

    let checkpoint_dir = layout.checkpoint_dir();
    let guest_path = checkpoint_dir.join(GUEST_ROOTFS_FILENAME);
    let guest_rootfs = if expect_guest_rootfs {
        directory(&checkpoint_dir, "box checkpoint")?;
        let vdb = regular_file(&guest_path, "checkpoint guest rootfs")?;
        if !seen.insert(identity(&vdb)?) {
            return Err(BoxliteError::InvalidState(format!(
                "checkpoint guest rootfs aliases box disk: {}",
                guest_path.display()
            )));
        }
        Some(vdb)
    } else {
        if optional_directory(&checkpoint_dir, "box checkpoint")?.is_some()
            && optional_regular_file(&guest_path, "checkpoint guest rootfs")?.is_some()
        {
            return Err(BoxliteError::InvalidState(format!(
                "unexpected checkpoint guest rootfs for diskless VM: {}",
                guest_path.display()
            )));
        }
        None
    };

    let mut backing_files = Vec::new();
    let mut next = qcow2::read_backing_file_path_from_file(&vda, &vda_path)?;
    while let Some(name) = next {
        let path = PathBuf::from(name);
        if backing_files.len() >= qcow2::MAX_FLATTEN_BACKING_DEPTH {
            return Err(BoxliteError::InvalidState(format!(
                "backing chain exceeds maximum depth of {} at {}",
                qcow2::MAX_FLATTEN_BACKING_DEPTH,
                path.display()
            )));
        }
        let (file, is_app_template_root) = open_managed_backing(&path, &dirs)?;
        if !seen.insert(identity(&file)?) {
            return Err(BoxliteError::InvalidState(format!(
                "backing chain cycle or duplicate disk file at {}",
                path.display()
            )));
        }
        let require_qcow2 =
            is_app_template_root || path.extension().is_some_and(|ext| ext == "qcow2");
        let is_qcow2 = if require_qcow2 {
            require_qcow2_magic(&file, &path, "backing disk")?;
            true
        } else {
            qcow2::has_qcow2_magic_from_file(&file, &path)?
        };
        next = if is_qcow2 {
            qcow2::read_backing_file_path_from_file(&file, &path)?
        } else {
            None
        };
        backing_files.push((path, file));
    }

    Ok(ValidatedExportDisks {
        vda,
        vda_id,
        guest_rootfs,
        backing_files,
    })
}

fn verify_shim_pid(layout: &BoxFilesystemLayout, pid: u32) -> BoxliteResult<PidRecord> {
    let record = PidFileReader::at(layout.pid_file_path())
        .verified_shim()
        .ok_or_else(|| {
            BoxliteError::InvalidState(format!(
                "missing or unverified shim pid file at {} (expected PID {pid})",
                layout.pid_file_path().display()
            ))
        })?
        .identity();
    if record.pid != pid || record.start_time.is_none() {
        return Err(BoxliteError::InvalidState(format!(
            "shim pid record mismatch at {}: expected PID {pid}, found {}",
            layout.pid_file_path().display(),
            record.pid
        )));
    }
    Ok(record)
}

/// Pause the VM, snapshot memory and disk state into `staging`, resume the VM,
/// and flatten the frozen disk chain using the descriptors opened in this transaction.
pub(crate) fn capture_full_checkpoint(
    layout: &BoxFilesystemLayout,
    managed: &ManagedDiskDirs,
    pid: u32,
    expect_guest_rootfs: bool,
    staging: &Path,
    cancel: &CancellationToken,
    resume_failed: &AtomicBool,
) -> BoxliteResult<Option<PathBuf>> {
    if cancel.is_cancelled() {
        return Err(BoxliteError::Stopped("checkpoint cancelled".into()));
    }
    let initial_record = verify_shim_pid(layout, pid)?;
    let disks = validate_export_disks(layout, managed, expect_guest_rootfs)?;

    let check = || {
        if cancel.is_cancelled() {
            return Err(BoxliteError::Stopped("checkpoint cancelled".into()));
        }
        let current = verify_shim_pid(layout, pid)?;
        if current != initial_record {
            return Err(BoxliteError::InvalidState(format!(
                "shim process identity changed for PID {pid}"
            )));
        }
        Ok(())
    };
    check()?;

    let socket_path = layout.sockets().vmm_sock();
    let tmp_dir = layout.tmp_dir();
    let slot_dir = checkpoint_capture_dir(&tmp_dir);
    let slot_files = checkpoint_capture_files(&tmp_dir);
    let mut guard = ResumeGuard {
        socket_path: socket_path.clone(),
        slot_dir: slot_dir.clone(),
        state: ResumeState::Pending,
        resume_failed,
    };

    pause(&socket_path, &mut guard)?;
    check()?;
    expect(&socket_path, VmCommand::Save, VmReply::Saved)?;
    check()?;

    directory(&slot_dir, "checkpoint capture slot")?;
    let state = regular_file(&slot_files.state_path, "capture slot state")?;
    let memory = regular_file(&slot_files.memory_path, "capture slot memory")?;
    let state_meta = state.metadata()?;
    let memory_meta = memory.metadata()?;
    // SAFETY: geteuid has no preconditions.
    let euid = unsafe { libc::geteuid() };
    if state_meta.uid() != euid
        || state_meta.len() == 0
        || memory_meta.uid() != euid
        || memory_meta.len() == 0
        || (state_meta.dev(), state_meta.ino()) == (memory_meta.dev(), memory_meta.ino())
    {
        return Err(BoxliteError::InvalidState(format!(
            "invalid checkpoint capture slot files in {}",
            slot_dir.display()
        )));
    }

    if identity(&regular_file(&layout.disk_path(), "box disk")?)? != disks.vda_id {
        return Err(BoxliteError::InvalidState(format!(
            "box disk identity changed during checkpoint capture: {}",
            layout.disk_path().display()
        )));
    }
    let top = staging.join("top.qcow2");
    copy(&disks.vda, &top)?;
    let guest_rootfs_path = if let Some(vdb) = &disks.guest_rootfs {
        let dst = staging.join(GUEST_ROOTFS_FILENAME);
        copy(vdb, &dst)?;
        Some(dst)
    } else {
        None
    };
    check()?;

    // Mark failed before sending so Drop cleans the capture slot without
    // blocking on a second 120s Resume RPC if this call fails or panics.
    guard.state = ResumeState::Failed;
    expect(&socket_path, VmCommand::Resume, VmReply::Resumed)?;
    guard.state = ResumeState::Done;
    remove_capture_dir_ignore_not_found(&slot_dir)?;
    check()?;

    // Copy from the descriptors opened while paused so any later path change
    // cannot substitute a different generation.
    copy(&state, &staging.join(STATE_FILENAME))?;
    copy(&memory, &staging.join(MEMORY_FILENAME))?;
    check()?;

    Qcow2Helper::flatten_with_backing_files(
        &top,
        &disks.backing_files,
        &staging.join(CONTAINER_DISK),
    )?;
    std::fs::remove_file(&top)?;
    check()?;
    Ok(guest_rootfs_path)
}

fn copy(mut src: &File, dst: &Path) -> std::io::Result<()> {
    src.rewind()?;
    let mut file = File::options()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(dst)?;
    if std::io::copy(&mut src, &mut file)? != src.metadata()?.len() {
        return Err(std::io::Error::other("short checkpoint copy"));
    }
    Ok(())
}

fn control_error_to_boxlite(error: ControlError) -> BoxliteError {
    match error {
        ControlError::InvalidState(msg) => BoxliteError::InvalidState(msg),
        other => BoxliteError::Engine(other.to_string()),
    }
}

fn send(socket: &Path, command: VmCommand) -> BoxliteResult<VmReply> {
    match vmm_socket::exchange(
        socket,
        ControlOp::Vm { command },
        None,
        Duration::from_secs(120),
    )? {
        Ok(ControlReply::Vm(reply)) => Ok(reply),
        Ok(other) => Err(BoxliteError::InvalidState(format!(
            "unexpected control reply from {}: {other:?}",
            socket.display()
        ))),
        Err(error) => Err(control_error_to_boxlite(error)),
    }
}

fn pause(socket: &Path, guard: &mut ResumeGuard<'_>) -> BoxliteResult<()> {
    match vmm_socket::exchange(
        socket,
        ControlOp::Vm {
            command: VmCommand::Pause,
        },
        None,
        Duration::from_secs(120),
    )? {
        Ok(ControlReply::Vm(VmReply::Paused)) => Ok(()),
        Ok(other) => Err(BoxliteError::InvalidState(format!(
            "unexpected pause reply from {}: {other:?}",
            socket.display()
        ))),
        Err(error) => {
            if matches!(
                error,
                ControlError::Unsupported(_)
                    | ControlError::InvalidInput(_)
                    | ControlError::PauseCancelled(_)
            ) {
                guard.state = ResumeState::Done;
            }
            Err(control_error_to_boxlite(error))
        }
    }
}

fn expect(socket: &Path, command: VmCommand, expected: VmReply) -> BoxliteResult<()> {
    let reply = send(socket, command)?;
    if reply != expected {
        return Err(BoxliteError::InvalidState(format!(
            "unexpected reply from {}: expected {expected:?}, got {reply:?}",
            socket.display()
        )));
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ResumeState {
    Pending,
    Failed,
    Done,
}

struct ResumeGuard<'a> {
    socket_path: PathBuf,
    slot_dir: PathBuf,
    state: ResumeState,
    resume_failed: &'a AtomicBool,
}

impl Drop for ResumeGuard<'_> {
    fn drop(&mut self) {
        if self.state == ResumeState::Done {
            return;
        }
        if self.state == ResumeState::Pending {
            self.resume_failed.store(true, Ordering::Release);
            match expect(&self.socket_path, VmCommand::Resume, VmReply::Resumed) {
                Ok(()) => self.resume_failed.store(false, Ordering::Release),
                Err(error) => {
                    tracing::warn!(
                        %error,
                        "failed to best-effort resume VM after checkpoint interruption"
                    );
                }
            }
        } else {
            self.resume_failed.store(true, Ordering::Release);
        }
        if let Err(error) = remove_capture_dir_ignore_not_found(&self.slot_dir) {
            tracing::warn!(
                %error,
                slot = %self.slot_dir.display(),
                "failed to clean up checkpoint capture directory"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::BackingFormat;
    use crate::runtime::layout::{FsLayoutConfig, ImageFilesystemLayout, dirs};
    use std::fs;
    use std::os::unix::fs::symlink;

    struct ExportFixture {
        _dir: tempfile::TempDir,
        home: PathBuf,
        bases_dir: PathBuf,
        disk_images_dir: PathBuf,
        default_app_root: PathBuf,
        custom_app_root: PathBuf,
        layout: BoxFilesystemLayout,
    }

    impl ExportFixture {
        fn new() -> Self {
            let dir = tempfile::tempdir_in("/tmp").unwrap();
            let home = dir.path().to_owned();
            let bases_dir = home.join("bases");
            let images_dir = home.join(dirs::IMAGES_DIR);
            let disk_images_dir = ImageFilesystemLayout::new(images_dir).disk_images_dir();
            let default_app_root = home.join(dirs::APP_SNAPSHOTS_DIR);
            let custom_app_root = home.join("custom-app-snapshots");
            for path in [
                &bases_dir,
                &disk_images_dir,
                &default_app_root.join(TEMPLATE_ROOTS_DIR),
                &custom_app_root.join(TEMPLATE_ROOTS_DIR),
            ] {
                fs::create_dir_all(path).unwrap();
            }

            let box_id = crate::runtime::id::BoxIDMint::mint();
            let boxes_dir = home.join("boxes");
            fs::create_dir_all(&boxes_dir).unwrap();
            let layout = BoxFilesystemLayout::new(
                boxes_dir.join(box_id.as_str()),
                FsLayoutConfig::without_bind_mount(),
                false,
            );
            layout.prepare().unwrap();

            Self {
                _dir: dir,
                home,
                bases_dir,
                disk_images_dir,
                default_app_root,
                custom_app_root,
                layout,
            }
        }

        fn managed_dirs(&self, include_custom: bool) -> ManagedDiskDirs {
            let mut app_snapshot_roots = vec![self.default_app_root.clone()];
            if include_custom {
                app_snapshot_roots.push(self.custom_app_root.canonicalize().unwrap());
            }
            ManagedDiskDirs {
                bases_dir: self.bases_dir.clone(),
                disk_images_dir: self.disk_images_dir.clone(),
                app_snapshot_roots,
            }
        }

        fn write_raw_base(&self, dir: &Path, name: &str, marker: &[u8]) -> PathBuf {
            let path = dir.join(name);
            let mut bytes = vec![0u8; 256 * 1024];
            bytes[..marker.len()].copy_from_slice(marker);
            fs::write(&path, &bytes).unwrap();
            path
        }

        fn create_app_root_qcow2(
            &self,
            app_root: &Path,
            gen_name: &str,
            backing: &Path,
            marker: &[u8],
        ) -> PathBuf {
            let gen_dir = app_root.join(TEMPLATE_ROOTS_DIR).join(gen_name);
            fs::create_dir_all(&gen_dir).unwrap();
            let root_qcow2 = gen_dir.join(TEMPLATE_ROOT_QCOW2_FILE);
            let _ = Qcow2Helper::create_cow_child_disk(
                backing,
                BackingFormat::Raw,
                &root_qcow2,
                256 * 1024,
            )
            .unwrap()
            .leak();
            write_cluster_bytes(&root_qcow2, 65536, marker);
            root_qcow2
        }

        fn write_vda(&self, backing: &Path, fmt: BackingFormat, marker: &[u8]) {
            if self.layout.disk_path().exists() {
                fs::remove_file(self.layout.disk_path()).unwrap();
            }
            let _ = Qcow2Helper::create_cow_child_disk(
                backing,
                fmt,
                &self.layout.disk_path(),
                256 * 1024,
            )
            .unwrap()
            .leak();
            write_cluster_bytes(&self.layout.disk_path(), 131072, marker);
        }
    }

    fn rewrite_backing_file_path_raw(qcow2_path: &Path, backing: &str) {
        use std::io::{SeekFrom, Write};

        let bytes = backing.as_bytes();
        let offset = 1024u64;
        let mut f = File::options()
            .read(true)
            .write(true)
            .open(qcow2_path)
            .unwrap();
        f.seek(SeekFrom::Start(offset)).unwrap();
        f.write_all(bytes).unwrap();
        f.seek(SeekFrom::Start(8)).unwrap();
        f.write_all(&offset.to_be_bytes()).unwrap();
        f.write_all(&(bytes.len() as u32).to_be_bytes()).unwrap();
        f.sync_all().unwrap();
    }

    fn write_cluster_bytes(qcow2_path: &Path, virtual_offset: u64, data: &[u8]) {
        use std::io::{Read, SeekFrom, Write};

        let mut f = File::options()
            .read(true)
            .write(true)
            .open(qcow2_path)
            .unwrap();
        let mut hdr = [0u8; 104];
        f.read_exact(&mut hdr).unwrap();
        let cluster_bits = u32::from_be_bytes(hdr[20..24].try_into().unwrap());
        let l1_offset = u64::from_be_bytes(hdr[40..48].try_into().unwrap());
        let cluster_size = 1u64 << cluster_bits;
        let l2_entries = cluster_size / 8;
        let vc = virtual_offset / cluster_size;
        let l1_idx = vc / l2_entries;
        let l2_idx = vc % l2_entries;
        let file_len = f.metadata().unwrap().len();
        let mut next_offset = file_len.div_ceil(cluster_size) * cluster_size;

        f.seek(SeekFrom::Start(l1_offset + l1_idx * 8)).unwrap();
        let mut l1_buf = [0u8; 8];
        f.read_exact(&mut l1_buf).unwrap();
        let mut l2_offset = u64::from_be_bytes(l1_buf) & 0x00ff_ffff_ffff_fe00;
        if l2_offset == 0 {
            l2_offset = next_offset;
            next_offset += cluster_size;
            f.seek(SeekFrom::Start(l2_offset)).unwrap();
            f.write_all(&vec![0u8; cluster_size as usize]).unwrap();
            f.seek(SeekFrom::Start(l1_offset + l1_idx * 8)).unwrap();
            f.write_all(&(l2_offset | (1u64 << 63)).to_be_bytes())
                .unwrap();
        }
        let mut cluster = vec![0u8; cluster_size as usize];
        cluster[..data.len()].copy_from_slice(data);
        f.seek(SeekFrom::Start(next_offset)).unwrap();
        f.write_all(&cluster).unwrap();
        f.seek(SeekFrom::Start(l2_offset + l2_idx * 8)).unwrap();
        f.write_all(&(next_offset | (1u64 << 63)).to_be_bytes())
            .unwrap();
        f.sync_all().unwrap();
    }

    fn read_standalone_qcow2_prefix(qcow2_path: &Path, virtual_offset: u64, len: usize) -> Vec<u8> {
        use std::io::{Read, SeekFrom};

        let mut f = File::open(qcow2_path).unwrap();
        let mut hdr = [0u8; 104];
        f.read_exact(&mut hdr).unwrap();
        let cluster_bits = u32::from_be_bytes(hdr[20..24].try_into().unwrap());
        let l1_offset = u64::from_be_bytes(hdr[40..48].try_into().unwrap());
        let cluster_size = 1u64 << cluster_bits;
        let l2_entries = cluster_size / 8;
        let vc = virtual_offset / cluster_size;
        let l1_idx = vc / l2_entries;
        let l2_idx = vc % l2_entries;
        let in_cluster = virtual_offset % cluster_size;

        f.seek(SeekFrom::Start(l1_offset + l1_idx * 8)).unwrap();
        let mut l1_buf = [0u8; 8];
        f.read_exact(&mut l1_buf).unwrap();
        let l2_offset = u64::from_be_bytes(l1_buf) & 0x00ff_ffff_ffff_fe00;
        f.seek(SeekFrom::Start(l2_offset + l2_idx * 8)).unwrap();
        let mut l2_buf = [0u8; 8];
        f.read_exact(&mut l2_buf).unwrap();
        let data_offset = u64::from_be_bytes(l2_buf) & 0x00ff_ffff_ffff_fe00;

        let mut out = vec![0u8; len];
        f.seek(SeekFrom::Start(data_offset + in_cluster)).unwrap();
        f.read_exact(&mut out).unwrap();
        out
    }

    #[test]
    fn validate_export_disks_accepts_managed_stores_and_flattens_three_layers() {
        for (use_image_store, use_custom_app_root) in
            [(false, false), (true, false), (false, true), (true, true)]
        {
            let fx = ExportFixture::new();
            let base_dir = if use_image_store {
                &fx.disk_images_dir
            } else {
                &fx.bases_dir
            };
            let app_root = if use_custom_app_root {
                &fx.custom_app_root
            } else {
                &fx.default_app_root
            };
            let base = fx.write_raw_base(base_dir, "base.ext4", b"BASE");
            let root_qcow2 =
                fx.create_app_root_qcow2(app_root, "app-v1-testkey-012345", &base, b"TMPL");
            fx.write_vda(&root_qcow2, BackingFormat::Qcow2, b"TOPP");

            let validated =
                validate_export_disks(&fx.layout, &fx.managed_dirs(use_custom_app_root), false)
                    .expect("managed 3-layer chain must be accepted");
            assert!(validated.guest_rootfs.is_none());

            let top = fx.home.join("top.qcow2");
            let flattened = fx.home.join("container.qcow2");
            copy(&validated.vda, &top).unwrap();
            // Remove app_root before flatten to verify backing fds are used directly.
            fs::remove_dir_all(app_root).unwrap();
            Qcow2Helper::flatten_with_backing_files(&top, &validated.backing_files, &flattened)
                .unwrap();
            assert!(qcow2::read_backing_file_path(&flattened).unwrap().is_none());
            assert_eq!(&read_standalone_qcow2_prefix(&flattened, 0, 4), b"BASE");
            assert_eq!(&read_standalone_qcow2_prefix(&flattened, 65536, 4), b"TMPL");
            assert_eq!(
                &read_standalone_qcow2_prefix(&flattened, 131072, 4),
                b"TOPP"
            );
            fx.layout.sockets().remove();
        }
    }

    #[test]
    fn validate_export_disks_enforces_guest_rootfs_topology() {
        let fx = ExportFixture::new();
        let base = fx.write_raw_base(&fx.bases_dir, "base.ext4", b"BASE");
        fx.write_vda(&base, BackingFormat::Raw, b"TOPP");

        // Missing optional candidate dirs are skipped.
        fs::remove_dir_all(&fx.disk_images_dir).unwrap();
        fs::remove_dir_all(&fx.default_app_root).unwrap();
        assert!(
            validate_export_disks(&fx.layout, &fx.managed_dirs(false), false)
                .unwrap()
                .guest_rootfs
                .is_none()
        );
        assert!(validate_export_disks(&fx.layout, &fx.managed_dirs(false), true).is_err());

        fs::create_dir_all(fx.layout.checkpoint_dir()).unwrap();
        let guest = fx.layout.checkpoint_dir().join(GUEST_ROOTFS_FILENAME);
        fs::write(&guest, b"guest-bytes").unwrap();
        assert!(
            validate_export_disks(&fx.layout, &fx.managed_dirs(false), true)
                .unwrap()
                .guest_rootfs
                .is_some()
        );
        let err = validate_export_disks(&fx.layout, &fx.managed_dirs(false), false)
            .err()
            .expect("diskless VM must reject leftover guest-rootfs.ext4");
        assert!(
            err.to_string()
                .contains("unexpected checkpoint guest rootfs"),
            "{err}"
        );

        // Hardlinked guest-rootfs.ext4 aliasing vda must be rejected.
        fs::remove_file(&guest).unwrap();
        fs::hard_link(fx.layout.disk_path(), &guest).unwrap();
        assert!(validate_export_disks(&fx.layout, &fx.managed_dirs(false), true).is_err());

        // Symlinked checkpoint dir pointing at a valid guest-rootfs.ext4 must be rejected.
        fs::remove_file(&guest).unwrap();
        fs::write(&guest, b"guest-bytes").unwrap();
        let real_ckpt = fx.home.join("real-ckpt");
        fs::rename(fx.layout.checkpoint_dir(), &real_ckpt).unwrap();
        symlink(&real_ckpt, fx.layout.checkpoint_dir()).unwrap();
        assert!(validate_export_disks(&fx.layout, &fx.managed_dirs(false), true).is_err());
        fx.layout.sockets().remove();
    }

    #[test]
    fn validate_export_disks_rejects_symlinks_traversal_unmanaged_and_bad_templates() {
        // Symlinked managed candidate dirs must error (never skipped).
        for case in 0..5 {
            let fx = ExportFixture::new();
            let base = fx.write_raw_base(&fx.bases_dir, "base.ext4", b"BASE");
            fx.write_vda(&base, BackingFormat::Raw, b"TOPP");
            let target = match case {
                0 => fx.bases_dir.clone(),
                1 => fx.disk_images_dir.clone(),
                2 => fx.disk_images_dir.parent().unwrap().to_path_buf(),
                3 => fx.default_app_root.clone(),
                _ => fx.default_app_root.join(TEMPLATE_ROOTS_DIR),
            };
            let real = fx.home.join(format!("real-dir-{case}"));
            fs::rename(&target, &real).unwrap();
            symlink(&real, &target).unwrap();
            assert!(
                validate_export_disks(&fx.layout, &fx.managed_dirs(false), false).is_err(),
                "must reject symlinked managed dir case={case}"
            );
            fx.layout.sockets().remove();
        }

        // Lexical checks on custom app root and backing paths (`/.`, `/..`, trailing `/`).
        let fx = ExportFixture::new();
        let base = fx.write_raw_base(&fx.bases_dir, "base.ext4", b"BASE");
        fx.write_vda(&base, BackingFormat::Raw, b"TOPP");
        let base_canon = fx.bases_dir.canonicalize().unwrap();
        let default_canon = fx.default_app_root.canonicalize().unwrap();
        for bad_root in [
            PathBuf::from(format!("{}/.", default_canon.display())),
            PathBuf::from(format!("{}/", default_canon.display())),
            PathBuf::from(format!("{}/../app-snapshots", default_canon.display())),
        ] {
            let mut managed = fx.managed_dirs(false);
            managed.app_snapshot_roots.push(bad_root.clone());
            assert!(
                validate_export_disks(&fx.layout, &managed, false).is_err(),
                "must reject bad app root {}",
                bad_root.display()
            );
        }

        for bad_backing in [
            format!("{}/../bases/base.ext4", fx.disk_images_dir.display()),
            format!("{}/./base.ext4", base_canon.display()),
            "base.ext4".to_string(),
        ] {
            rewrite_backing_file_path_raw(&fx.layout.disk_path(), &bad_backing);
            assert!(
                validate_export_disks(&fx.layout, &fx.managed_dirs(false), false).is_err(),
                "must reject bad backing {bad_backing}"
            );
        }

        // Unmanaged path, nested app-snapshot dir, wrong filename, and symlinked root.qcow2.
        let outside = fx.write_raw_base(&fx.home, "outside.ext4", b"EVIL");
        fx.write_vda(&outside, BackingFormat::Raw, b"TOPP");
        assert!(validate_export_disks(&fx.layout, &fx.managed_dirs(false), false).is_err());

        let nested_root = fx
            .default_app_root
            .join(TEMPLATE_ROOTS_DIR)
            .join("nested")
            .join("child")
            .join(TEMPLATE_ROOT_QCOW2_FILE);
        fs::create_dir_all(nested_root.parent().unwrap()).unwrap();
        let _ =
            Qcow2Helper::create_cow_child_disk(&base, BackingFormat::Raw, &nested_root, 256 * 1024)
                .unwrap()
                .leak();
        fx.write_vda(&nested_root, BackingFormat::Qcow2, b"TOPP");
        assert!(validate_export_disks(&fx.layout, &fx.managed_dirs(false), false).is_err());

        let wrong_name = fx
            .default_app_root
            .join(TEMPLATE_ROOTS_DIR)
            .join("gen-wrong")
            .join("other.qcow2");
        fs::create_dir_all(wrong_name.parent().unwrap()).unwrap();
        let _ =
            Qcow2Helper::create_cow_child_disk(&base, BackingFormat::Raw, &wrong_name, 256 * 1024)
                .unwrap()
                .leak();
        fx.write_vda(&wrong_name, BackingFormat::Qcow2, b"TOPP");
        assert!(validate_export_disks(&fx.layout, &fx.managed_dirs(false), false).is_err());

        // Corrupt template root.qcow2 missing QCOW2 magic must be rejected.
        let corrupt_gen = fx
            .default_app_root
            .join(TEMPLATE_ROOTS_DIR)
            .join("gen-corrupt");
        fs::create_dir_all(&corrupt_gen).unwrap();
        let corrupt_root = corrupt_gen.join(TEMPLATE_ROOT_QCOW2_FILE);
        fs::write(&corrupt_root, vec![0x42u8; 256 * 1024]).unwrap();
        fx.write_vda(&corrupt_root, BackingFormat::Qcow2, b"TOPP");
        let err = validate_export_disks(&fx.layout, &fx.managed_dirs(false), false)
            .err()
            .expect("corrupt template root.qcow2 must be rejected");
        assert!(err.to_string().contains("not a valid QCOW2"), "{err}");

        // Symlinked gen dir and symlinked root.qcow2 must be rejected.
        let root = fx.create_app_root_qcow2(&fx.default_app_root, "gen-link", &base, b"TMPL");
        fx.write_vda(&root, BackingFormat::Qcow2, b"TOPP");
        let real_root = fx.home.join("real-root.qcow2");
        fs::rename(&root, &real_root).unwrap();
        symlink(&real_root, &root).unwrap();
        assert!(validate_export_disks(&fx.layout, &fx.managed_dirs(false), false).is_err());
        fs::remove_file(&root).unwrap();
        fs::rename(&real_root, &root).unwrap();
        let real_gen = fx.home.join("real-gen");
        fs::rename(root.parent().unwrap(), &real_gen).unwrap();
        symlink(&real_gen, root.parent().unwrap()).unwrap();
        assert!(validate_export_disks(&fx.layout, &fx.managed_dirs(false), false).is_err());

        fx.layout.sockets().remove();
    }

    #[test]
    fn validate_export_disks_rejects_cycles_inode_aliases_and_excessive_depth() {
        let fx = ExportFixture::new();
        let base = fx.write_raw_base(&fx.bases_dir, "base.ext4", b"BASE");

        // Self-referencing cycle.
        let cycle = fx.bases_dir.join("cycle.qcow2");
        let _ = Qcow2Helper::create_cow_child_disk(&base, BackingFormat::Raw, &cycle, 256 * 1024)
            .unwrap()
            .leak();
        let cycle_canon = cycle.canonicalize().unwrap();
        rewrite_backing_file_path_raw(&cycle, cycle_canon.to_str().unwrap());
        fx.write_vda(&cycle, BackingFormat::Qcow2, b"TOPP");
        let err = validate_export_disks(&fx.layout, &fx.managed_dirs(false), false)
            .err()
            .expect("backing cycle must fail");
        assert!(err.to_string().contains("cycle or duplicate"), "{err}");

        // Same-inode hardlink alias within backing chain.
        let layer_a = fx.bases_dir.join("layer-a.qcow2");
        let layer_b = fx.bases_dir.join("layer-b.qcow2");
        let _ = Qcow2Helper::create_cow_child_disk(&base, BackingFormat::Raw, &layer_a, 256 * 1024)
            .unwrap()
            .leak();
        fs::hard_link(&layer_a, &layer_b).unwrap();
        let layer_b_canon = layer_b.canonicalize().unwrap();
        rewrite_backing_file_path_raw(&layer_a, layer_b_canon.to_str().unwrap());
        fx.write_vda(&layer_a, BackingFormat::Qcow2, b"TOPP");
        let err = validate_export_disks(&fx.layout, &fx.managed_dirs(false), false)
            .err()
            .expect("same-inode backing alias must fail");
        assert!(err.to_string().contains("cycle or duplicate"), "{err}");

        // Depth limit: 64 backing layers succeed, 65 fail.
        let mut prev = base;
        let mut prev_fmt = BackingFormat::Raw;
        for i in 0..(qcow2::MAX_FLATTEN_BACKING_DEPTH - 1) {
            let layer = fx.bases_dir.join(format!("depth-{i}.qcow2"));
            let _ = Qcow2Helper::create_cow_child_disk(&prev, prev_fmt, &layer, 256 * 1024)
                .unwrap()
                .leak();
            prev = layer;
            prev_fmt = BackingFormat::Qcow2;
        }
        fx.write_vda(&prev, BackingFormat::Qcow2, b"TOPP");
        validate_export_disks(&fx.layout, &fx.managed_dirs(false), false)
            .expect("64 backing layers must succeed");

        let one_more = fx.bases_dir.join("depth-over.qcow2");
        let _ =
            Qcow2Helper::create_cow_child_disk(&prev, BackingFormat::Qcow2, &one_more, 256 * 1024)
                .unwrap()
                .leak();
        fx.write_vda(&one_more, BackingFormat::Qcow2, b"TOPP");
        let err = validate_export_disks(&fx.layout, &fx.managed_dirs(false), false)
            .err()
            .expect("65 backing layers must fail");
        assert!(err.to_string().contains("maximum depth"), "{err}");

        fx.layout.sockets().remove();
    }
}
