use super::*;
use crate::vmm::controller::{ShimHandler, SpawnedChild, SpawnedShim};
use crate::vmm::{VmHandle, VmIdentity};
use std::{os::unix::process::CommandExt, process::Command};

#[tokio::test]
async fn owned_shim_stop_with_host_auto_reaping() {
    const HOST: &str = "BOXLITE_TEST_HOST_AUTO_REAP";
    const DONE: &str = "Verified auto-reaped shim stops";
    if std::env::var_os(HOST).is_none() {
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "litebox::box_impl::tests::host_reaping::owned_shim_stop_with_host_auto_reaping",
                "--nocapture",
            ])
            .env(HOST, "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains(DONE),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    // SAFETY: this dedicated test process owns its SIGCHLD disposition.
    assert_ne!(
        unsafe { libc::signal(libc::SIGCHLD, libc::SIG_IGN) },
        libc::SIG_ERR
    );
    let mut outcomes = Vec::new();
    for ignore_term in [false, true] {
        let (result, status) = stop_owned_shim(ignore_term).await;
        outcomes.push((result, status));
    }
    assert!(
        outcomes
            .iter()
            .all(|(result, status)| result.is_ok() && *status == BoxStatus::Stopped),
        "stop result and persisted status for SIGTERM and SIGKILL: {outcomes:?}"
    );
    println!("{DONE}");
}

/// Stop a box whose live VM is a shim this process spawned and recorded, so
/// the stop has to conclude without ever collecting a waitable child.
async fn stop_owned_shim(ignore_term: bool) -> (BoxliteResult<()>, BoxStatus) {
    let temp_dir = TempDir::new_in("/tmp").expect("create temp dir");
    let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: temp_dir.path().to_path_buf(),
        image_registries: vec![],
        ..Default::default()
    })
    .expect("create test runtime");
    let id = BoxIDMint::mint();
    let config = BoxConfig {
        network_policy: None,
        id: id.clone(),
        name: None,
        created_at: chrono::Utc::now(),
        container: ContainerRuntimeConfig {
            id: ContainerID::new(),
        },
        options: BoxOptions {
            rootfs: RootfsSpec::Image("alpine:latest".into()),
            auto_delete: Some(0),
            ..Default::default()
        },
        engine_kind: VmmKind::Libkrun,
        box_home: runtime.layout.boxes_dir().join(id.as_str()),
    };
    std::fs::create_dir_all(&config.box_home).expect("create box home");

    let mut state = BoxState::new();
    state.status = BoxStatus::Running;
    state.mark_started();
    let lock_id = runtime.lock_manager.allocate().expect("allocate lock");
    runtime
        .disk_lock_manager
        .allocate_and_retrieve(lock_id)
        .unwrap();
    state.set_lock_id(lock_id);
    runtime
        .box_manager
        .add_box(&config, &state)
        .expect("persist test box");
    let box_impl = Arc::new(BoxImpl::new(
        config,
        state,
        runtime.clone(),
        runtime.shutdown_token.child_token(),
    ));

    let mut command = Command::new("sleep");
    command.arg("30");
    if ignore_term {
        // SAFETY: signal is async-signal-safe between fork and exec.
        unsafe {
            command.pre_exec(|| {
                if libc::signal(libc::SIGTERM, libc::SIG_IGN) == libc::SIG_ERR {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    let child = command.spawn().unwrap();
    let pid = child.id();
    let process = PidRecord {
        pid,
        start_time: Some(crate::util::process_start_time(pid).expect("OS reports start_time")),
    };
    PidFileWriter::at(&box_impl.layout.pid_file_path())
        .expect("create PID writer")
        .write_shim(&ShimPidRecord::with_runtime_port_control(process))
        .expect("record the owned shim");
    let vm = VmHandle::new(
        VmIdentity {
            box_id: id,
            layout: box_impl.layout.clone(),
            engine: VmmKind::Libkrun,
            process,
        },
        ShimHandler::from_spawned(
            SpawnedShim {
                child: SpawnedChild::Std(child),
                keepalive: None,
            },
            box_impl.id().clone(),
        ),
    );
    assert!(
        box_impl.set_live_for_test(LiveState::new(
            vm,
            GuestSession::new(boxlite_shared::BoxTransport::tcp(1)),
            None,
            None,
            BoxMetricsStorage::new(),
            Disk::new(
                temp_dir.path().join("container.qcow2"),
                DiskFormat::Qcow2,
                true,
            ),
            None,
            #[cfg(target_os = "linux")]
            None,
        )),
        "install live state"
    );

    let result = box_impl.stop().await;
    // SAFETY: signal zero only queries the positive PID of the child we spawned.
    assert_eq!(unsafe { libc::kill(pid as libc::pid_t, 0) }, -1);
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ESRCH)
    );
    let saved = runtime
        .box_manager
        .update_box(box_impl.id())
        .expect("read persisted state");
    (result, saved.status)
}
