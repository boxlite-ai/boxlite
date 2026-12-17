use super::*;
use crate::runtime::layout::{BoxFilesystemLayout, FsLayoutConfig, dirs};
use crate::vmm::VmmKind;
use crate::vmm::vmm_socket::ControlError;
use std::fs::{self, File};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;

#[test]
fn vmm_kind_memory_checkpoint_fail_closed_and_engine_id() {
    for (kind, name) in [
        (VmmKind::Libkrun, "libkrun"),
        (VmmKind::Firecracker, "firecracker"),
        (VmmKind::Native, "native"),
    ] {
        assert_eq!(kind.as_checkpoint_engine_id(), name);
        assert_eq!(kind.memory_checkpoint_platform(), None);
        for action in ["export", "restore"] {
            for nested in [false, true] {
                assert!(matches!(
                    kind.validate_memory_checkpoint(action, nested),
                    Err(BoxliteError::Unsupported(_))
                ));
            }
        }
    }
}

#[test]
fn runtime_paths_and_restore_default() {
    let mut value: serde_json::Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/fixtures/outbound/bootstrap-v1.json"
    )))
    .unwrap();
    value.as_object_mut().unwrap().remove("checkpoint_restore");
    let mut spec: InstanceSpec = serde_json::from_value(value).unwrap();
    assert_eq!(spec.checkpoint_restore, None);
    let home = PathBuf::from("/tmp/boxlite/boxes").join(&spec.box_id);
    spec.exit_file = home.join("exit");
    let layout =
        BoxFilesystemLayout::new(home.clone(), FsLayoutConfig::without_bind_mount(), false);
    let paths = resolve_vmm_paths(&spec).unwrap();
    assert_eq!(paths.vmm_socket_path, layout.sockets().vmm_sock());
    assert_eq!(paths.box_tmp_dir, layout.tmp_dir());
    assert_eq!(VMSTATE_CAPTURE_FILENAME, "vmstate.krun");
    assert_eq!(
        vmstate_capture_path(&paths.box_tmp_dir),
        layout.tmp_dir().join("vmstate.krun")
    );
    assert_eq!(dirs::CHECKPOINT_DIR, "checkpoint");
    assert_eq!(layout.checkpoint_dir(), home.join("checkpoint"));
    assert_eq!(
        BoxFilesystemLayout::checkpoint_dir_for(&home),
        home.join("checkpoint")
    );
    spec.exit_file = PathBuf::new();
    assert!(matches!(
        resolve_vmm_paths(&spec),
        Err(BoxliteError::Engine(_))
    ));
}

fn private(path: &Path) {
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn capture_vmstate_atomic_publish_and_overwrite() {
    let tmp = tempfile::tempdir().unwrap();
    private(tmp.path());
    let slot = vmstate_capture_path(tmp.path());
    let temp = tmp.path().join(".vmstate.krun.tmp");

    for cycle in 1..=2 {
        capture_vmstate(tmp.path(), |path| {
            assert_eq!(path, temp);
            File::create_new(path)
                .unwrap()
                .write_all(format!("state-{cycle}").as_bytes())
                .unwrap();
            Ok(())
        })
        .unwrap();
        assert_eq!(
            fs::read(&slot).unwrap(),
            format!("state-{cycle}").as_bytes()
        );
        assert!(!temp.exists());
    }
}

#[test]
fn capture_vmstate_cleans_stale_temp_file() {
    let tmp = tempfile::tempdir().unwrap();
    private(tmp.path());
    let slot = vmstate_capture_path(tmp.path());
    let temp = tmp.path().join(".vmstate.krun.tmp");
    fs::write(&temp, b"stale-temp").unwrap();

    capture_vmstate(tmp.path(), |path| {
        // create_new succeeds only if the stale temp file was cleared beforehand.
        File::create_new(path)
            .unwrap()
            .write_all(b"fresh-state")
            .unwrap();
        Ok(())
    })
    .unwrap();

    assert_eq!(fs::read(&slot).unwrap(), b"fresh-state");
    assert!(!temp.exists());
}

#[test]
fn capture_vmstate_rejects_unsafe_tmp_dir() {
    for mode in [0o775, 0o702, 0o777] {
        let tmp = tempfile::tempdir().unwrap();
        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(mode)).unwrap();
        let mut called = false;
        let err = capture_vmstate(tmp.path(), |_| {
            called = true;
            Ok(())
        })
        .unwrap_err();
        assert!(
            matches!(err, ControlError::Failed(_)),
            "mode {mode:#o}: {err:?}"
        );
        assert!(!called, "writer must not run for unsafe mode {mode:#o}");
    }

    let parent = tempfile::tempdir().unwrap();
    let real_dir = parent.path().join("real");
    fs::create_dir(&real_dir).unwrap();
    private(&real_dir);
    let link_dir = parent.path().join("link");
    std::os::unix::fs::symlink(&real_dir, &link_dir).unwrap();

    let mut called = false;
    let err = capture_vmstate(&link_dir, |_| {
        called = true;
        Ok(())
    })
    .unwrap_err();
    assert!(
        matches!(err, ControlError::Failed(_)),
        "symlink tmp_dir: {err:?}"
    );
    assert!(!called, "writer must not run for symlink tmp_dir");
}

#[test]
fn capture_vmstate_rejects_symlink_slot_or_temp_file() {
    let tmp = tempfile::tempdir().unwrap();
    private(tmp.path());
    let outside = tmp.path().join("outside");
    let slot = vmstate_capture_path(tmp.path());
    let temp = tmp.path().join(".vmstate.krun.tmp");

    for path in [&slot, &temp] {
        std::os::unix::fs::symlink(&outside, path).unwrap();
        let mut called = false;
        let err = capture_vmstate(tmp.path(), |p| {
            called = true;
            fs::write(p, b"should-not-write").unwrap();
            Ok(())
        })
        .unwrap_err();
        assert!(matches!(err, ControlError::InvalidInput(_)), "{err:?}");
        assert!(!called);
        assert!(!outside.exists());
        fs::remove_file(path).unwrap();
    }
}

#[test]
fn capture_vmstate_writer_error_cleans_temp_and_preserves_existing_slot() {
    let tmp = tempfile::tempdir().unwrap();
    private(tmp.path());
    let slot = vmstate_capture_path(tmp.path());
    let temp = tmp.path().join(".vmstate.krun.tmp");

    capture_vmstate(tmp.path(), |path| {
        fs::write(path, b"good-state").unwrap();
        Ok(())
    })
    .unwrap();

    let err = capture_vmstate(tmp.path(), |path| {
        fs::write(path, b"partial-failed").unwrap();
        Err(ControlError::Failed("disk full".into()))
    })
    .unwrap_err();
    assert!(matches!(err, ControlError::Failed(ref msg) if msg == "disk full"));
    assert!(!temp.exists());
    assert_eq!(fs::read(&slot).unwrap(), b"good-state");

    let err = capture_vmstate(tmp.path(), |path| {
        fs::write(path, b"partial-shutdown").unwrap();
        Err(ControlError::ShimShutdown("save ambiguous".into()))
    })
    .unwrap_err();
    assert!(matches!(
        err,
        ControlError::ShimShutdown(ref msg) if msg == "save ambiguous"
    ));
    assert!(!temp.exists());
    assert_eq!(fs::read(&slot).unwrap(), b"good-state");
}

#[test]
fn capture_vmstate_rename_failure_cleans_temp_and_preserves_target() {
    let tmp = tempfile::tempdir().unwrap();
    private(tmp.path());
    let slot = vmstate_capture_path(tmp.path());
    let temp = tmp.path().join(".vmstate.krun.tmp");
    fs::create_dir(&slot).unwrap();

    let err = capture_vmstate(tmp.path(), |path| {
        File::create_new(path)
            .unwrap()
            .write_all(b"new-state")
            .unwrap();
        Ok(())
    })
    .unwrap_err();

    assert!(matches!(err, ControlError::Failed(_)), "{err:?}");
    assert!(!temp.exists());
    assert!(slot.is_dir());
}

#[test]
fn capture_vmstate_ignores_sigxfsz() {
    let tmp = tempfile::tempdir().unwrap();
    private(tmp.path());

    capture_vmstate(tmp.path(), |path| {
        fs::write(path, b"state").unwrap();
        Ok(())
    })
    .unwrap();

    let mut act: libc::sigaction = unsafe { std::mem::zeroed() };
    // SAFETY: querying SIGXFSZ with null new-action pointer is read-only.
    let rc = unsafe { libc::sigaction(libc::SIGXFSZ, std::ptr::null(), &mut act) };
    assert_eq!(rc, 0);
    assert_eq!(act.sa_sigaction, libc::SIG_IGN);
}
