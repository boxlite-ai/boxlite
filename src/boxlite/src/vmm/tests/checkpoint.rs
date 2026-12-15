use super::owner::{Owner, Vm};
use super::*;
use crate::runtime::layout::{BoxFilesystemLayout, FsLayoutConfig, dirs};
use crate::vmm::VmmKind;
use crate::vmm::vmm_socket::{ControlError, VmCommand, VmReply};
use std::fs::{self, File};
use std::io::Write;
use std::sync::{
    Arc, Barrier,
    atomic::{AtomicUsize, Ordering},
};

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
    assert_eq!(
        vmstate_capture_path(&paths.box_tmp_dir),
        layout.tmp_dir().join(VMSTATE_CAPTURE_FILENAME)
    );
    assert_eq!(layout.checkpoint_dir(), home.join(dirs::CHECKPOINT_DIR));
    spec.exit_file = PathBuf::new();
    assert!(resolve_vmm_paths(&spec).is_err());
}

fn private(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

struct CountingVm {
    saves: Arc<AtomicUsize>,
    resumes: Arc<AtomicUsize>,
}

impl Vm for CountingVm {
    fn pause(&mut self) -> Result<(), ControlError> {
        Ok(())
    }

    fn save_vm_state(&mut self, path: &Path) -> Result<(), ControlError> {
        let n = self.saves.fetch_add(1, Ordering::SeqCst) + 1;
        File::create_new(path)
            .unwrap()
            .write_all(format!("state-{n}").as_bytes())
            .unwrap();
        Ok(())
    }

    fn resume(&mut self) -> Result<(), ControlError> {
        self.resumes.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

#[test]
fn owner_pause_save_resume_cycle_and_overwrite() {
    let tmp = tempfile::tempdir().unwrap();
    private(tmp.path());
    let saves = Arc::new(AtomicUsize::new(0));
    let resumes = Arc::new(AtomicUsize::new(0));
    let owner = Owner::new(
        CountingVm {
            saves: saves.clone(),
            resumes: resumes.clone(),
        },
        tmp.path().to_owned(),
    );
    let slot = vmstate_capture_path(tmp.path());
    let temp = tmp.path().join(".vmstate.krun.tmp");

    for cycle in 1..=2 {
        assert_eq!(owner.execute(VmCommand::Pause).unwrap(), VmReply::Paused);
        assert_eq!(owner.execute(VmCommand::Save).unwrap(), VmReply::Saved);
        assert_eq!(
            fs::read(&slot).unwrap(),
            format!("state-{cycle}").as_bytes()
        );
        assert!(!temp.exists());
        assert_eq!(owner.execute(VmCommand::Resume).unwrap(), VmReply::Resumed);
        assert_eq!(resumes.load(Ordering::SeqCst), cycle);
    }
}

#[test]
fn owner_rejects_out_of_order_commands() {
    let tmp = tempfile::tempdir().unwrap();
    private(tmp.path());
    let owner = Owner::new(
        CountingVm {
            saves: Arc::new(AtomicUsize::new(0)),
            resumes: Arc::new(AtomicUsize::new(0)),
        },
        tmp.path().to_owned(),
    );

    assert!(matches!(
        owner.execute(VmCommand::Save),
        Err(ControlError::InvalidInput(_))
    ));
    assert!(matches!(
        owner.execute(VmCommand::Resume),
        Err(ControlError::InvalidInput(_))
    ));

    assert_eq!(owner.execute(VmCommand::Pause).unwrap(), VmReply::Paused);
    assert!(matches!(
        owner.execute(VmCommand::Pause),
        Err(ControlError::InvalidInput(_))
    ));

    assert_eq!(owner.execute(VmCommand::Resume).unwrap(), VmReply::Resumed);
    assert!(matches!(
        owner.execute(VmCommand::Resume),
        Err(ControlError::InvalidInput(_))
    ));
    assert!(matches!(
        owner.execute(VmCommand::Save),
        Err(ControlError::InvalidInput(_))
    ));
}

#[test]
fn owner_rejects_concurrent_reentrant_execute() {
    struct BlockingPauseVm {
        entered: Arc<Barrier>,
        release: Arc<Barrier>,
    }

    impl Vm for BlockingPauseVm {
        fn pause(&mut self) -> Result<(), ControlError> {
            self.entered.wait();
            self.release.wait();
            Ok(())
        }
        fn save_vm_state(&mut self, _path: &Path) -> Result<(), ControlError> {
            Ok(())
        }
        fn resume(&mut self) -> Result<(), ControlError> {
            Ok(())
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    private(tmp.path());
    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let owner = Arc::new(Owner::new(
        BlockingPauseVm {
            entered: entered.clone(),
            release: release.clone(),
        },
        tmp.path().to_owned(),
    ));

    let owner_bg = owner.clone();
    let handle = std::thread::spawn(move || owner_bg.execute(VmCommand::Pause));

    entered.wait();
    assert!(matches!(
        owner.execute(VmCommand::Pause),
        Err(ControlError::InvalidInput(_))
    ));
    release.wait();

    assert_eq!(handle.join().unwrap().unwrap(), VmReply::Paused);
}

#[test]
fn owner_rejects_symlink_slot_or_temp_file() {
    let tmp = tempfile::tempdir().unwrap();
    private(tmp.path());
    let owner = Owner::new(
        CountingVm {
            saves: Arc::new(AtomicUsize::new(0)),
            resumes: Arc::new(AtomicUsize::new(0)),
        },
        tmp.path().to_owned(),
    );
    let outside = tmp.path().join("outside");
    let slot = vmstate_capture_path(tmp.path());
    let temp = tmp.path().join(".vmstate.krun.tmp");

    owner.execute(VmCommand::Pause).unwrap();

    std::os::unix::fs::symlink(&outside, &slot).unwrap();
    assert!(matches!(
        owner.execute(VmCommand::Save),
        Err(ControlError::InvalidInput(_))
    ));
    assert!(!outside.exists());
    fs::remove_file(&slot).unwrap();

    std::os::unix::fs::symlink(&outside, &temp).unwrap();
    assert!(matches!(
        owner.execute(VmCommand::Save),
        Err(ControlError::InvalidInput(_))
    ));
    assert!(!outside.exists());
    fs::remove_file(&temp).unwrap();

    // Owner remains Paused and can still resume cleanly.
    assert_eq!(owner.execute(VmCommand::Resume).unwrap(), VmReply::Resumed);
}

#[test]
fn owner_save_nonfatal_error_cleans_temp_and_keeps_paused_for_resume() {
    struct FailingSaveVm;
    impl Vm for FailingSaveVm {
        fn pause(&mut self) -> Result<(), ControlError> {
            Ok(())
        }
        fn save_vm_state(&mut self, path: &Path) -> Result<(), ControlError> {
            fs::write(path, b"partial").unwrap();
            Err(ControlError::Failed("disk full".into()))
        }
        fn resume(&mut self) -> Result<(), ControlError> {
            Ok(())
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    private(tmp.path());
    let owner = Owner::new(FailingSaveVm, tmp.path().to_owned());
    let slot = vmstate_capture_path(tmp.path());
    let temp = tmp.path().join(".vmstate.krun.tmp");

    owner.execute(VmCommand::Pause).unwrap();
    assert!(matches!(
        owner.execute(VmCommand::Save),
        Err(ControlError::Failed(ref msg)) if msg == "disk full"
    ));
    assert!(!temp.exists());
    assert!(!slot.exists());
    assert_eq!(owner.execute(VmCommand::Resume).unwrap(), VmReply::Resumed);
}

#[test]
fn owner_shim_shutdown_and_resume_failure_enter_terminated() {
    #[derive(Clone, Copy)]
    enum Mode {
        PauseShutdown,
        SaveShutdown,
        ResumeFail,
    }
    struct FailingVm(Mode);
    impl Vm for FailingVm {
        fn pause(&mut self) -> Result<(), ControlError> {
            match self.0 {
                Mode::PauseShutdown => Err(ControlError::ShimShutdown("pause ambiguous".into())),
                _ => Ok(()),
            }
        }
        fn save_vm_state(&mut self, path: &Path) -> Result<(), ControlError> {
            match self.0 {
                Mode::SaveShutdown => {
                    fs::write(path, b"partial").unwrap();
                    Err(ControlError::ShimShutdown("save ambiguous".into()))
                }
                _ => {
                    fs::write(path, b"state").unwrap();
                    Ok(())
                }
            }
        }
        fn resume(&mut self) -> Result<(), ControlError> {
            match self.0 {
                Mode::ResumeFail => Err(ControlError::Failed("resume failed".into())),
                _ => Ok(()),
            }
        }
    }

    for (mode, expected_msg) in [
        (Mode::PauseShutdown, "pause ambiguous"),
        (Mode::SaveShutdown, "save ambiguous"),
        (Mode::ResumeFail, "resume failed"),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        private(tmp.path());
        let owner = Owner::new(FailingVm(mode), tmp.path().to_owned());
        let temp = tmp.path().join(".vmstate.krun.tmp");

        let err = match mode {
            Mode::PauseShutdown => owner.execute(VmCommand::Pause).unwrap_err(),
            Mode::SaveShutdown => {
                owner.execute(VmCommand::Pause).unwrap();
                owner.execute(VmCommand::Save).unwrap_err()
            }
            Mode::ResumeFail => {
                owner.execute(VmCommand::Pause).unwrap();
                owner.execute(VmCommand::Save).unwrap();
                owner.execute(VmCommand::Resume).unwrap_err()
            }
        };

        assert!(
            matches!(err, ControlError::ShimShutdown(ref msg) if msg == expected_msg),
            "unexpected error: {err:?}"
        );
        assert!(!temp.exists());
        for cmd in [VmCommand::Pause, VmCommand::Save, VmCommand::Resume] {
            assert!(matches!(
                owner.execute(cmd),
                Err(ControlError::InvalidInput(_))
            ));
        }
    }
}
