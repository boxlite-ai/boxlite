use super::*;
use crate::vmm::controller::{ShimHandler, SpawnedChild, SpawnedShim};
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
        let fixture = running_box_for_start_test(Arc::new(StartGate::default())).await;
        let box_impl = &fixture.box_impl;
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
        let pid = child.id() as libc::pid_t;
        let handler = ShimHandler::from_spawned(
            SpawnedShim {
                child: SpawnedChild::Std(child),
                keepalive: None,
            },
            box_impl.id().clone(),
        );
        *box_impl.live.get().unwrap().handler.lock().unwrap() = Box::new(handler);

        let result = box_impl.stop().await;
        // SAFETY: signal zero only queries the positive PID of the child we spawned.
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH)
        );
        let saved = box_impl
            .runtime
            .box_manager
            .update_box(box_impl.id())
            .unwrap();
        outcomes.push((result, saved.status));
    }
    assert!(
        outcomes
            .iter()
            .all(|(result, status)| result.is_ok() && *status == BoxStatus::Stopped),
        "stop result and persisted status for SIGTERM and SIGKILL: {outcomes:?}"
    );
    println!("{DONE}");
}
