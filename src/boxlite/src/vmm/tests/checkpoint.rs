use super::*;
use crate::runtime::layout::{BoxFilesystemLayout, FsLayoutConfig, dirs};
use crate::vmm::VmmKind;
use crate::vmm::vmm_socket::ControlError;
use std::fs::{self, File};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;

#[test]
fn vmm_kind_memory_checkpoint_gating_and_engine_id() {
    let native_enabled = cfg!(all(
        feature = "native",
        target_os = "linux",
        target_arch = "x86_64"
    ));
    for (kind, name) in [
        (VmmKind::Libkrun, "libkrun"),
        (VmmKind::Firecracker, "firecracker"),
        (VmmKind::Native, "native"),
    ] {
        assert_eq!(kind.as_checkpoint_engine_id(), name);
        let enabled = kind == VmmKind::Native && native_enabled;
        let expected_platform = enabled.then_some("linux-x86_64-kvm");
        assert_eq!(kind.memory_checkpoint_platform(), expected_platform);
        for action in ["export", "restore", "unknown"] {
            for nested in [false, true] {
                if enabled && action != "unknown" && !nested {
                    assert_eq!(
                        kind.validate_memory_checkpoint(action, nested).unwrap(),
                        "linux-x86_64-kvm"
                    );
                } else if enabled && action != "unknown" && nested {
                    assert!(
                        matches!(
                            kind.validate_memory_checkpoint(action, nested),
                            Err(BoxliteError::Unsupported(ref msg))
                                if msg.contains("nested virtualization")
                        ),
                        "expected nested virtualization rejection for {kind:?} action={action}"
                    );
                } else {
                    assert!(
                        matches!(
                            kind.validate_memory_checkpoint(action, nested),
                            Err(BoxliteError::Unsupported(ref msg))
                                if msg.contains(kind.as_checkpoint_engine_id())
                        ),
                        "expected Unsupported naming engine for {kind:?} action={action} nested={nested}"
                    );
                }
            }
        }
    }
}

#[test]
fn runtime_paths_and_restore_default() {
    let mut value = serde_json::to_value(crate::vmm::tests::instance_spec()).unwrap();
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
    assert_eq!(CHECKPOINT_CAPTURE_DIRNAME, "checkpoint");
    let capture_dir = checkpoint_capture_dir(&paths.box_tmp_dir);
    assert_eq!(capture_dir, layout.tmp_dir().join("checkpoint"));
    let capture_files = checkpoint_capture_files(&paths.box_tmp_dir);
    assert_eq!(capture_files.state_path, capture_dir.join(STATE_FILENAME));
    assert_eq!(capture_files.memory_path, capture_dir.join(MEMORY_FILENAME));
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
fn capture_checkpoint_atomic_publish_and_overwrite() {
    let tmp = tempfile::tempdir().unwrap();
    private(tmp.path());
    let slot_dir = checkpoint_capture_dir(tmp.path());
    let temp_dir = tmp.path().join(TEMP_CAPTURE_DIRNAME);
    let old_dir = tmp.path().join(OLD_CAPTURE_DIRNAME);

    for cycle in 1..=2 {
        capture_checkpoint(
            tmp.path(),
            |target| {
                assert_eq!(target.state_path, temp_dir.join(STATE_FILENAME));
                assert_eq!(target.memory_path, temp_dir.join(MEMORY_FILENAME));
                File::create_new(&target.state_path)
                    .unwrap()
                    .write_all(format!("state-{cycle}").as_bytes())
                    .unwrap();
                File::create_new(&target.memory_path)
                    .unwrap()
                    .write_all(format!("memory-{cycle}").as_bytes())
                    .unwrap();
                Ok(())
            },
            || false,
        )
        .unwrap();
        assert_eq!(
            fs::read(slot_dir.join(STATE_FILENAME)).unwrap(),
            format!("state-{cycle}").as_bytes()
        );
        assert_eq!(
            fs::read(slot_dir.join(MEMORY_FILENAME)).unwrap(),
            format!("memory-{cycle}").as_bytes()
        );
        assert!(!temp_dir.exists());
        assert!(!old_dir.exists());
    }
}

#[test]
fn capture_checkpoint_cleans_stale_temp_and_old_dirs() {
    let tmp = tempfile::tempdir().unwrap();
    private(tmp.path());
    let slot_dir = checkpoint_capture_dir(tmp.path());
    let temp_dir = tmp.path().join(TEMP_CAPTURE_DIRNAME);
    let old_dir = tmp.path().join(OLD_CAPTURE_DIRNAME);
    let outside = tmp.path().join("outside");
    fs::write(&outside, b"keep-me").unwrap();

    fs::create_dir_all(temp_dir.join("nested")).unwrap();
    fs::write(temp_dir.join(STATE_FILENAME), b"stale-state").unwrap();
    fs::write(temp_dir.join("nested/junk"), b"stale-junk").unwrap();
    std::os::unix::fs::symlink(&outside, temp_dir.join("link")).unwrap();
    fs::create_dir_all(&old_dir).unwrap();
    fs::write(old_dir.join(MEMORY_FILENAME), b"stale-old-memory").unwrap();

    capture_checkpoint(
        tmp.path(),
        |target| {
            // create_new succeeds only if stale temp directory was removed beforehand.
            File::create_new(&target.state_path)
                .unwrap()
                .write_all(b"fresh-state")
                .unwrap();
            File::create_new(&target.memory_path)
                .unwrap()
                .write_all(b"fresh-memory")
                .unwrap();
            Ok(())
        },
        || false,
    )
    .unwrap();

    assert_eq!(
        fs::read(slot_dir.join(STATE_FILENAME)).unwrap(),
        b"fresh-state"
    );
    assert_eq!(
        fs::read(slot_dir.join(MEMORY_FILENAME)).unwrap(),
        b"fresh-memory"
    );
    assert!(!temp_dir.exists());
    assert!(!old_dir.exists());
    assert_eq!(fs::read(&outside).unwrap(), b"keep-me");
}

#[test]
fn capture_checkpoint_rejects_unsafe_tmp_dir() {
    for mode in [0o775, 0o702, 0o777] {
        let tmp = tempfile::tempdir().unwrap();
        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(mode)).unwrap();
        let mut called = false;
        let err = capture_checkpoint(
            tmp.path(),
            |_| {
                called = true;
                Ok(())
            },
            || false,
        )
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
    let err = capture_checkpoint(
        &link_dir,
        |_| {
            called = true;
            Ok(())
        },
        || false,
    )
    .unwrap_err();
    assert!(
        matches!(err, ControlError::Failed(_)),
        "symlink tmp_dir: {err:?}"
    );
    assert!(!called, "writer must not run for symlink tmp_dir");
}

#[test]
fn capture_checkpoint_rejects_symlink_slot_temp_or_old_dir() {
    let tmp = tempfile::tempdir().unwrap();
    private(tmp.path());
    let outside = tmp.path().join("outside");
    let slot_dir = checkpoint_capture_dir(tmp.path());
    let temp_dir = tmp.path().join(TEMP_CAPTURE_DIRNAME);
    let old_dir = tmp.path().join(OLD_CAPTURE_DIRNAME);

    for path in [&slot_dir, &temp_dir, &old_dir] {
        std::os::unix::fs::symlink(&outside, path).unwrap();
        let mut called = false;
        let err = capture_checkpoint(
            tmp.path(),
            |target| {
                called = true;
                fs::write(&target.state_path, b"should-not-write").unwrap();
                fs::write(&target.memory_path, b"should-not-write").unwrap();
                Ok(())
            },
            || false,
        )
        .unwrap_err();
        assert!(matches!(err, ControlError::InvalidInput(_)), "{err:?}");
        assert!(!called);
        assert!(!outside.exists());
        fs::remove_file(path).unwrap();
    }
}

#[test]
fn capture_checkpoint_rejects_missing_or_invalid_outputs_and_preserves_slot() {
    let tmp = tempfile::tempdir().unwrap();
    private(tmp.path());
    let slot_dir = checkpoint_capture_dir(tmp.path());
    let temp_dir = tmp.path().join(TEMP_CAPTURE_DIRNAME);
    let outside = tmp.path().join("outside");
    fs::write(&outside, b"outside").unwrap();

    capture_checkpoint(
        tmp.path(),
        |target| {
            fs::write(&target.state_path, b"good-state").unwrap();
            fs::write(&target.memory_path, b"good-memory").unwrap();
            Ok(())
        },
        || false,
    )
    .unwrap();

    // Missing state
    let err = capture_checkpoint(
        tmp.path(),
        |target| {
            fs::write(&target.memory_path, b"only-memory").unwrap();
            Ok(())
        },
        || false,
    )
    .unwrap_err();
    assert!(matches!(err, ControlError::Failed(_)), "{err:?}");
    assert!(!temp_dir.exists());

    // Missing memory
    let err = capture_checkpoint(
        tmp.path(),
        |target| {
            fs::write(&target.state_path, b"only-state").unwrap();
            Ok(())
        },
        || false,
    )
    .unwrap_err();
    assert!(matches!(err, ControlError::Failed(_)), "{err:?}");
    assert!(!temp_dir.exists());

    // Symlink state
    let err = capture_checkpoint(
        tmp.path(),
        |target| {
            std::os::unix::fs::symlink(&outside, &target.state_path).unwrap();
            fs::write(&target.memory_path, b"new-memory").unwrap();
            Ok(())
        },
        || false,
    )
    .unwrap_err();
    assert!(matches!(err, ControlError::InvalidInput(_)), "{err:?}");
    assert!(!temp_dir.exists());

    // Symlink memory
    let err = capture_checkpoint(
        tmp.path(),
        |target| {
            fs::write(&target.state_path, b"new-state").unwrap();
            std::os::unix::fs::symlink(&outside, &target.memory_path).unwrap();
            Ok(())
        },
        || false,
    )
    .unwrap_err();
    assert!(matches!(err, ControlError::InvalidInput(_)), "{err:?}");
    assert!(!temp_dir.exists());

    // Directory instead of regular file
    let err = capture_checkpoint(
        tmp.path(),
        |target| {
            fs::create_dir(&target.state_path).unwrap();
            fs::write(&target.memory_path, b"new-memory").unwrap();
            Ok(())
        },
        || false,
    )
    .unwrap_err();
    assert!(matches!(err, ControlError::Failed(_)), "{err:?}");
    assert!(!temp_dir.exists());

    assert_eq!(
        fs::read(slot_dir.join(STATE_FILENAME)).unwrap(),
        b"good-state"
    );
    assert_eq!(
        fs::read(slot_dir.join(MEMORY_FILENAME)).unwrap(),
        b"good-memory"
    );
}

#[test]
fn capture_checkpoint_writer_error_cleans_temp_and_preserves_existing_slot() {
    let tmp = tempfile::tempdir().unwrap();
    private(tmp.path());
    let slot_dir = checkpoint_capture_dir(tmp.path());
    let temp_dir = tmp.path().join(TEMP_CAPTURE_DIRNAME);

    capture_checkpoint(
        tmp.path(),
        |target| {
            fs::write(&target.state_path, b"good-state").unwrap();
            fs::write(&target.memory_path, b"good-memory").unwrap();
            Ok(())
        },
        || false,
    )
    .unwrap();

    let err = capture_checkpoint(
        tmp.path(),
        |target| {
            fs::write(&target.state_path, b"partial-state").unwrap();
            Err(ControlError::Failed("disk full".into()))
        },
        || false,
    )
    .unwrap_err();
    assert!(matches!(err, ControlError::Failed(ref msg) if msg == "disk full"));
    assert!(!temp_dir.exists());
    assert_eq!(
        fs::read(slot_dir.join(STATE_FILENAME)).unwrap(),
        b"good-state"
    );
    assert_eq!(
        fs::read(slot_dir.join(MEMORY_FILENAME)).unwrap(),
        b"good-memory"
    );

    let err = capture_checkpoint(
        tmp.path(),
        |target| {
            fs::write(&target.memory_path, b"partial-memory").unwrap();
            Err(ControlError::ShimShutdown("save ambiguous".into()))
        },
        || false,
    )
    .unwrap_err();
    assert!(matches!(
        err,
        ControlError::ShimShutdown(ref msg) if msg == "save ambiguous"
    ));
    assert!(!temp_dir.exists());
    assert_eq!(
        fs::read(slot_dir.join(STATE_FILENAME)).unwrap(),
        b"good-state"
    );
    assert_eq!(
        fs::read(slot_dir.join(MEMORY_FILENAME)).unwrap(),
        b"good-memory"
    );
}

#[test]
fn capture_checkpoint_non_dir_target_cleans_temp_and_preserves_target() {
    let tmp = tempfile::tempdir().unwrap();
    private(tmp.path());
    let slot_dir = checkpoint_capture_dir(tmp.path());
    let temp_dir = tmp.path().join(TEMP_CAPTURE_DIRNAME);
    fs::write(&slot_dir, b"not-a-directory").unwrap();

    let err = capture_checkpoint(
        tmp.path(),
        |target| {
            fs::write(&target.state_path, b"new-state").unwrap();
            fs::write(&target.memory_path, b"new-memory").unwrap();
            Ok(())
        },
        || false,
    )
    .unwrap_err();

    assert!(matches!(err, ControlError::Failed(_)), "{err:?}");
    assert!(!temp_dir.exists());
    assert!(slot_dir.is_file());
    assert_eq!(fs::read(&slot_dir).unwrap(), b"not-a-directory");
}

#[test]
fn capture_checkpoint_ignores_sigxfsz() {
    let tmp = tempfile::tempdir().unwrap();
    private(tmp.path());

    capture_checkpoint(
        tmp.path(),
        |target| {
            fs::write(&target.state_path, b"state").unwrap();
            fs::write(&target.memory_path, b"memory").unwrap();
            Ok(())
        },
        || false,
    )
    .unwrap();

    let mut act: libc::sigaction = unsafe { std::mem::zeroed() };
    // SAFETY: querying SIGXFSZ with null new-action pointer is read-only.
    let rc = unsafe { libc::sigaction(libc::SIGXFSZ, std::ptr::null(), &mut act) };
    assert_eq!(rc, 0);
    assert_eq!(act.sa_sigaction, libc::SIG_IGN);
}

#[test]
fn capture_checkpoint_aborts_publish_when_peer_closed() {
    let tmp = tempfile::tempdir().unwrap();
    private(tmp.path());
    let slot_dir = checkpoint_capture_dir(tmp.path());
    let temp_dir = tmp.path().join(TEMP_CAPTURE_DIRNAME);

    capture_checkpoint(
        tmp.path(),
        |target| {
            fs::write(&target.state_path, b"old-state").unwrap();
            fs::write(&target.memory_path, b"old-memory").unwrap();
            Ok(())
        },
        || false,
    )
    .unwrap();

    let err = capture_checkpoint(
        tmp.path(),
        |target| {
            fs::write(&target.state_path, b"new-state").unwrap();
            fs::write(&target.memory_path, b"new-memory").unwrap();
            Ok(())
        },
        || true,
    )
    .unwrap_err();

    assert!(matches!(err, ControlError::TimedOut(_)), "{err:?}");
    assert!(!temp_dir.exists());
    assert_eq!(
        fs::read(slot_dir.join(STATE_FILENAME)).unwrap(),
        b"old-state"
    );
    assert_eq!(
        fs::read(slot_dir.join(MEMORY_FILENAME)).unwrap(),
        b"old-memory"
    );
}

#[test]
fn instance_spec_checkpoint_restore_and_guest_rootfs_default_to_none_on_deserialize() {
    let mut value = serde_json::to_value(crate::vmm::tests::instance_spec()).unwrap();
    value.as_object_mut().unwrap().remove("checkpoint_restore");
    value.as_object_mut().unwrap().remove("guest_rootfs");
    let decoded: InstanceSpec = serde_json::from_value(value).unwrap();
    assert_eq!(decoded.checkpoint_restore, None);
    assert!(decoded.guest_rootfs.is_none());
}
