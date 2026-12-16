//! Runtime-owned disk generations and the blocking pause transaction.
use super::archive::{
    FullCheckpointManifest, GUEST_ROOTFS_FILENAME, MAX_MANIFEST_BYTES, VMSTATE_FILENAME,
    sha256_file, sparse_sha256_file,
};
use crate::disk::{Qcow2Helper, constants::filenames::CONTAINER_DISK, qcow2};
use crate::runtime::layout::{BoxFilesystemLayout, ImageFilesystemLayout, dirs};
use crate::util::{PidFileReader, PidRecord};
use crate::vmm::checkpoint::vmstate_capture_path;
use crate::vmm::vmm_socket::{self, ControlOp, ControlReply, VmCommand, VmReply};
use crate::vmm::{DiskFormat, InstanceSpec};
use boxlite_shared::errors::{BoxliteError, BoxliteResult};
use std::fs::{self, File};
use std::io::{Read, Seek};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use tokio_util::sync::CancellationToken;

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

    pub(crate) fn capture(
        &self,
        layout: &BoxFilesystemLayout,
        pid: u32,
        staging: &Path,
        cancel: &CancellationToken,
    ) -> BoxliteResult<()> {
        let check = || {
            if cancel.is_cancelled() {
                return Err(BoxliteError::Stopped("checkpoint cancelled".into()));
            }
            self.verify(layout, pid)
        };
        check()?;
        let socket_path = layout.sockets().vmm_sock();
        let slot_path = vmstate_capture_path(&layout.tmp_dir());
        let mut guard = ResumeGuard {
            socket_path: socket_path.clone(),
            slot_path: slot_path.clone(),
            resumed: false,
        };
        pause(&socket_path, &mut guard)?;
        check()?;
        expect(&socket_path, VmCommand::Save, VmReply::Saved)?;
        check()?;
        let state = regular(&slot_path)?;
        let state_meta = state.metadata()?;
        // SAFETY: geteuid has no preconditions.
        if state_meta.uid() != unsafe { libc::geteuid() } || state_meta.len() == 0 {
            return Err(invalid());
        }
        let top = staging.join("top.qcow2");
        copy(&self.disks.vda, &top)?;
        copy(&self.disks.vdb, &staging.join(GUEST_ROOTFS_FILENAME))?;
        check()?;
        expect(&socket_path, VmCommand::Resume, VmReply::Resumed)?;
        guard.resumed = true;
        remove_slot_ignore_not_found(&slot_path)?;
        check()?;
        let vmstate = staging.join(VMSTATE_FILENAME);
        // Copy from the descriptor opened while paused so any later path change
        // cannot substitute a different generation.
        copy(&state, &vmstate)?;
        check()?;
        Qcow2Helper::flatten_pinned(&top, &self.disks.bases, &staging.join(CONTAINER_DISK))?;
        fs::remove_file(top)?;
        check()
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
    fs::rename(dir.join(READY), dir.join(CLAIMED))?;
    File::open(dir)?.sync_all()?;
    Ok(())
}

fn remove_slot_ignore_not_found(path: &Path) -> std::io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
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
        Err(error) => Err(BoxliteError::Engine(error.to_string())),
    }
}

fn pause(socket: &Path, guard: &mut ResumeGuard) -> BoxliteResult<()> {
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
            // Shim explicitly rejected Pause without entering the paused state.
            guard.resumed = true;
            Err(BoxliteError::Engine(error.to_string()))
        }
    }
}

fn expect(socket: &Path, command: VmCommand, expected: VmReply) -> BoxliteResult<()> {
    if send(socket, command)? != expected {
        return Err(invalid());
    }
    Ok(())
}

struct ResumeGuard {
    socket_path: PathBuf,
    slot_path: PathBuf,
    resumed: bool,
}

impl Drop for ResumeGuard {
    fn drop(&mut self) {
        if !self.resumed {
            if let Err(error) = send(&self.socket_path, VmCommand::Resume) {
                tracing::warn!(
                    %error,
                    "failed to best-effort resume VM after checkpoint interruption"
                );
            }
            if let Err(error) = remove_slot_ignore_not_found(&self.slot_path) {
                tracing::warn!(
                    %error,
                    path = %self.slot_path.display(),
                    "failed to clean up vmstate capture slot"
                );
            }
        }
    }
}
