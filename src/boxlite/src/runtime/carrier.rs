//! Warm VM carrier metadata, atomic `.claimed_by` marking, and stop-time archival.

use crate::runtime::id::{BoxID, BoxIDMint};
use crate::runtime::layout::BoxFilesystemLayout;
use boxlite_shared::errors::{BoxliteError, BoxliteResult};
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

pub(crate) const CLAIMED_BY_FILE: &str = ".claimed_by";
pub(crate) const CLAIMED_BY_TMP_FILE: &str = ".claimed_by.tmp";

/// Mint a warm VM carrier ID (`wm_` + 12-char Base62, 15 ASCII bytes).
#[allow(dead_code, reason = "used by M3 warm pool")]
pub(crate) fn mint_warm_vm_id() -> BoxID {
    BoxID::parse(&format!("wm_{}", BoxIDMint::mint()))
        .expect("wm_ prefix + Base62 is always a valid BoxID")
}

/// Active warm VM carrier directory owned by a live box after claim handoff.
#[derive(Clone, Debug)]
pub(crate) struct VmCarrier {
    vm_id: BoxID,
    layout: BoxFilesystemLayout,
    claimed_by: Option<BoxID>,
}

impl VmCarrier {
    pub(crate) fn new(vm_id: BoxID, layout: BoxFilesystemLayout) -> Self {
        Self {
            vm_id,
            layout,
            claimed_by: None,
        }
    }

    pub(crate) fn vm_id(&self) -> &BoxID {
        &self.vm_id
    }

    pub(crate) fn layout(&self) -> &BoxFilesystemLayout {
        &self.layout
    }

    #[allow(dead_code, reason = "used by M3 warm pool")]
    pub(crate) fn claimed_by(&self) -> Option<&BoxID> {
        self.claimed_by.as_ref()
    }

    #[allow(dead_code, reason = "used by M3 warm pool")]
    pub(crate) fn claimed_by_path(&self) -> PathBuf {
        self.layout.root().join(CLAIMED_BY_FILE)
    }

    #[allow(dead_code, reason = "used by M3 warm pool")]
    pub(crate) fn read_claimed_by(carrier_root: &Path) -> BoxliteResult<Option<BoxID>> {
        read_claimed_by(carrier_root)
    }

    /// Atomically bind this carrier to `box_id` via `.claimed_by` (`0o600`).
    #[allow(dead_code, reason = "used by M3 warm pool")]
    pub(crate) fn mark_claimed(&mut self, box_id: &BoxID) -> BoxliteResult<()> {
        let claimed_path = self.claimed_by_path();
        if self.claimed_by.is_some() || fs::symlink_metadata(&claimed_path).is_ok() {
            return Err(BoxliteError::InvalidState(format!(
                "warm VM carrier {} is already claimed",
                self.vm_id
            )));
        }

        let tmp_path = self.layout.root().join(CLAIMED_BY_TMP_FILE);
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp_path)
            .map_err(|e| storage_err("create", &tmp_path, e))?;

        // Only unlink `tmp_path` after this call has exclusively created it.
        let write_res = (|| -> std::io::Result<()> {
            f.write_all(box_id.as_str().as_bytes())?;
            f.sync_all()
        })();
        drop(f);
        if let Err(e) = write_res {
            let _ = fs::remove_file(&tmp_path);
            return Err(storage_err("write", &tmp_path, e));
        }

        // Atomic publish without overwriting an existing `.claimed_by`.
        let link_res = fs::hard_link(&tmp_path, &claimed_path);
        let _ = fs::remove_file(&tmp_path);
        if let Err(e) = link_res {
            if e.kind() == ErrorKind::AlreadyExists {
                return Err(BoxliteError::InvalidState(format!(
                    "warm VM carrier {} is already claimed",
                    self.vm_id
                )));
            }
            return Err(storage_err("publish", &claimed_path, e));
        }
        sync_dir(self.layout.root())?;

        let verified = fs::read_to_string(&claimed_path)
            .map_err(|e| storage_err("verify", &claimed_path, e))?;
        if verified.trim() != box_id.as_str() {
            return Err(BoxliteError::Storage(format!(
                "carrier {} claim mismatch: expected {}, found {}",
                self.vm_id,
                box_id.as_str(),
                verified.trim()
            )));
        }

        self.claimed_by = Some(box_id.clone());
        Ok(())
    }

    /// Archive carrier artifacts into `box_layout` and remove the carrier directory.
    pub(crate) fn archive_to_box(
        &self,
        box_layout: &BoxFilesystemLayout,
        container_id: &str,
        preserve_payload: bool,
    ) -> BoxliteResult<()> {
        archive_carrier_dir(
            &self.layout,
            box_layout,
            Some(container_id),
            preserve_payload,
        )
    }

    /// Remove the carrier directory and its `/tmp/bl-{uid}/{vm_id}` socket symlink.
    pub(crate) fn cleanup_only(&self) -> BoxliteResult<()> {
        self.layout.cleanup()
    }
}

/// Read and validate `.claimed_by` under `carrier_root`.
pub(crate) fn read_claimed_by(carrier_root: &Path) -> BoxliteResult<Option<BoxID>> {
    let path = carrier_root.join(CLAIMED_BY_FILE);
    let raw = match fs::read_to_string(&path) {
        Ok(content) => content,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(storage_err("read", &path, e)),
    };
    let trimmed = raw.trim();
    BoxID::parse(trimmed).map(Some).ok_or_else(|| {
        BoxliteError::Storage(format!("{} has invalid box_id {trimmed:?}", path.display()))
    })
}

/// Archive a stopped carrier directory into `box_layout`, then clean up the carrier.
pub(crate) fn archive_carrier_dir(
    carrier: &BoxFilesystemLayout,
    target: &BoxFilesystemLayout,
    container_id: Option<&str>,
    preserve_payload: bool,
) -> BoxliteResult<()> {
    if let Some(cid) = container_id {
        let (src, dst) = (
            carrier.container_exit_file(cid),
            target.container_exit_file(cid),
        );
        if src.exists() && fs::symlink_metadata(&dst).is_err() {
            if let Some(p) = dst.parent()
                && let Err(e) = fs::create_dir_all(p)
            {
                tracing::warn!(dst = %dst.display(), error = %e, "failed to create exit.json dir");
            } else {
                move_file_best_effort(&src, &dst);
            }
        }
    }

    if preserve_payload {
        let (disks_dir, logs_dir) = (target.disks_dir(), target.logs_dir());
        fs::create_dir_all(&disks_dir)
            .map_err(|e| storage_err("create disks dir", &disks_dir, e))?;
        fs::create_dir_all(&logs_dir).map_err(|e| storage_err("create logs dir", &logs_dir, e))?;

        let (src_disk, dst_disk) = (carrier.disk_path(), target.disk_path());
        if src_disk.exists() {
            if fs::symlink_metadata(&dst_disk).is_ok() {
                tracing::warn!(dst = %dst_disk.display(), "target disk exists; skipping overwrite");
            } else {
                fs::rename(&src_disk, &dst_disk)
                    .map_err(|e| storage_err("archive disk", &dst_disk, e))?;
                sync_dir(&disks_dir)?;
            }
        }

        if let Ok(entries) = fs::read_dir(carrier.logs_dir()) {
            for entry in entries.flatten() {
                move_file_best_effort(&entry.path(), &logs_dir.join(entry.file_name()));
            }
        }

        move_file_best_effort(&carrier.exit_file_path(), &target.exit_file_path());
        move_file_best_effort(&carrier.stderr_file_path(), &target.stderr_file_path());
        sync_dir(&logs_dir)?;
        sync_dir(target.root())?;
    }

    carrier.cleanup()
}

fn move_file_best_effort(src: &Path, dst: &Path) {
    if !src.exists() || fs::symlink_metadata(dst).is_ok() {
        return;
    }
    if let Err(e) = fs::rename(src, dst) {
        tracing::warn!(src = %src.display(), dst = %dst.display(), error = %e, "failed to move carrier file");
    }
}

fn sync_dir(dir: &Path) -> BoxliteResult<()> {
    File::open(dir)
        .and_then(|f| f.sync_all())
        .map_err(|e| storage_err("sync dir", dir, e))
}

fn storage_err(op: &str, path: &Path, err: std::io::Error) -> BoxliteError {
    BoxliteError::Storage(format!("failed to {op} {}: {err}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::layout::{FilesystemLayout, FsLayoutConfig};
    use std::os::unix::fs::PermissionsExt;

    fn setup_layouts() -> (
        tempfile::TempDir,
        FilesystemLayout,
        BoxID,
        BoxFilesystemLayout,
        BoxFilesystemLayout,
    ) {
        let tmp = tempfile::TempDir::new().unwrap();
        let fs_layout = FilesystemLayout::new(
            tmp.path().to_path_buf(),
            FsLayoutConfig::without_bind_mount(),
        );
        fs_layout.prepare().unwrap();
        fs_layout.ensure_warm_vms_dir().unwrap();

        let vm_id = mint_warm_vm_id();
        let carrier_layout = fs_layout.warm_vm_layout(vm_id.as_str());
        carrier_layout.prepare().unwrap();

        let box_id = BoxIDMint::mint();
        let box_layout = fs_layout.box_layout(box_id.as_str(), false).unwrap();

        (tmp, fs_layout, vm_id, carrier_layout, box_layout)
    }

    #[test]
    fn test_mint_warm_vm_id_format_and_sun_path_budget() {
        let vm_id = mint_warm_vm_id();
        assert!(vm_id.starts_with("wm_"));
        assert_eq!(vm_id.as_str().len(), 15);
        assert_eq!(BoxID::parse(vm_id.as_str()), Some(vm_id.clone()));

        let tmp = tempfile::TempDir::new().unwrap();
        let fs_layout = FilesystemLayout::new(
            tmp.path().to_path_buf(),
            FsLayoutConfig::without_bind_mount(),
        );
        let carrier_layout = fs_layout.warm_vm_layout(vm_id.as_str());
        let net_sock = carrier_layout.net_backend_socket_path();
        assert!(
            net_sock.as_os_str().len() + "-krun.sock".len() < 104,
            "warm VM socket path must stay well below MAX_SUN_PATH: {}",
            net_sock.display()
        );
    }

    #[test]
    fn test_mark_claimed_atomic_permissions_and_duplicate_rejection() {
        let (_tmp, _fs, vm_id, carrier_layout, _box_layout) = setup_layouts();
        let mut carrier = VmCarrier::new(vm_id, carrier_layout);
        let box_id = BoxIDMint::mint();

        assert_eq!(read_claimed_by(carrier.layout().root()).unwrap(), None);

        carrier.mark_claimed(&box_id).unwrap();
        assert_eq!(carrier.claimed_by(), Some(&box_id));
        assert_eq!(
            VmCarrier::read_claimed_by(carrier.layout().root()).unwrap(),
            Some(box_id.clone())
        );

        let meta = fs::metadata(carrier.claimed_by_path()).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        assert!(!carrier.layout().root().join(CLAIMED_BY_TMP_FILE).exists());

        // Second claim on the same instance is rejected.
        let other_box = BoxIDMint::mint();
        assert!(carrier.mark_claimed(&other_box).is_err());

        // Concurrent/fresh handle observing existing .claimed_by is also rejected.
        let mut fresh_handle = VmCarrier::new(carrier.vm_id().clone(), carrier.layout().clone());
        assert!(fresh_handle.mark_claimed(&other_box).is_err());
        assert_eq!(
            fs::read_to_string(carrier.claimed_by_path())
                .unwrap()
                .trim(),
            box_id.as_str()
        );

        carrier.cleanup_only().unwrap();
    }

    #[test]
    fn test_read_claimed_by_rejects_empty_and_corrupt_markers() {
        let (_tmp, _fs, _vm_id, carrier_layout, _box_layout) = setup_layouts();
        let claimed = carrier_layout.root().join(CLAIMED_BY_FILE);

        // Empty file.
        fs::write(&claimed, "   \n").unwrap();
        assert!(read_claimed_by(carrier_layout.root()).is_err());

        // Invalid UTF-8 bytes.
        fs::write(&claimed, [0xff, 0xfe, 0x00]).unwrap();
        assert!(read_claimed_by(carrier_layout.root()).is_err());

        // Invalid BoxID characters (path traversal).
        fs::write(&claimed, "../escape").unwrap();
        assert!(read_claimed_by(carrier_layout.root()).is_err());

        carrier_layout.cleanup().unwrap();
    }

    #[test]
    fn test_archive_to_box_moves_payload_and_cleans_carrier() {
        let (_tmp, _fs, vm_id, carrier_layout, box_layout) = setup_layouts();
        let binding_dir = carrier_layout.sockets().binding_dir();
        assert!(fs::symlink_metadata(&binding_dir).is_ok());

        let cid = "ctr-archive-1";
        let src_exit_json = carrier_layout.container_exit_file(cid);
        fs::create_dir_all(src_exit_json.parent().unwrap()).unwrap();
        fs::write(&src_exit_json, r#"{"exit_code":0}"#).unwrap();

        fs::write(carrier_layout.disk_path(), b"qcow2-payload").unwrap();
        fs::write(carrier_layout.logs_dir().join("console.log"), b"boot ok\n").unwrap();
        fs::write(
            carrier_layout.logs_dir().join("boxlite-shim.log"),
            b"shim\n",
        )
        .unwrap();
        fs::write(carrier_layout.exit_file_path(), b"0\n").unwrap();
        fs::write(carrier_layout.stderr_file_path(), b"stderr line\n").unwrap();

        let carrier = VmCarrier::new(vm_id, carrier_layout.clone());
        carrier.archive_to_box(&box_layout, cid, true).unwrap();

        assert_eq!(
            fs::read_to_string(box_layout.container_exit_file(cid)).unwrap(),
            r#"{"exit_code":0}"#
        );
        assert_eq!(fs::read(box_layout.disk_path()).unwrap(), b"qcow2-payload");
        assert_eq!(
            fs::read(box_layout.logs_dir().join("console.log")).unwrap(),
            b"boot ok\n"
        );
        assert_eq!(
            fs::read(box_layout.logs_dir().join("boxlite-shim.log")).unwrap(),
            b"shim\n"
        );
        assert_eq!(fs::read(box_layout.exit_file_path()).unwrap(), b"0\n");
        assert_eq!(
            fs::read(box_layout.stderr_file_path()).unwrap(),
            b"stderr line\n"
        );

        assert!(!carrier_layout.root().exists());
        assert!(fs::symlink_metadata(&binding_dir).is_err());
    }

    #[test]
    fn test_archive_to_box_never_overwrites_existing_target_disk() {
        let (_tmp, _fs, vm_id, carrier_layout, box_layout) = setup_layouts();
        fs::create_dir_all(box_layout.disks_dir()).unwrap();
        fs::write(box_layout.disk_path(), b"existing-box-disk").unwrap();
        fs::write(carrier_layout.disk_path(), b"carrier-disk").unwrap();
        fs::write(
            carrier_layout.logs_dir().join("console.log"),
            b"from-carrier",
        )
        .unwrap();

        let carrier = VmCarrier::new(vm_id, carrier_layout.clone());
        carrier
            .archive_to_box(&box_layout, "ctr-no-overwrite", true)
            .unwrap();

        assert_eq!(
            fs::read(box_layout.disk_path()).unwrap(),
            b"existing-box-disk"
        );
        assert_eq!(
            fs::read(box_layout.logs_dir().join("console.log")).unwrap(),
            b"from-carrier"
        );
        assert!(!carrier_layout.root().exists());
    }

    #[test]
    fn test_archive_to_box_skip_payload_when_not_preserved() {
        let (_tmp, _fs, vm_id, carrier_layout, box_layout) = setup_layouts();
        let binding_dir = carrier_layout.sockets().binding_dir();
        let cid = "ctr-ephemeral";

        let src_exit_json = carrier_layout.container_exit_file(cid);
        fs::create_dir_all(src_exit_json.parent().unwrap()).unwrap();
        fs::write(&src_exit_json, r#"{"exit_code":42}"#).unwrap();
        fs::write(carrier_layout.disk_path(), b"ephemeral-disk").unwrap();
        fs::write(
            carrier_layout.logs_dir().join("console.log"),
            b"ephemeral-log",
        )
        .unwrap();

        let carrier = VmCarrier::new(vm_id, carrier_layout.clone());
        carrier.archive_to_box(&box_layout, cid, false).unwrap();

        // exit.json is still migrated for exit_code recording, while disk and logs are skipped.
        assert_eq!(
            fs::read_to_string(box_layout.container_exit_file(cid)).unwrap(),
            r#"{"exit_code":42}"#
        );
        assert!(!box_layout.disk_path().exists());
        assert!(!box_layout.logs_dir().join("console.log").exists());
        assert!(!carrier_layout.root().exists());
        assert!(fs::symlink_metadata(&binding_dir).is_err());
    }

    #[test]
    fn test_mark_claimed_concurrent_race_and_tmp_isolation() {
        use std::sync::{Arc, Barrier};

        // Pre-existing `.claimed_by.tmp` owned by another writer must not be deleted on EEXIST.
        let (_tmp, _fs, vm_id, carrier_layout, _box_layout) = setup_layouts();
        let tmp_marker = carrier_layout.root().join(CLAIMED_BY_TMP_FILE);
        fs::write(&tmp_marker, b"in-flight-owner").unwrap();
        let mut blocked = VmCarrier::new(vm_id.clone(), carrier_layout.clone());
        assert!(blocked.mark_claimed(&BoxIDMint::mint()).is_err());
        assert_eq!(fs::read(&tmp_marker).unwrap(), b"in-flight-owner");
        fs::remove_file(&tmp_marker).unwrap();

        // Two threads racing to claim the same carrier: exactly one wins via `hard_link`.
        let box_a = BoxIDMint::mint();
        let box_b = BoxIDMint::mint();
        let barrier = Arc::new(Barrier::new(2));
        let (res_a, res_b) = std::thread::scope(|s| {
            let b1 = Arc::clone(&barrier);
            let mut c1 = VmCarrier::new(vm_id.clone(), carrier_layout.clone());
            let id_a = box_a.clone();
            let t1 = s.spawn(move || {
                b1.wait();
                c1.mark_claimed(&id_a)
            });

            let b2 = Arc::clone(&barrier);
            let mut c2 = VmCarrier::new(vm_id.clone(), carrier_layout.clone());
            let id_b = box_b.clone();
            let t2 = s.spawn(move || {
                b2.wait();
                c2.mark_claimed(&id_b)
            });

            (t1.join().unwrap(), t2.join().unwrap())
        });

        assert_ne!(
            res_a.is_ok(),
            res_b.is_ok(),
            "exactly one concurrent claimant must succeed: res_a={res_a:?}, res_b={res_b:?}"
        );
        let expected_winner = if res_a.is_ok() { &box_a } else { &box_b };
        assert_eq!(
            read_claimed_by(carrier_layout.root()).unwrap().as_ref(),
            Some(expected_winner)
        );
        assert!(!tmp_marker.exists());
        carrier_layout.cleanup().unwrap();
    }
}
