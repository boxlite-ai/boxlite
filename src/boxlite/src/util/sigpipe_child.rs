//! Runs a `SIGPIPE` check in a child of this test binary.
//!
//! A plain `writev` to a closed peer raises `SIGPIPE`, which ends the process
//! with no panic, and a test process that died reports no assertion. The check
//! therefore runs in a child that leaves the signal lethal and unblocked, the
//! way a Go or CGO host leaves it on a thread it does not own, and reports the
//! outcome through its exit code.

use std::process::{Command, ExitStatus};
use std::time::{Duration, Instant};

/// Set when this process is the child that runs the check.
const CHILD: &str = "BOXLITE_TEST_SIGPIPE_CHILD";

/// Exit code of a child that reached its check and passed. Libtest also
/// exits with `0` when `--exact` selects no test, so `0` would prove nothing.
pub(crate) const PASSED: i32 = 3;

/// Bounds a child that cannot reach its check.
const EXIT_DEADLINE: Duration = Duration::from_secs(30);

/// Whether this process is the child that runs the check.
pub(crate) fn is_child() -> bool {
    std::env::var_os(CHILD).is_some()
}

/// Run this binary's test `test` in a fresh process and report how it ended.
pub(crate) fn exit_status(test: &str) -> ExitStatus {
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test])
        .env(CHILD, "1")
        .spawn()
        .expect("spawn this test binary");
    let deadline = Instant::now() + EXIT_DEADLINE;
    loop {
        if let Some(status) = child.try_wait().expect("wait for the child") {
            return status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("the child running `{test}` did not exit within {EXIT_DEADLINE:?}");
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Leave `SIGPIPE` lethal and unblocked on the calling thread.
pub(crate) fn arm_sigpipe() {
    // SAFETY: `signal` changes only the disposition of `SIGPIPE`.
    assert_ne!(
        unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) },
        libc::SIG_ERR
    );
    // SAFETY: a zeroed signal set is valid input to the two calls below.
    let mut set: libc::sigset_t = unsafe { std::mem::zeroed() };
    // SAFETY: `set` is a live signal set, and the mask applies to this thread only.
    unsafe {
        assert_eq!(libc::sigemptyset(&mut set), 0);
        assert_eq!(libc::sigaddset(&mut set, libc::SIGPIPE), 0);
        assert_eq!(
            libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut()),
            0
        );
    }
}
