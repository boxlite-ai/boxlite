//! Runtime-owned disk generations and the blocking pause transaction.
use super::archive::{
    FullCheckpointManifest, GUEST_ROOTFS_FILENAME, MAX_MANIFEST_BYTES, VMSTATE_FILENAME,
    sha256_file, sparse_sha256_file,
};
use crate::disk::qcow2;
use crate::runtime::layout::{BoxFilesystemLayout, ImageFilesystemLayout, dirs};
use crate::util::{PidFileReader, PidRecord};
use crate::vmm::{DiskFormat, InstanceSpec};
use boxlite_shared::errors::{BoxliteError, BoxliteResult};
use std::fs::File;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

fn invalid() -> BoxliteError {
    BoxliteError::InvalidState("unverified VM checkpoint generation".into())
}

fn regular(path: &Path) -> BoxliteResult<File> {
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(invalid());
    }
    Ok(file)
}

fn directory(path: &Path) -> BoxliteResult<()> {
    if !path.symlink_metadata()?.is_dir() {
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

/// Only an originating launch can supply this evidence. Reattach does not
/// manufacture it from placeholder disks, a PID, or a newer guest image.
pub(crate) struct LaunchDisks {
    pub(crate) run: Token,
    vda: File,
    bases: Vec<(PathBuf, File)>,
    vdb: File,
    guest: PathBuf,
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
        if paths.box_tmp_dir != layout.tmp_dir()
            || paths.vmm_socket_path != layout.sockets().vmm_sock()
            || vda.block_id != "vda"
            || vda.read_only
            || vda.format != DiskFormat::Qcow2
            || vda.disk_path != layout.disk_path()
            || vdb.block_id != "vdb"
            || !vdb.read_only
            || vdb.format != DiskFormat::Raw
            || spec.checkpoint_restore.as_ref().is_some_and(|state| {
                state != &layout.checkpoint_dir().join(VMSTATE_FILENAME)
                    || vdb.disk_path != layout.checkpoint_dir().join(GUEST_ROOTFS_FILENAME)
            })
            || !matches!(&spec.guest_rootfs.strategy, crate::rootfs::guest::Strategy::Disk {disk_path, ..} if disk_path == &vdb.disk_path)
        {
            return Err(invalid());
        }
        Self::open(layout, bases, &vdb.disk_path)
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
        let mut seen = std::collections::HashSet::from([identity(&vda)?]);
        if !seen.insert(identity(&vdb)?) {
            return Err(invalid());
        }
        let mut layers = Vec::new();
        let mut next = qcow2::read_backing_file_path(&layout.disk_path())?;
        while let Some(name) = next {
            let path = PathBuf::from(name);
            // Only runtime-managed immutable bases. In particular, another
            // box's snapshots can be rebased or removed by a force operation.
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
            run: fresh_token(),
            vda,
            bases: layers,
            vdb,
            guest: root.to_owned(),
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

    pub(crate) fn bind(
        self,
        layout: &BoxFilesystemLayout,
        pid: u32,
    ) -> BoxliteResult<RunningDisks> {
        let record = PidFileReader::at(layout.pid_file_path())
            .verified_shim()
            .ok_or_else(invalid)?
            .identity();
        box_paths(layout)?;
        if record.pid != pid
            || identity(&regular(&layout.disk_path())?)? != identity(&self.vda)?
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
        if record.start_time.is_none() {
            return Err(invalid());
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
    fn verify(&self, layout: &BoxFilesystemLayout, pid: u32) -> BoxliteResult<()> {
        box_paths(layout)?;
        if self.record.pid != pid
            || PidFileReader::at(layout.pid_file_path())
                .verified_shim()
                .map(|s| s.identity())
                != Some(self.record)
            || identity(&regular(&layout.disk_path())?)? != identity(&self.disks.vda)?
            || self.disks.immutable_stamps()? != self.disks.stamps
        {
            return Err(invalid());
        }
        Ok(())
    }
}

pub(crate) const READY: &str = "restore.ready";
pub(crate) const CLAIMED: &str = "restore.claimed";
pub(crate) type Token = [u8; 16];

pub(crate) fn fresh_token() -> Token {
    uuid::Uuid::new_v4().into_bytes()
}

/// Re-read the trusted import receipt, not an archive path supplied by a caller.
/// The lifecycle lock excludes snapshot, clone and other launch operations.
pub(crate) fn verify_restore(
    layout: &BoxFilesystemLayout,
    container: &str,
    engine: &str,
    platform: &str,
) -> BoxliteResult<VerifiedRestore> {
    let dir = layout.checkpoint_dir();
    box_paths(layout)?;
    directory(&dir)?;
    let proof = VerifiedRestore::pin(layout)?;
    let mut raw = Vec::new();
    regular(&dir.join(READY))?
        .take((MAX_MANIFEST_BYTES + 1) as u64)
        .read_to_end(&mut raw)?;
    if raw.len() > MAX_MANIFEST_BYTES {
        return Err(invalid());
    }
    let receipt = FullCheckpointManifest::from_json_slice(&raw).map_err(|_| invalid())?;
    let mem = &receipt.memory_checkpoint;
    let state = dir.join(VMSTATE_FILENAME);
    let root = dir.join(GUEST_ROOTFS_FILENAME);
    let disk = layout.disk_path();
    let len = regular(&state)?.metadata()?.len();
    regular(&root)?;
    regular(&disk)?;
    if receipt.format_version != FullCheckpointManifest::FORMAT_VERSION
        || mem.container_id != container
        || mem.engine != engine
        || mem.platform != platform
        || mem.memory_size_bytes != len
        || mem.vmstate_size_bytes != len
        || len == 0
        || qcow2::read_backing_file_path(&disk)?.is_some()
        || sha256_file(&disk)? != receipt.container_disk_checksum
        || sha256_file(&root)? != mem.guest_rootfs_checksum
        || sparse_sha256_file(&state)? != mem.vmstate_checksum
    {
        return Err(invalid());
    }
    proof.check()?;
    Ok(proof)
}

mod restore;
pub(crate) use restore::{RestoreOwner, VerifiedRestore};

/// A stale whole-row database write cannot resurrect a consumed receipt.
#[cfg(test)]
pub(crate) fn claim_restore(layout: &BoxFilesystemLayout) -> BoxliteResult<()> {
    let dir = layout.checkpoint_dir();
    if dir.join(CLAIMED).try_exists()? {
        return Err(invalid());
    }
    std::fs::rename(dir.join(READY), dir.join(CLAIMED))?;
    File::open(dir)?.sync_all()?;
    Ok(())
}
