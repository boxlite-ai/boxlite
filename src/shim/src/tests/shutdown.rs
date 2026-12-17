use super::*;
use std::os::unix::{net::UnixListener, process::ExitStatusExt};
use std::process::Command;

// Exercise the actual signal handler in a disposable process. The listening socket
// accepts connections in the kernel but never replies to the guest RPC.
fn check_shutdown(case: &str, expect_fallback: bool) {
    const CHILD: &str = "BOXLITE_SHUTDOWN_TEST_SOCKET";
    if let Some(path) = std::env::var_os(CHILD) {
        let stop: Option<vmm::engine::SignalStop> = match case {
            "absent" => None,
            "unready" => Some(Box::new(|| Ok(false))),
            "synced" => Some(Box::new(|| Ok(true))),
            "blocked" => Some(Box::new(|| {
                thread::park();
                Ok(true)
            })),
            "failed" => Some(Box::new(|| {
                thread::sleep(Duration::from_secs(2));
                Err(std::io::Error::other("control failed").into())
            })),
            _ => unreachable!(),
        };
        install_graceful_shutdown_handler(boxlite_shared::BoxTransport::unix(path.into()), stop);
        unsafe { libc::raise(libc::SIGTERM) };
        thread::sleep(Duration::from_secs(8));
        panic!("signal handler missed the watchdog deadline");
    }

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("guest.sock");
    let listener = UnixListener::bind(&path).unwrap();
    listener.set_nonblocking(true).unwrap();
    let start = Instant::now();
    let status = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", std::thread::current().name().unwrap()])
        .env(CHILD, path)
        .status()
        .unwrap();
    let elapsed = start.elapsed();
    assert_eq!(status.signal(), Some(libc::SIGTERM), "{case}: {elapsed:?}");
    assert_eq!(listener.accept().is_ok(), expect_fallback, "{case}");
    let budget = Duration::from_secs(GUEST_SHUTDOWN_TIMEOUT_SECS);
    assert!(
        elapsed < budget + Duration::from_secs(1),
        "{case}: {elapsed:?}"
    );
    if case != "synced" {
        assert!(elapsed >= budget, "{case}: {elapsed:?}");
    }
}

#[test]
fn blocked_control_cannot_delay_termination() {
    check_shutdown("blocked", false);
}

#[test]
fn failed_control_and_fallback_share_one_budget() {
    check_shutdown("failed", true);
}

#[test]
fn absent_control_uses_guest() {
    check_shutdown("absent", true);
}

#[test]
fn unready_control_uses_guest() {
    check_shutdown("unready", true);
}

#[test]
fn completed_control_skips_guest() {
    check_shutdown("synced", false);
}
