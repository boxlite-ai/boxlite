//! Runtime-owned disk generations for checkpoint restore and capture.

use super::archive::GUEST_ROOTFS_FILENAME;
use crate::disk::qcow2;
use crate::runtime::layout::{BoxFilesystemLayout, ImageFilesystemLayout, dirs};
use crate::util::{PidFileReader, PidRecord};
use crate::vmm::{CheckpointFiles, DiskFormat, InstanceSpec};
use boxlite_shared::errors::{BoxliteError, BoxliteResult};
use std::collections::HashSet;
use std::fs::File;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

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
    vdb: File,
    guest: PathBuf,
    checkpoint: Option<(CheckpointFiles, File, File)>,
    stamps: Vec<(u64, SystemTime)>,
}

impl LaunchDisks {
    pub(crate) fn pin(
        spec: &InstanceSpec,
        layout: &BoxFilesystemLayout,
        bases: &Path,
    ) -> BoxliteResult<Self> {
        let [vda, vdb] = spec.block_devices.devices() else {
            return Err(invalid());
        };
        let paths = crate::vmm::checkpoint::resolve_vmm_paths(spec)?;
        let expected_checkpoint = CheckpointFiles::in_dir(layout.checkpoint_dir());
        if paths.box_tmp_dir != layout.tmp_dir()
            || paths.vmm_socket_path != layout.sockets().vmm_sock()
            || vda.block_id != "vda"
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
                &spec.guest_rootfs.strategy,
                crate::rootfs::guest::Strategy::Disk { disk_path, .. } if disk_path == &vdb.disk_path
            )
        {
            return Err(invalid());
        }
        let mut disks = Self::open(layout, bases, &vdb.disk_path)?;
        if let Some(files) = spec.checkpoint_restore.as_ref() {
            directory(&layout.checkpoint_dir())?;
            let state_file = regular(&files.state_path)?;
            let memory_file = regular(&files.memory_path)?;
            let mut seen = HashSet::from([identity(&disks.vda)?, identity(&disks.vdb)?]);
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

    pub(super) fn open(
        layout: &BoxFilesystemLayout,
        bases: &Path,
        root: &Path,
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
        if root == layout.checkpoint_dir().join(GUEST_ROOTFS_FILENAME) {
            directory(&layout.checkpoint_dir())?;
        } else if !managed(root, bases)? {
            return Err(invalid());
        }
        let vdb = regular(root)?;
        let vda = regular(&layout.disk_path())?;
        let mut seen = HashSet::from([identity(&vda)?]);
        if !seen.insert(identity(&vdb)?) {
            return Err(invalid());
        }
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
            vdb,
            guest: root.to_owned(),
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
            .chain([&self.vdb])
            .map(|f| {
                let m = f.metadata()?;
                Ok((m.len(), m.modified()?))
            })
            .collect()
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
            .chain([(&self.guest, &self.vdb)])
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

#[allow(
    dead_code,
    reason = "verified on restore commit and checkpoint capture"
)]
impl RunningDisks {
    pub(crate) fn verify(&self, layout: &BoxFilesystemLayout) -> BoxliteResult<()> {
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
}
