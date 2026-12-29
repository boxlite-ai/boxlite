//! Runtime-owned disk generations for checkpoint restore and capture.

use super::archive::{GUEST_ROOTFS_FILENAME, MEMORY_FILENAME, STATE_FILENAME};
use super::init::tasks::snapshot_template::{TEMPLATE_ROOT_QCOW2_FILE, TEMPLATE_ROOTS_DIR};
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
use std::path::{Component, Path, PathBuf};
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

fn private_directory(path: &Path) -> BoxliteResult<File> {
    let dir = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_CLOEXEC)
        .open(path)?;
    let meta = dir.metadata()?;
    // SAFETY: geteuid has no preconditions.
    let euid = unsafe { libc::geteuid() };
    if !meta.is_dir() || meta.uid() != euid || (meta.mode() & 0o077) != 0 {
        return Err(invalid());
    }
    Ok(dir)
}

fn private_readonly_regular(path: &Path) -> BoxliteResult<File> {
    let file = regular(path)?;
    let meta = file.metadata()?;
    // SAFETY: geteuid has no preconditions.
    let euid = unsafe { libc::geteuid() };
    if meta.uid() != euid || (meta.mode() & 0o777) != 0o400 {
        return Err(invalid());
    }
    Ok(file)
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    dev: u64,
    ino: u64,
    len: u64,
    modified: SystemTime,
}

impl FileStamp {
    fn from_file(file: &File) -> BoxliteResult<Self> {
        let meta = file.metadata()?;
        Ok(Self {
            dev: meta.dev(),
            ino: meta.ino(),
            len: meta.len(),
            modified: meta.modified()?,
        })
    }
}

#[derive(Clone, Copy)]
struct AllowedAppTemplateGen<'a> {
    template_root: &'a Path,
    gen_dir: &'a Path,
}

struct ValidatedAppTemplateGen {
    roots_dir: PathBuf,
    template_root_id: (u64, u64),
    roots_dir_id: (u64, u64),
    gen_dir_id: (u64, u64),
    canonical_gen_dir: PathBuf,
    root_qcow2_file: File,
    root_qcow2_stamp: FileStamp,
}

struct PinnedAppTemplate {
    template_root: PathBuf,
    template_root_id: (u64, u64),
    roots_dir: PathBuf,
    roots_dir_id: (u64, u64),
    gen_dir_id: (u64, u64),
    state_stamp: FileStamp,
    memory_stamp: FileStamp,
    root_qcow2_stamp: FileStamp,
}

struct VerifiedAppTemplateDirs {
    template_root_id: (u64, u64),
    roots_dir_id: (u64, u64),
    gen_dir_id: (u64, u64),
    canonical_gen_dir: PathBuf,
}

fn verify_app_template_dirs(
    template_root: &Path,
    roots_dir: &Path,
    gen_dir: &Path,
) -> BoxliteResult<VerifiedAppTemplateDirs> {
    if !template_root.is_absolute()
        || !roots_dir.is_absolute()
        || !gen_dir.is_absolute()
        || !matches!(gen_dir.components().next_back(), Some(Component::Normal(_)))
    {
        return Err(invalid());
    }
    let root_fd = private_directory(template_root)?;
    let roots_fd = private_directory(roots_dir)?;
    let gen_fd = private_directory(gen_dir)?;
    if roots_dir.parent() != Some(template_root)
        || roots_dir.file_name() != Some(std::ffi::OsStr::new(TEMPLATE_ROOTS_DIR))
    {
        return Err(invalid());
    }
    let gen_parent = gen_dir.parent().ok_or_else(invalid)?;
    let template_root_canonical = template_root.canonicalize()?;
    let roots_canonical = roots_dir.canonicalize()?;
    if roots_canonical.parent() != Some(template_root_canonical.as_path())
        || gen_parent != roots_dir
        || gen_parent.canonicalize()? != roots_canonical
    {
        return Err(invalid());
    }
    Ok(VerifiedAppTemplateDirs {
        template_root_id: identity(&root_fd)?,
        roots_dir_id: identity(&roots_fd)?,
        gen_dir_id: identity(&gen_fd)?,
        canonical_gen_dir: gen_dir.canonicalize()?,
    })
}

fn validate_allowed_app_template_gen(
    allowed: AllowedAppTemplateGen<'_>,
) -> BoxliteResult<ValidatedAppTemplateGen> {
    let roots_dir = allowed.template_root.join(TEMPLATE_ROOTS_DIR);
    let dirs = verify_app_template_dirs(allowed.template_root, &roots_dir, allowed.gen_dir)?;
    let root_qcow2_file =
        private_readonly_regular(&allowed.gen_dir.join(TEMPLATE_ROOT_QCOW2_FILE))?;
    let root_qcow2_stamp = FileStamp::from_file(&root_qcow2_file)?;
    Ok(ValidatedAppTemplateGen {
        roots_dir,
        template_root_id: dirs.template_root_id,
        roots_dir_id: dirs.roots_dir_id,
        gen_dir_id: dirs.gen_dir_id,
        canonical_gen_dir: dirs.canonical_gen_dir,
        root_qcow2_file,
        root_qcow2_stamp,
    })
}

fn is_allowed_template_root_qcow2(path: &Path, canonical_gen_dir: &Path) -> BoxliteResult<bool> {
    if !path.is_absolute()
        || path.file_name() != Some(std::ffi::OsStr::new(TEMPLATE_ROOT_QCOW2_FILE))
    {
        return Ok(false);
    }
    let parent = path.parent().ok_or_else(invalid)?;
    private_directory(parent)?;
    Ok(parent.canonicalize()? == canonical_gen_dir)
}

struct PinnedCheckpoint {
    files: CheckpointFiles,
    dir: PathBuf,
    app_template: Option<PinnedAppTemplate>,
    state_file: File,
    memory_file: File,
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
    checkpoint: Option<PinnedCheckpoint>,
    stamps: Vec<(u64, SystemTime)>,
}

impl LaunchDisks {
    pub(crate) fn pin(
        spec: &InstanceSpec,
        layout: &BoxFilesystemLayout,
        bases: &Path,
    ) -> BoxliteResult<Self> {
        Self::pin_inner(spec, layout, bases, None)
    }

    pub(crate) fn pin_for_app_template_restore(
        spec: &InstanceSpec,
        layout: &BoxFilesystemLayout,
        bases: &Path,
        template_root: &Path,
        allowed_gen_dir: &Path,
    ) -> BoxliteResult<Self> {
        Self::pin_inner(
            spec,
            layout,
            bases,
            Some(AllowedAppTemplateGen {
                template_root,
                gen_dir: allowed_gen_dir,
            }),
        )
    }

    fn pin_inner(
        spec: &InstanceSpec,
        layout: &BoxFilesystemLayout,
        bases: &Path,
        allowed_gen: Option<AllowedAppTemplateGen<'_>>,
    ) -> BoxliteResult<Self> {
        let paths = crate::vmm::checkpoint::resolve_vmm_paths(spec)?;
        if paths.box_tmp_dir != layout.tmp_dir()
            || paths.vmm_socket_path != layout.sockets().vmm_sock()
        {
            return Err(invalid());
        }
        let validated_gen = match allowed_gen {
            Some(allowed) => Some((allowed, validate_allowed_app_template_gen(allowed)?)),
            None => None,
        };
        let expected_checkpoint = match &validated_gen {
            Some((allowed, _)) => CheckpointFiles::in_dir(allowed.gen_dir),
            None => CheckpointFiles::in_dir(layout.checkpoint_dir()),
        };
        let guest_root_path = match spec.block_devices.devices() {
            [vda] => {
                let checkpoint_ok = if validated_gen.is_some() {
                    spec.checkpoint_restore.as_ref() == Some(&expected_checkpoint)
                } else {
                    spec.checkpoint_restore
                        .as_ref()
                        .is_none_or(|files| files == &expected_checkpoint)
                };
                if spec.engine != VmmKind::Native
                    || spec.guest_rootfs.is_some()
                    || vda.block_id != "vda"
                    || vda.read_only
                    || vda.format != DiskFormat::Qcow2
                    || vda.disk_path != layout.disk_path()
                    || !checkpoint_ok
                {
                    return Err(invalid());
                }
                None
            }
            [vda, vdb] if validated_gen.is_none() => {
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
        let allowed_root = validated_gen.as_ref().map(|(_, validated)| {
            (
                validated.canonical_gen_dir.as_path(),
                &validated.root_qcow2_file,
                validated.root_qcow2_stamp,
            )
        });
        let mut disks = Self::open_inner(layout, bases, guest_root_path, allowed_root)?;
        if let Some(files) = spec.checkpoint_restore.as_ref() {
            let (dir, app_template, state_file, memory_file) =
                if let Some((allowed, validated)) = &validated_gen {
                    if identity(&private_directory(allowed.gen_dir)?)? != validated.gen_dir_id {
                        return Err(invalid());
                    }
                    let state_file = private_readonly_regular(&files.state_path)?;
                    let memory_file = private_readonly_regular(&files.memory_path)?;
                    let (_, root_pinned) = disks.bases.first().ok_or_else(invalid)?;
                    let root_qcow2_stamp = FileStamp::from_file(root_pinned)?;
                    if root_qcow2_stamp != validated.root_qcow2_stamp {
                        return Err(invalid());
                    }
                    let app_template = PinnedAppTemplate {
                        template_root: allowed.template_root.to_owned(),
                        template_root_id: validated.template_root_id,
                        roots_dir: validated.roots_dir.clone(),
                        roots_dir_id: validated.roots_dir_id,
                        gen_dir_id: validated.gen_dir_id,
                        state_stamp: FileStamp::from_file(&state_file)?,
                        memory_stamp: FileStamp::from_file(&memory_file)?,
                        root_qcow2_stamp,
                    };
                    (
                        allowed.gen_dir.to_owned(),
                        Some(app_template),
                        state_file,
                        memory_file,
                    )
                } else {
                    directory(&layout.checkpoint_dir())?;
                    (
                        layout.checkpoint_dir(),
                        None,
                        regular(&files.state_path)?,
                        regular(&files.memory_path)?,
                    )
                };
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
            disks.checkpoint = Some(PinnedCheckpoint {
                files: files.clone(),
                dir,
                app_template,
                state_file,
                memory_file,
            });
        }
        Ok(disks)
    }

    #[cfg(test)]
    pub(super) fn open(
        layout: &BoxFilesystemLayout,
        bases: &Path,
        root: &Path,
    ) -> BoxliteResult<Self> {
        Self::open_inner(layout, bases, Some(root), None)
    }

    pub(super) fn open_for_migration(
        layout: &BoxFilesystemLayout,
        bases: &Path,
    ) -> BoxliteResult<Self> {
        Self::open_inner(layout, bases, None, None)
    }

    fn open_inner(
        layout: &BoxFilesystemLayout,
        bases: &Path,
        root: Option<&Path>,
        allowed_root: Option<(&Path, &File, FileStamp)>,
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
        let mut next = qcow2::read_backing_file_path_from_file(&vda, &layout.disk_path())?;
        if allowed_root.is_some() && next.is_none() {
            return Err(invalid());
        }
        while let Some(name) = next {
            let path = PathBuf::from(name);
            // Only runtime-managed immutable bases. Another box's snapshots
            // can be rebased or removed by a force operation.
            if layers.len() >= 64 {
                return Err(invalid());
            }
            let file = if layers.is_empty()
                && let Some((canonical_gen_dir, expected_root_file, expected_stamp)) = allowed_root
            {
                if !is_allowed_template_root_qcow2(&path, canonical_gen_dir)? {
                    return Err(invalid());
                }
                let candidate = private_readonly_regular(&path)?;
                if identity(&candidate)? != identity(expected_root_file)?
                    || FileStamp::from_file(&candidate)? != expected_stamp
                {
                    return Err(invalid());
                }
                candidate
            } else {
                if !managed(&path, bases)? {
                    directory(&images)?;
                    directory(&cache)?;
                    if !managed(&path, &cache)? {
                        return Err(invalid());
                    }
                }
                regular(&path)?
            };
            if !seen.insert(identity(&file)?) {
                return Err(invalid());
            }
            next = if qcow2::has_qcow2_magic_from_file(&file, &path)? {
                qcow2::read_backing_file_path_from_file(&file, &path)?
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
        if let Some(ckpt) = &self.checkpoint {
            if let Some(app_tmpl) = &ckpt.app_template {
                let dirs = verify_app_template_dirs(
                    &app_tmpl.template_root,
                    &app_tmpl.roots_dir,
                    &ckpt.dir,
                )?;
                if dirs.template_root_id != app_tmpl.template_root_id
                    || dirs.roots_dir_id != app_tmpl.roots_dir_id
                    || dirs.gen_dir_id != app_tmpl.gen_dir_id
                {
                    return Err(invalid());
                }
                let state_file = private_readonly_regular(&ckpt.files.state_path)?;
                let memory_file = private_readonly_regular(&ckpt.files.memory_path)?;
                if identity(&state_file)? != identity(&ckpt.state_file)?
                    || FileStamp::from_file(&state_file)? != app_tmpl.state_stamp
                    || identity(&memory_file)? != identity(&ckpt.memory_file)?
                    || FileStamp::from_file(&memory_file)? != app_tmpl.memory_stamp
                {
                    return Err(invalid());
                }
                let (root_path, root_pinned) = self.bases.first().ok_or_else(invalid)?;
                if !is_allowed_template_root_qcow2(root_path, &dirs.canonical_gen_dir)? {
                    return Err(invalid());
                }
                let root_qcow2_file = private_readonly_regular(root_path)?;
                if identity(&root_qcow2_file)? != identity(root_pinned)?
                    || FileStamp::from_file(&root_qcow2_file)? != app_tmpl.root_qcow2_stamp
                {
                    return Err(invalid());
                }
            } else {
                directory(&layout.checkpoint_dir())?;
                if identity(&regular(&ckpt.files.state_path)?)? != identity(&ckpt.state_file)?
                    || identity(&regular(&ckpt.files.memory_path)?)? != identity(&ckpt.memory_file)?
                {
                    return Err(invalid());
                }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::BackingFormat;
    use crate::runtime::layout::FsLayoutConfig;
    use crate::util::{PidFileWriter, ShimPidRecord};
    use boxlite_shared::BoxTransport;
    use std::os::unix::fs::{PermissionsExt, symlink};

    struct AppTemplateFixture {
        _dir: tempfile::TempDir,
        bases_dir: PathBuf,
        template_root: PathBuf,
        roots_dir: PathBuf,
        gen_dir: PathBuf,
        layout: BoxFilesystemLayout,
        spec: InstanceSpec,
        base_path: PathBuf,
        root_qcow2_path: PathBuf,
    }

    impl AppTemplateFixture {
        fn new(use_image_store: bool) -> Self {
            let dir = tempfile::tempdir_in("/tmp").unwrap();
            let home = dir.path();
            let bases_dir = home.join("bases");
            let images_dir = home.join(dirs::IMAGES_DIR);
            let images_disk_dir = ImageFilesystemLayout::new(images_dir).disk_images_dir();
            fs::create_dir_all(&bases_dir).unwrap();
            fs::create_dir_all(&images_disk_dir).unwrap();

            let base_dir = if use_image_store {
                &images_disk_dir
            } else {
                &bases_dir
            };
            let base_path = base_dir.join("base.ext4");
            let mut base_bytes = vec![0u8; 256 * 1024];
            base_bytes[..4].copy_from_slice(b"BASE");
            fs::write(&base_path, &base_bytes).unwrap();

            let template_root = home.join("app-snapshots");
            let roots_dir = template_root.join(TEMPLATE_ROOTS_DIR);
            let gen_dir = roots_dir.join("app-v1-testkey-0123456789abcdef");
            fs::create_dir_all(&gen_dir).unwrap();
            fs::set_permissions(&template_root, fs::Permissions::from_mode(0o700)).unwrap();
            fs::set_permissions(&roots_dir, fs::Permissions::from_mode(0o700)).unwrap();
            fs::set_permissions(&gen_dir, fs::Permissions::from_mode(0o700)).unwrap();

            let root_qcow2_path = gen_dir.join(TEMPLATE_ROOT_QCOW2_FILE);
            let root_disk = Qcow2Helper::create_cow_child_disk(
                &base_path,
                BackingFormat::Raw,
                &root_qcow2_path,
                256 * 1024,
            )
            .unwrap();
            let _ = root_disk.leak();
            write_cluster_bytes(&root_qcow2_path, 65536, b"TMPL");
            fs::set_permissions(&root_qcow2_path, fs::Permissions::from_mode(0o400)).unwrap();

            let state_path = gen_dir.join(STATE_FILENAME);
            let memory_path = gen_dir.join(MEMORY_FILENAME);
            fs::write(&state_path, b"state-bytes").unwrap();
            fs::write(&memory_path, b"memory-bytes").unwrap();
            fs::set_permissions(&state_path, fs::Permissions::from_mode(0o400)).unwrap();
            fs::set_permissions(&memory_path, fs::Permissions::from_mode(0o400)).unwrap();

            let box_id = crate::runtime::id::BoxIDMint::mint();
            let boxes_dir = home.join("boxes");
            fs::create_dir_all(&boxes_dir).unwrap();
            let layout = BoxFilesystemLayout::new(
                boxes_dir.join(box_id.as_str()),
                FsLayoutConfig::without_bind_mount(),
                false,
            );
            layout.prepare().unwrap();
            let cow_disk = Qcow2Helper::create_cow_child_disk(
                &root_qcow2_path,
                BackingFormat::Qcow2,
                &layout.disk_path(),
                256 * 1024,
            )
            .unwrap();
            let _ = cow_disk.leak();
            write_cluster_bytes(&layout.disk_path(), 131072, b"TOPP");

            let mut spec = crate::vmm::tests::instance_spec();
            spec.engine = VmmKind::Native;
            spec.box_id = box_id.to_string();
            spec.exit_file = layout.exit_file_path();
            spec.guest_rootfs = None;
            spec.transport = BoxTransport::unix(layout.sockets().box_sock());
            spec.ready_transport = BoxTransport::unix(layout.sockets().ready_sock());
            spec.block_devices = crate::vmm::BlockDevices::new();
            spec.block_devices.add(crate::vmm::BlockDevice {
                block_id: "vda".into(),
                disk_path: layout.disk_path(),
                read_only: false,
                format: DiskFormat::Qcow2,
            });
            spec.checkpoint_restore = Some(CheckpointFiles::in_dir(&gen_dir));

            Self {
                _dir: dir,
                bases_dir,
                template_root,
                roots_dir,
                gen_dir,
                layout,
                spec,
                base_path,
                root_qcow2_path,
            }
        }
    }

    fn write_cluster_bytes(qcow2_path: &Path, virtual_offset: u64, data: &[u8]) {
        use std::io::{Read, Seek, SeekFrom, Write};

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
        let data_offset = file_len.div_ceil(cluster_size) * cluster_size;

        f.seek(SeekFrom::Start(l1_offset + l1_idx * 8)).unwrap();
        let mut l1_buf = [0u8; 8];
        f.read_exact(&mut l1_buf).unwrap();
        let mut l2_offset = u64::from_be_bytes(l1_buf) & 0x00ff_ffff_ffff_fe00;
        let mut next_offset = data_offset;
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

    #[test]
    fn regular_pin_rejects_app_template_backing_while_app_template_pin_accepts_and_flattens() {
        for use_image_store in [false, true] {
            let mut fx = AppTemplateFixture::new(use_image_store);

            // Regular LaunchDisks::pin must stay strict and reject app-template backing
            // even when checkpoint_restore is None (isolating the backing-chain check).
            let saved_ckpt = fx.spec.checkpoint_restore.take();
            assert!(
                LaunchDisks::pin(&fx.spec, &fx.layout, &fx.bases_dir).is_err(),
                "LaunchDisks::pin must reject template_root/roots/<gen>/root.qcow2"
            );
            fx.spec.checkpoint_restore = saved_ckpt;

            let pinned = LaunchDisks::pin_for_app_template_restore(
                &fx.spec,
                &fx.layout,
                &fx.bases_dir,
                &fx.template_root,
                &fx.gen_dir,
            )
            .expect("pin_for_app_template_restore must accept valid 0700/0400 template gen");

            // Exact top -> root.qcow2 -> base_disk backing order.
            assert_eq!(pinned.bases.len(), 2);
            assert_eq!(
                pinned.bases[0].0.canonicalize().unwrap(),
                fx.root_qcow2_path.canonicalize().unwrap()
            );
            assert_eq!(
                pinned.bases[1].0.canonicalize().unwrap(),
                fx.base_path.canonicalize().unwrap()
            );

            // bind() must succeed without layout.checkpoint_dir() existing.
            assert!(!fx.layout.checkpoint_dir().exists());
            PidFileWriter::at(&fx.layout.pid_file_path())
                .unwrap()
                .write_shim(&ShimPidRecord::current())
                .unwrap();
            let running = pinned
                .bind(&fx.layout, std::process::id())
                .expect("bind must succeed for app-template restore");

            // Flatten using pinned handles and confirm output is standalone and merges all 3 layers.
            let top = fx._dir.path().join("top.qcow2");
            let flattened = fx._dir.path().join("container.qcow2");
            copy(&running.disks.vda, &top).unwrap();
            Qcow2Helper::flatten_pinned(&top, &running.disks.bases, &flattened)
                .expect("flatten_pinned must flatten [root.qcow2, base_disk]");
            assert!(qcow2::read_backing_file_path(&flattened).unwrap().is_none());

            // Delete template_root before reading the flattened file to prove independence.
            fs::remove_dir_all(&fx.template_root).unwrap();
            assert_eq!(&read_standalone_qcow2_prefix(&flattened, 0, 4), b"BASE");
            assert_eq!(&read_standalone_qcow2_prefix(&flattened, 65536, 4), b"TMPL");
            assert_eq!(
                &read_standalone_qcow2_prefix(&flattened, 131072, 4),
                b"TOPP"
            );
            fx.layout.sockets().remove();
        }
    }

    fn read_standalone_qcow2_prefix(qcow2_path: &Path, virtual_offset: u64, len: usize) -> Vec<u8> {
        use std::io::{Read, Seek, SeekFrom};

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
        assert_ne!(l2_offset, 0, "missing L2 table for offset {virtual_offset}");

        f.seek(SeekFrom::Start(l2_offset + l2_idx * 8)).unwrap();
        let mut l2_buf = [0u8; 8];
        f.read_exact(&mut l2_buf).unwrap();
        let data_offset = u64::from_be_bytes(l2_buf) & 0x00ff_ffff_ffff_fe00;
        assert_ne!(
            data_offset, 0,
            "missing data cluster for offset {virtual_offset}"
        );

        let mut out = vec![0u8; len];
        f.seek(SeekFrom::Start(data_offset + in_cluster)).unwrap();
        f.read_exact(&mut out).unwrap();
        out
    }

    #[test]
    fn app_template_pin_rejects_bad_perms_symlinks_wrong_dir_and_unmanaged_backing() {
        // Bad directory modes (0755).
        for pick in 0..3 {
            let fx = AppTemplateFixture::new(false);
            let dir = match pick {
                0 => &fx.template_root,
                1 => &fx.roots_dir,
                _ => &fx.gen_dir,
            };
            fs::set_permissions(dir, fs::Permissions::from_mode(0o755)).unwrap();
            assert!(
                LaunchDisks::pin_for_app_template_restore(
                    &fx.spec,
                    &fx.layout,
                    &fx.bases_dir,
                    &fx.template_root,
                    &fx.gen_dir,
                )
                .is_err(),
                "must reject 0755 dir pick={pick}"
            );
            fx.layout.sockets().remove();
        }

        // Bad file modes (0644) on root.qcow2, state, memory.
        for filename in [TEMPLATE_ROOT_QCOW2_FILE, STATE_FILENAME, MEMORY_FILENAME] {
            let fx = AppTemplateFixture::new(false);
            fs::set_permissions(fx.gen_dir.join(filename), fs::Permissions::from_mode(0o644))
                .unwrap();
            assert!(
                LaunchDisks::pin_for_app_template_restore(
                    &fx.spec,
                    &fx.layout,
                    &fx.bases_dir,
                    &fx.template_root,
                    &fx.gen_dir,
                )
                .is_err(),
                "must reject 0644 on {filename}"
            );
            fx.layout.sockets().remove();
        }

        // Symlinked gen_dir and symlinked root.qcow2.
        {
            let fx = AppTemplateFixture::new(false);
            let real_gen = fx._dir.path().join("real-gen");
            fs::rename(&fx.gen_dir, &real_gen).unwrap();
            symlink(&real_gen, &fx.gen_dir).unwrap();
            assert!(
                LaunchDisks::pin_for_app_template_restore(
                    &fx.spec,
                    &fx.layout,
                    &fx.bases_dir,
                    &fx.template_root,
                    &fx.gen_dir,
                )
                .is_err(),
                "must reject symlinked gen_dir"
            );
            fx.layout.sockets().remove();
        }
        {
            let fx = AppTemplateFixture::new(false);
            let real_root = fx._dir.path().join("real-root.qcow2");
            fs::rename(&fx.root_qcow2_path, &real_root).unwrap();
            symlink(&real_root, &fx.root_qcow2_path).unwrap();
            assert!(
                LaunchDisks::pin_for_app_template_restore(
                    &fx.spec,
                    &fx.layout,
                    &fx.bases_dir,
                    &fx.template_root,
                    &fx.gen_dir,
                )
                .is_err(),
                "must reject symlinked root.qcow2"
            );
            fx.layout.sockets().remove();
        }

        // allowed_gen_dir not a direct child of template_root/roots (all other
        // preconditions satisfied so only the direct-child check fails).
        {
            let mut fx = AppTemplateFixture::new(false);
            let nested = fx.roots_dir.join("nested").join("child");
            fs::create_dir_all(&nested).unwrap();
            fs::set_permissions(nested.parent().unwrap(), fs::Permissions::from_mode(0o700))
                .unwrap();
            fs::set_permissions(&nested, fs::Permissions::from_mode(0o700)).unwrap();

            let nested_root = nested.join(TEMPLATE_ROOT_QCOW2_FILE);
            let _ = Qcow2Helper::create_cow_child_disk(
                &fx.base_path,
                BackingFormat::Raw,
                &nested_root,
                256 * 1024,
            )
            .unwrap()
            .leak();
            fs::set_permissions(&nested_root, fs::Permissions::from_mode(0o400)).unwrap();
            fs::write(nested.join(STATE_FILENAME), b"state-bytes").unwrap();
            fs::write(nested.join(MEMORY_FILENAME), b"memory-bytes").unwrap();
            fs::set_permissions(
                nested.join(STATE_FILENAME),
                fs::Permissions::from_mode(0o400),
            )
            .unwrap();
            fs::set_permissions(
                nested.join(MEMORY_FILENAME),
                fs::Permissions::from_mode(0o400),
            )
            .unwrap();
            fs::remove_file(fx.layout.disk_path()).unwrap();
            let _ = Qcow2Helper::create_cow_child_disk(
                &nested_root,
                BackingFormat::Qcow2,
                &fx.layout.disk_path(),
                256 * 1024,
            )
            .unwrap()
            .leak();
            fx.spec.checkpoint_restore = Some(CheckpointFiles::in_dir(&nested));

            assert!(
                LaunchDisks::pin_for_app_template_restore(
                    &fx.spec,
                    &fx.layout,
                    &fx.bases_dir,
                    &fx.template_root,
                    &nested,
                )
                .is_err(),
                "must reject non-direct-child gen_dir"
            );
            fx.layout.sockets().remove();
        }

        // Unauthorized checkpoint_restore path or None.
        {
            let mut fx = AppTemplateFixture::new(false);
            let other = fx._dir.path().join("other-ckpt");
            fs::create_dir_all(&other).unwrap();
            fx.spec.checkpoint_restore = Some(CheckpointFiles::in_dir(&other));
            assert!(
                LaunchDisks::pin_for_app_template_restore(
                    &fx.spec,
                    &fx.layout,
                    &fx.bases_dir,
                    &fx.template_root,
                    &fx.gen_dir,
                )
                .is_err(),
                "must reject checkpoint_restore pointing outside allowed_gen_dir"
            );
            fx.spec.checkpoint_restore = None;
            assert!(
                LaunchDisks::pin_for_app_template_restore(
                    &fx.spec,
                    &fx.layout,
                    &fx.bases_dir,
                    &fx.template_root,
                    &fx.gen_dir,
                )
                .is_err(),
                "must reject missing checkpoint_restore"
            );
            fx.layout.sockets().remove();
        }

        // Unmanaged backing below root.qcow2.
        {
            let fx = AppTemplateFixture::new(false);
            let evil_base = fx._dir.path().join("evil.raw");
            fs::write(&evil_base, vec![0u8; 256 * 1024]).unwrap();
            let evil_root = fx.gen_dir.join("root-evil.qcow2");
            let _ = Qcow2Helper::create_cow_child_disk(
                &evil_base,
                BackingFormat::Raw,
                &evil_root,
                256 * 1024,
            )
            .unwrap()
            .leak();
            fs::set_permissions(&fx.root_qcow2_path, fs::Permissions::from_mode(0o600)).unwrap();
            fs::rename(&evil_root, &fx.root_qcow2_path).unwrap();
            fs::set_permissions(&fx.root_qcow2_path, fs::Permissions::from_mode(0o400)).unwrap();
            fs::remove_file(fx.layout.disk_path()).unwrap();
            let _ = Qcow2Helper::create_cow_child_disk(
                &fx.root_qcow2_path,
                BackingFormat::Qcow2,
                &fx.layout.disk_path(),
                256 * 1024,
            )
            .unwrap()
            .leak();
            assert!(
                LaunchDisks::pin_for_app_template_restore(
                    &fx.spec,
                    &fx.layout,
                    &fx.bases_dir,
                    &fx.template_root,
                    &fx.gen_dir,
                )
                .is_err(),
                "must reject unmanaged backing below root.qcow2"
            );
            fx.layout.sockets().remove();
        }
    }

    #[test]
    fn app_template_bind_rejects_tampered_dirs_and_files() {
        // Directory mode broadened to 0755 after pin.
        for pick in 0..3 {
            let fx = AppTemplateFixture::new(false);
            PidFileWriter::at(&fx.layout.pid_file_path())
                .unwrap()
                .write_shim(&ShimPidRecord::current())
                .unwrap();
            let pinned = LaunchDisks::pin_for_app_template_restore(
                &fx.spec,
                &fx.layout,
                &fx.bases_dir,
                &fx.template_root,
                &fx.gen_dir,
            )
            .expect("pin valid fixture");
            let dir = match pick {
                0 => &fx.template_root,
                1 => &fx.roots_dir,
                _ => &fx.gen_dir,
            };
            fs::set_permissions(dir, fs::Permissions::from_mode(0o755)).unwrap();
            assert!(
                pinned.bind(&fx.layout, std::process::id()).is_err(),
                "bind must reject 0755 dir pick={pick}"
            );
            fx.layout.sockets().remove();
        }

        // File mode broadened to 0644 after pin.
        for filename in [TEMPLATE_ROOT_QCOW2_FILE, STATE_FILENAME, MEMORY_FILENAME] {
            let fx = AppTemplateFixture::new(false);
            PidFileWriter::at(&fx.layout.pid_file_path())
                .unwrap()
                .write_shim(&ShimPidRecord::current())
                .unwrap();
            let pinned = LaunchDisks::pin_for_app_template_restore(
                &fx.spec,
                &fx.layout,
                &fx.bases_dir,
                &fx.template_root,
                &fx.gen_dir,
            )
            .expect("pin valid fixture");
            fs::set_permissions(fx.gen_dir.join(filename), fs::Permissions::from_mode(0o644))
                .unwrap();
            assert!(
                pinned.bind(&fx.layout, std::process::id()).is_err(),
                "bind must reject 0644 on {filename}"
            );
            fx.layout.sockets().remove();
        }

        // File replaced with a new inode after pin (even keeping 0400 and identical bytes).
        for filename in [TEMPLATE_ROOT_QCOW2_FILE, STATE_FILENAME, MEMORY_FILENAME] {
            let fx = AppTemplateFixture::new(false);
            PidFileWriter::at(&fx.layout.pid_file_path())
                .unwrap()
                .write_shim(&ShimPidRecord::current())
                .unwrap();
            let pinned = LaunchDisks::pin_for_app_template_restore(
                &fx.spec,
                &fx.layout,
                &fx.bases_dir,
                &fx.template_root,
                &fx.gen_dir,
            )
            .expect("pin valid fixture");
            let target = fx.gen_dir.join(filename);
            let bytes = fs::read(&target).unwrap();
            let replacement = fx.gen_dir.join(format!("{filename}.new"));
            fs::write(&replacement, &bytes).unwrap();
            fs::set_permissions(&replacement, fs::Permissions::from_mode(0o400)).unwrap();
            fs::rename(&replacement, &target).unwrap();
            assert!(
                pinned.bind(&fx.layout, std::process::id()).is_err(),
                "bind must reject replaced inode on {filename}"
            );
            fx.layout.sockets().remove();
        }

        // File modified in place (same inode, changed length/mtime) after pin.
        for filename in [TEMPLATE_ROOT_QCOW2_FILE, STATE_FILENAME, MEMORY_FILENAME] {
            let fx = AppTemplateFixture::new(false);
            PidFileWriter::at(&fx.layout.pid_file_path())
                .unwrap()
                .write_shim(&ShimPidRecord::current())
                .unwrap();
            let pinned = LaunchDisks::pin_for_app_template_restore(
                &fx.spec,
                &fx.layout,
                &fx.bases_dir,
                &fx.template_root,
                &fx.gen_dir,
            )
            .expect("pin valid fixture");
            let target = fx.gen_dir.join(filename);
            let ino_before = fs::metadata(&target).unwrap().ino();
            fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
            {
                let mut file = fs::OpenOptions::new().append(true).open(&target).unwrap();
                std::io::Write::write_all(&mut file, b"x").unwrap();
            }
            fs::set_permissions(&target, fs::Permissions::from_mode(0o400)).unwrap();
            assert_eq!(fs::metadata(&target).unwrap().ino(), ino_before);
            assert!(
                pinned.bind(&fx.layout, std::process::id()).is_err(),
                "bind must reject in-place length/content change on {filename}"
            );
            fx.layout.sockets().remove();
        }

        // gen_dir replaced with a new directory inode after pin.
        {
            let fx = AppTemplateFixture::new(false);
            PidFileWriter::at(&fx.layout.pid_file_path())
                .unwrap()
                .write_shim(&ShimPidRecord::current())
                .unwrap();
            let pinned = LaunchDisks::pin_for_app_template_restore(
                &fx.spec,
                &fx.layout,
                &fx.bases_dir,
                &fx.template_root,
                &fx.gen_dir,
            )
            .expect("pin valid fixture");
            let backup_gen = fx.roots_dir.join("backup-gen");
            fs::rename(&fx.gen_dir, &backup_gen).unwrap();
            fs::create_dir(&fx.gen_dir).unwrap();
            fs::set_permissions(&fx.gen_dir, fs::Permissions::from_mode(0o700)).unwrap();
            for filename in [TEMPLATE_ROOT_QCOW2_FILE, STATE_FILENAME, MEMORY_FILENAME] {
                fs::rename(backup_gen.join(filename), fx.gen_dir.join(filename)).unwrap();
            }
            assert!(
                pinned.bind(&fx.layout, std::process::id()).is_err(),
                "bind must reject replaced gen_dir inode"
            );
            fx.layout.sockets().remove();
        }
    }
}
