//! Runtime-owned disk generations for checkpoint restore and capture.

use super::archive::{GUEST_ROOTFS_FILENAME, MEMORY_FILENAME, STATE_FILENAME};
use crate::disk::{Qcow2Helper, constants::filenames::CONTAINER_DISK, qcow2};
use crate::runtime::layout::{BoxFilesystemLayout, ImageFilesystemLayout, dirs};
use crate::util::{PidFileReader, PidRecord};
use crate::vmm::checkpoint::{
    checkpoint_capture_dir, checkpoint_capture_files, remove_capture_dir_ignore_not_found,
};
use crate::vmm::vmm_socket::{self, ControlError, ControlOp, ControlReply, VmCommand, VmReply};
use crate::vmm::{CheckpointFiles, DiskFormat, InstanceSpec, VmmKind};
use boxlite_shared::errors::{BoxliteError, BoxliteResult};
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::Seek;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};
use tokio_util::sync::CancellationToken;

fn invalid() -> BoxliteError {
    BoxliteError::InvalidState("unverified VM checkpoint generation".into())
}

fn regular(path: &Path) -> BoxliteResult<File> {
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(invalid());
    }
    Ok(file)
}

fn directory(path: &Path) -> BoxliteResult<()> {
    let dir = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_CLOEXEC)
        .open(path)?;
    if !dir.metadata()?.is_dir() {
        return Err(invalid());
    }
    Ok(())
}

// Accept aliases of the runtime home, not aliases below its managed roots.
fn box_paths(layout: &BoxFilesystemLayout) -> BoxliteResult<()> {
    directory(layout.root().parent().ok_or_else(invalid)?)?;
    directory(layout.root())?;
    directory(&layout.disks_dir())
}

fn identity(file: &File) -> BoxliteResult<(u64, u64)> {
    let m = file.metadata()?;
    Ok((m.dev(), m.ino()))
}

/// Pinned disk and optional checkpoint artifact handles captured before a
/// launch delivers configuration to a shim. Reattach does not manufacture this
/// evidence from placeholder disks, a PID, or a newer guest image.
pub(crate) struct LaunchDisks {
    vda: File,
    bases: Vec<(PathBuf, File)>,
    guest_rootfs: Option<(PathBuf, File)>,
    checkpoint: Option<(CheckpointFiles, File, File)>,
    stamps: Vec<(u64, SystemTime)>,
}

impl LaunchDisks {
    pub(crate) fn pin(
        spec: &InstanceSpec,
        layout: &BoxFilesystemLayout,
        bases: &Path,
    ) -> BoxliteResult<Self> {
        let paths = crate::vmm::checkpoint::resolve_vmm_paths(spec)?;
        let expected_checkpoint = CheckpointFiles::in_dir(layout.checkpoint_dir());
        if paths.box_tmp_dir != layout.tmp_dir()
            || paths.vmm_socket_path != layout.sockets().vmm_sock()
        {
            return Err(invalid());
        }
        let guest_root_path = match spec.block_devices.devices() {
            [vda] => {
                if spec.engine != VmmKind::Native
                    || spec.guest_rootfs.is_some()
                    || vda.block_id != "vda"
                    || vda.read_only
                    || vda.format != DiskFormat::Qcow2
                    || vda.disk_path != layout.disk_path()
                    || spec
                        .checkpoint_restore
                        .as_ref()
                        .is_some_and(|files| files != &expected_checkpoint)
                {
                    return Err(invalid());
                }
                None
            }
            [vda, vdb] => {
                if vda.block_id != "vda"
                    || vda.read_only
                    || vda.format != DiskFormat::Qcow2
                    || vda.disk_path != layout.disk_path()
                    || vdb.block_id != "vdb"
                    || !vdb.read_only
                    || vdb.format != DiskFormat::Raw
                    || spec.checkpoint_restore.as_ref().is_some_and(|files| {
                        files != &expected_checkpoint
                            || vdb.disk_path != layout.checkpoint_dir().join(GUEST_ROOTFS_FILENAME)
                    })
                    || !matches!(
                        spec.guest_rootfs.as_ref().map(|rootfs| &rootfs.strategy),
                        Some(crate::rootfs::guest::Strategy::Disk { disk_path, .. }) if disk_path == &vdb.disk_path
                    )
                {
                    return Err(invalid());
                }
                Some(vdb.disk_path.as_path())
            }
            _ => return Err(invalid()),
        };
        let mut disks = Self::open_inner(layout, bases, guest_root_path)?;
        if let Some(files) = spec.checkpoint_restore.as_ref() {
            directory(&layout.checkpoint_dir())?;
            let state_file = regular(&files.state_path)?;
            let memory_file = regular(&files.memory_path)?;
            let mut seen = HashSet::from([identity(&disks.vda)?]);
            if let Some((_, vdb)) = &disks.guest_rootfs {
                seen.insert(identity(vdb)?);
            }
            for (_, file) in &disks.bases {
                seen.insert(identity(file)?);
            }
            if !seen.insert(identity(&state_file)?) || !seen.insert(identity(&memory_file)?) {
                return Err(invalid());
            }
            disks.checkpoint = Some((files.clone(), state_file, memory_file));
        }
        Ok(disks)
    }

    #[cfg(test)]
    pub(super) fn open(
        layout: &BoxFilesystemLayout,
        bases: &Path,
        root: &Path,
    ) -> BoxliteResult<Self> {
        Self::open_inner(layout, bases, Some(root))
    }

    pub(super) fn open_inner(
        layout: &BoxFilesystemLayout,
        bases: &Path,
        root: Option<&Path>,
    ) -> BoxliteResult<Self> {
        box_paths(layout)?;
        directory(bases)?;
        let images = bases.parent().ok_or_else(invalid)?.join(dirs::IMAGES_DIR);
        let cache = ImageFilesystemLayout::new(images.clone()).disk_images_dir();
        let managed = |p: &Path, store: &Path| -> BoxliteResult<bool> {
            if !p.is_absolute() {
                return Ok(false);
            }
            let parent = p.parent().ok_or_else(invalid)?;
            directory(parent)?;
            Ok(parent.canonicalize()? == store.canonicalize()?)
        };
        let vda = regular(&layout.disk_path())?;
        let mut seen = HashSet::from([identity(&vda)?]);
        let guest_rootfs = if let Some(root) = root {
            if root == layout.checkpoint_dir().join(GUEST_ROOTFS_FILENAME) {
                directory(&layout.checkpoint_dir())?;
            } else if !managed(root, bases)? {
                return Err(invalid());
            }
            let vdb = regular(root)?;
            if !seen.insert(identity(&vdb)?) {
                return Err(invalid());
            }
            Some((root.to_owned(), vdb))
        } else {
            None
        };
        let mut layers = Vec::new();
        let mut next = qcow2::read_backing_file_path(&layout.disk_path())?;
        while let Some(name) = next {
            let path = PathBuf::from(name);
            // Only runtime-managed immutable bases. Another box's snapshots
            // can be rebased or removed by a force operation.
            if layers.len() >= 64 {
                return Err(invalid());
            }
            if !managed(&path, bases)? {
                directory(&images)?;
                directory(&cache)?;
                if !managed(&path, &cache)? {
                    return Err(invalid());
                }
            }
            let file = regular(&path)?;
            if !seen.insert(identity(&file)?) {
                return Err(invalid());
            }
            next = if qcow2::has_qcow2_magic(&path)? {
                qcow2::read_backing_file_path(&path)?
            } else {
                None
            };
            layers.push((path, file));
        }
        let mut disks = Self {
            vda,
            bases: layers,
            guest_rootfs,
            checkpoint: None,
            stamps: Vec::new(),
        };
        disks.stamps = disks.immutable_stamps()?;
        Ok(disks)
    }

    fn immutable_stamps(&self) -> BoxliteResult<Vec<(u64, SystemTime)>> {
        self.bases
            .iter()
            .map(|(_, f)| f)
            .chain(self.guest_rootfs.iter().map(|(_, f)| f))
            .map(|f| {
                let m = f.metadata()?;
                Ok((m.len(), m.modified()?))
            })
            .collect()
    }

    pub(super) fn image_overlay(
        &self,
        layout: &BoxFilesystemLayout,
    ) -> BoxliteResult<(File, PathBuf, File)> {
        self.verify_disk_identities(layout)?;
        let [(path, base)] = self.bases.as_slice() else {
            return Err(BoxliteError::InvalidState(
                "expected a direct image backing".into(),
            ));
        };
        Ok((self.vda.try_clone()?, path.clone(), base.try_clone()?))
    }

    pub(super) fn flatten_source(
        &self,
        layout: &BoxFilesystemLayout,
        dest: &Path,
    ) -> BoxliteResult<()> {
        self.verify_disk_identities(layout)?;
        Qcow2Helper::flatten_pinned(&layout.disk_path(), &self.bases, dest)?;
        self.verify_disk_identities(layout)
    }

    fn verify_disk_identities(&self, layout: &BoxFilesystemLayout) -> BoxliteResult<()> {
        box_paths(layout)?;
        if identity(&regular(&layout.disk_path())?)? != identity(&self.vda)?
            || self.immutable_stamps()? != self.stamps
        {
            return Err(invalid());
        }
        for (name, pinned) in self
            .bases
            .iter()
            .map(|(name, file)| (name, file))
            .chain(self.guest_rootfs.iter().map(|(name, file)| (name, file)))
        {
            if identity(&regular(name)?)? != identity(pinned)? {
                return Err(invalid());
            }
        }
        Ok(())
    }

    pub(crate) fn bind(
        self,
        layout: &BoxFilesystemLayout,
        pid: u32,
    ) -> BoxliteResult<RunningDisks> {
        let record = PidFileReader::at(layout.pid_file_path())
            .verified_shim()
            .ok_or_else(invalid)?
            .identity();
        if record.pid != pid || record.start_time.is_none() {
            return Err(invalid());
        }
        self.verify_disk_identities(layout)?;
        if let Some((files, state_file, memory_file)) = &self.checkpoint {
            directory(&layout.checkpoint_dir())?;
            if identity(&regular(&files.state_path)?)? != identity(state_file)?
                || identity(&regular(&files.memory_path)?)? != identity(memory_file)?
            {
                return Err(invalid());
            }
        }
        Ok(RunningDisks {
            disks: self,
            record,
        })
    }
}

pub(crate) struct RunningDisks {
    disks: LaunchDisks,
    record: PidRecord,
}

impl RunningDisks {
    pub(crate) fn verify(&self, layout: &BoxFilesystemLayout) -> BoxliteResult<()> {
        box_paths(layout)?;
        let current = PidFileReader::at(layout.pid_file_path())
            .verified_shim()
            .ok_or_else(invalid)?
            .identity();
        if current != self.record {
            return Err(invalid());
        }
        self.disks.verify_disk_identities(layout)
    }

    pub(crate) fn confirm(&self, layout: &BoxFilesystemLayout, pid: u32) -> BoxliteResult<()> {
        if self.record.pid != pid {
            return Err(invalid());
        }
        self.verify(layout)
    }

    fn verify_pinned(&self, layout: &BoxFilesystemLayout) -> BoxliteResult<()> {
        box_paths(layout)?;
        let current = PidFileReader::at(layout.pid_file_path())
            .verified_shim()
            .ok_or_else(invalid)?
            .identity();
        if current != self.record
            || identity(&regular(&layout.disk_path())?)? != identity(&self.disks.vda)?
            || self.disks.immutable_stamps()? != self.disks.stamps
        {
            return Err(invalid());
        }
        Ok(())
    }

    fn confirm_pinned(&self, layout: &BoxFilesystemLayout, pid: u32) -> BoxliteResult<()> {
        if self.record.pid != pid {
            return Err(invalid());
        }
        self.verify_pinned(layout)
    }

    pub(crate) fn capture(
        &self,
        layout: &BoxFilesystemLayout,
        pid: u32,
        staging: &Path,
        cancel: &CancellationToken,
        resume_failed: &AtomicBool,
    ) -> BoxliteResult<Option<PathBuf>> {
        let check = || {
            if cancel.is_cancelled() {
                return Err(BoxliteError::Stopped("checkpoint cancelled".into()));
            }
            self.confirm_pinned(layout, pid)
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
        directory(&tmp_dir)?;
        directory(&slot_dir)?;
        let state = regular(&slot_files.state_path)?;
        let memory = regular(&slot_files.memory_path)?;
        let state_meta = state.metadata()?;
        let memory_meta = memory.metadata()?;
        // SAFETY: geteuid has no preconditions.
        let euid = unsafe { libc::geteuid() };
        let state_id = (state_meta.dev(), state_meta.ino());
        let memory_id = (memory_meta.dev(), memory_meta.ino());
        if state_meta.uid() != euid
            || state_meta.len() == 0
            || memory_meta.uid() != euid
            || memory_meta.len() == 0
            || state_id == memory_id
        {
            return Err(invalid());
        }
        let top = staging.join("top.qcow2");
        copy(&self.disks.vda, &top)?;
        let guest_rootfs_path = if let Some((_, vdb)) = &self.disks.guest_rootfs {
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
        Qcow2Helper::flatten_pinned(&top, &self.disks.bases, &staging.join(CONTAINER_DISK))?;
        fs::remove_file(top)?;
        check()?;
        Ok(guest_rootfs_path)
    }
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
        Ok(_) => Err(invalid()),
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
        Ok(_) => Err(invalid()),
        Err(error) => {
            if matches!(
                error,
                ControlError::Unsupported(_)
                    | ControlError::InvalidInput(_)
                    | ControlError::PauseCancelled(_)
            ) {
                // These rejections happen before the VM enters the paused state.
                guard.state = ResumeState::Done;
            }
            Err(control_error_to_boxlite(error))
        }
    }
}

fn expect(socket: &Path, command: VmCommand, expected: VmReply) -> BoxliteResult<()> {
    if send(socket, command)? != expected {
        return Err(invalid());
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
            // Mark failed before sending so a panic inside Resume still fences the box.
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
                path = %self.slot_dir.display(),
                "failed to clean up checkpoint capture directory"
            );
        }
    }
}
