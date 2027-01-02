//! File descriptor cleanup for jailer isolation.
//!
//! Closes inherited file descriptors to prevent information leakage.
//! This ensures the jailed process cannot access file descriptors
//! inherited from the parent (which might include credentials, sockets, etc.).
//!
//! Only the async-signal-safe `close_inherited_fds_raw()` is used,
//! called from the `pre_exec` hook before exec().

/// Close all FDs from `first_fd` onwards. Async-signal-safe.
///
/// This function is designed to be called from a `pre_exec` hook, which runs
/// after `fork()` but before `exec()`. Only async-signal-safe operations are
/// allowed in this context.
///
/// # Safety
///
/// This function only uses async-signal-safe syscalls (close, syscall).
/// Do NOT add:
/// - Logging (tracing, println)
/// - Memory allocation (Box, Vec, String)
/// - Mutex operations
/// - Most Rust stdlib functions
///
/// # Returns
///
/// * `Ok(())` - FDs closed successfully
/// * `Err(errno)` - Failed (returns raw errno for io::Error conversion)
pub fn close_fds_from(first_fd: i32) -> Result<(), i32> {
    #[cfg(target_os = "linux")]
    {
        // Try close_range syscall (Linux 5.9+, most efficient)
        let result = unsafe {
            libc::syscall(
                libc::SYS_close_range,
                first_fd as libc::c_uint,
                libc::c_uint::MAX,
                0 as libc::c_uint,
            )
        };
        if result == 0 {
            return Ok(());
        }

        // Fallback: brute force close
        // Note: We can't use /proc/self/fd here because:
        // 1. read_dir allocates memory (not async-signal-safe)
        // 2. We might be in a mount namespace where /proc isn't mounted
        for fd in first_fd..1024 {
            // Ignore errors - FD might not be open
            unsafe { libc::close(fd) };
        }
        Ok(())
    }

    #[cfg(target_os = "macos")]
    {
        // macOS: brute force close (no close_range syscall)
        // 4096 is a reasonable upper bound for most processes
        for fd in first_fd..4096 {
            // Ignore errors - FD might not be open
            unsafe { libc::close(fd) };
        }
        Ok(())
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        // Unsupported platform - return ENOSYS
        let _ = first_fd;
        Err(libc::ENOSYS)
    }
}

/// Close all FDs from `min_fd` onwards, preserving `keep_fd` if `keep_fd >= min_fd`.
///
/// Designed for `pre_exec` and `clone3` child contexts where a single descriptor
/// (such as a Landlock ruleset fd) must survive inherited FD cleanup until
/// `restrict_self_raw` consumes and closes it.
///
/// # Safety
///
/// Uses only async-signal-safe syscalls (`close_range`, `close`). `keep_fd` is
/// left open so the caller can close or transfer it immediately after cleanup.
///
/// # Returns
///
/// * `Ok(())` - FDs closed successfully
/// * `Err(errno)` - Failed (returns raw errno for io::Error conversion)
#[cfg_attr(not(test), allow(dead_code))]
pub unsafe fn close_fds_from_except(min_fd: libc::c_int, keep_fd: libc::c_int) -> Result<(), i32> {
    let min_fd = min_fd.max(0);
    if keep_fd < min_fd {
        return close_fds_from(min_fd);
    }

    #[cfg(target_os = "linux")]
    {
        let mut range_ok = true;
        if min_fd < keep_fd {
            let ret = unsafe {
                libc::syscall(
                    libc::SYS_close_range,
                    min_fd as libc::c_uint,
                    (keep_fd - 1) as libc::c_uint,
                    0 as libc::c_uint,
                )
            };
            if ret != 0 {
                range_ok = false;
            }
        }
        if range_ok && (keep_fd as libc::c_uint) < libc::c_uint::MAX {
            let ret = unsafe {
                libc::syscall(
                    libc::SYS_close_range,
                    (keep_fd as libc::c_uint) + 1,
                    libc::c_uint::MAX,
                    0 as libc::c_uint,
                )
            };
            if ret != 0 {
                range_ok = false;
            }
        }
        if range_ok {
            return Ok(());
        }

        // Fallback: brute force close skipping keep_fd.
        for fd in min_fd..1024 {
            if fd != keep_fd {
                unsafe { libc::close(fd) };
            }
        }
        Ok(())
    }

    #[cfg(target_os = "macos")]
    {
        for fd in min_fd..4096 {
            if fd != keep_fd {
                unsafe { libc::close(fd) };
            }
        }
        Ok(())
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (min_fd, keep_fd);
        Err(libc::ENOSYS)
    }
}

/// Linux `close_range(2)` flag that marks descriptors `FD_CLOEXEC` instead of closing them.
#[cfg(target_os = "linux")]
const CLOSE_RANGE_CLOEXEC: libc::c_uint = 1 << 2;

/// Mark all open FDs from `min_fd` onwards as `FD_CLOEXEC` without closing them.
///
/// Uses Linux `close_range(min_fd, u32::MAX, CLOSE_RANGE_CLOEXEC)` so descriptors
/// (including Rust's internal exec-error pipe) stay open until `execve`, then close
/// atomically on exec. Fails closed with `Err(errno)` instead of truncating at 1024
/// or silently ignoring errors.
///
/// # Safety
///
/// Uses only the async-signal-safe `close_range` syscall (no allocation, logging,
/// or mutexes).
///
/// # Returns
///
/// * `Ok(())` - FDs from `min_fd` onwards marked `FD_CLOEXEC`
/// * `Err(errno)` - Syscall failed (raw positive errno)
#[cfg(target_os = "linux")]
#[cfg_attr(not(test), allow(dead_code))]
pub unsafe fn set_cloexec_fds_from(min_fd: libc::c_int) -> Result<(), i32> {
    let min_fd = min_fd.max(0);
    let ret = unsafe {
        libc::syscall(
            libc::SYS_close_range,
            min_fd as libc::c_uint,
            libc::c_uint::MAX,
            CLOSE_RANGE_CLOEXEC,
        )
    };
    if ret == 0 {
        Ok(())
    } else {
        Err(crate::jailer::common::get_errno())
    }
}

/// Close inherited FDs (3+). Delegates to [`close_fds_from`].
///
/// Keeps stdin(0), stdout(1), stderr(2) open. Closes everything from FD 3 onwards.
pub fn close_inherited_fds_raw() -> Result<(), i32> {
    close_fds_from(3)
}

#[cfg(test)]
mod tests {
    use super::*;

    const STDOUT_FD: i32 = 1;
    const STDERR_FD: i32 = 2;

    fn run_in_child(test_name: &str, f: fn() -> i32) {
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0, "fork failed for {}", test_name);

        if pid == 0 {
            let code = f();
            unsafe { libc::_exit(code) };
        }

        let mut status = 0;
        let waited = unsafe { libc::waitpid(pid, &mut status, 0) };
        assert_eq!(waited, pid, "waitpid failed for {}", test_name);
        assert!(
            libc::WIFEXITED(status),
            "{} child did not exit normally (status={})",
            test_name,
            status
        );
        assert_eq!(
            libc::WEXITSTATUS(status),
            0,
            "{} child failed (status={})",
            test_name,
            status
        );
    }

    fn child_close_fds_raw_succeeds() -> i32 {
        // Create a test FD
        let fd = unsafe { libc::dup(STDOUT_FD) };
        if fd <= STDERR_FD {
            return 1;
        }

        // Close inherited FDs (raw version)
        if close_inherited_fds_raw().is_err() {
            return 2;
        }

        // The test FD should be closed now
        let result = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        if result != -1 {
            return 3;
        }
        0
    }

    #[test]
    fn test_close_fds_raw_succeeds() {
        run_in_child("test_close_fds_raw_succeeds", child_close_fds_raw_succeeds);
    }

    fn child_stdin_stdout_stderr_preserved() -> i32 {
        if close_inherited_fds_raw().is_err() {
            return 1;
        }

        // Standard FDs should still be valid
        if unsafe { libc::fcntl(0, libc::F_GETFD) } < 0 {
            return 2;
        }
        if unsafe { libc::fcntl(1, libc::F_GETFD) } < 0 {
            return 3;
        }
        if unsafe { libc::fcntl(2, libc::F_GETFD) } < 0 {
            return 4;
        }
        0
    }

    #[test]
    fn test_stdin_stdout_stderr_preserved() {
        run_in_child(
            "test_stdin_stdout_stderr_preserved",
            child_stdin_stdout_stderr_preserved,
        );
    }

    fn child_close_fds_from_preserves_below() -> i32 {
        // Create two test FDs (will get 3 and 4, or similar)
        let fd_a = unsafe { libc::dup(STDOUT_FD) };
        let fd_b = unsafe { libc::dup(STDOUT_FD) };
        if fd_a < 3 {
            return 1;
        }
        if fd_b <= fd_a {
            return 2;
        }

        // Close from fd_b onwards — fd_a should survive
        if close_fds_from(fd_b).is_err() {
            return 3;
        }

        // fd_a should still be valid
        let result = unsafe { libc::fcntl(fd_a, libc::F_GETFD) };
        if result < 0 {
            return 4;
        }

        // fd_b should be closed
        let result = unsafe { libc::fcntl(fd_b, libc::F_GETFD) };
        if result != -1 {
            return 5;
        }

        // Cleanup fd_a
        unsafe { libc::close(fd_a) };
        0
    }

    #[test]
    fn test_close_fds_from_preserves_below() {
        run_in_child(
            "test_close_fds_from_preserves_below",
            child_close_fds_from_preserves_below,
        );
    }

    fn child_close_fds_from_closes_target_and_above() -> i32 {
        let fd = unsafe { libc::dup(STDOUT_FD) };
        if fd < 3 {
            return 1;
        }

        // Close from fd onwards — fd itself should be closed
        if close_fds_from(fd).is_err() {
            return 2;
        }

        let result = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        if result != -1 {
            return 3;
        }
        0
    }

    #[test]
    fn test_close_fds_from_closes_target_and_above() {
        run_in_child(
            "test_close_fds_from_closes_target_and_above",
            child_close_fds_from_closes_target_and_above,
        );
    }

    fn child_close_fds_from_except_preserves_middle() -> i32 {
        let fd_low = unsafe { libc::dup(STDOUT_FD) };
        let fd_keep = unsafe { libc::dup(STDOUT_FD) };
        let fd_high = unsafe { libc::dup(STDOUT_FD) };
        if fd_low < 3 || fd_keep <= fd_low || fd_high <= fd_keep {
            return 1;
        }

        if unsafe { close_fds_from_except(fd_low, fd_keep) }.is_err() {
            return 2;
        }

        if unsafe { libc::fcntl(fd_low, libc::F_GETFD) } != -1 {
            return 3;
        }
        if unsafe { libc::fcntl(fd_keep, libc::F_GETFD) } < 0 {
            return 4;
        }
        if unsafe { libc::fcntl(fd_high, libc::F_GETFD) } != -1 {
            return 5;
        }
        if unsafe { libc::fcntl(STDERR_FD, libc::F_GETFD) } < 0 {
            return 6;
        }

        unsafe { libc::close(fd_keep) };
        0
    }

    #[test]
    fn test_close_fds_from_except_preserves_middle() {
        run_in_child(
            "test_close_fds_from_except_preserves_middle",
            child_close_fds_from_except_preserves_middle,
        );
    }

    fn child_close_fds_from_except_preserves_boundary_min() -> i32 {
        let fd_keep = unsafe { libc::dup(STDOUT_FD) };
        let fd_high = unsafe { libc::dup(STDOUT_FD) };
        if fd_keep < 3 || fd_high <= fd_keep {
            return 1;
        }

        if unsafe { close_fds_from_except(fd_keep, fd_keep) }.is_err() {
            return 2;
        }

        if unsafe { libc::fcntl(fd_keep, libc::F_GETFD) } < 0 {
            return 3;
        }
        if unsafe { libc::fcntl(fd_high, libc::F_GETFD) } != -1 {
            return 4;
        }

        unsafe { libc::close(fd_keep) };
        0
    }

    #[test]
    fn test_close_fds_from_except_preserves_boundary_min() {
        run_in_child(
            "test_close_fds_from_except_preserves_boundary_min",
            child_close_fds_from_except_preserves_boundary_min,
        );
    }

    fn child_close_fds_from_except_negative_keep_closes_all() -> i32 {
        let fd = unsafe { libc::dup(STDOUT_FD) };
        if fd < 3 {
            return 1;
        }

        if unsafe { close_fds_from_except(fd, -1) }.is_err() {
            return 2;
        }

        if unsafe { libc::fcntl(fd, libc::F_GETFD) } != -1 {
            return 3;
        }
        0
    }

    #[test]
    fn test_close_fds_from_except_negative_keep_closes_all() {
        run_in_child(
            "test_close_fds_from_except_negative_keep_closes_all",
            child_close_fds_from_except_negative_keep_closes_all,
        );
    }

    #[cfg(target_os = "linux")]
    fn child_set_cloexec_fds_from_marks_without_closing() -> i32 {
        let low_fd = unsafe { libc::dup(STDOUT_FD) };
        if low_fd < 3 {
            return 1;
        }
        // Clear FD_CLOEXEC on low_fd so we can assert it stays untouched.
        if unsafe { libc::fcntl(low_fd, libc::F_SETFD, 0) } != 0 {
            return 2;
        }

        // Choose a high FD well above standard FDs and clear FD_CLOEXEC.
        let high_fd: i32 = 200;
        if unsafe { libc::dup2(STDOUT_FD, high_fd) } != high_fd {
            return 3;
        }
        if unsafe { libc::fcntl(high_fd, libc::F_SETFD, 0) } != 0 {
            return 4;
        }

        match unsafe { set_cloexec_fds_from(high_fd) } {
            Ok(()) => {}
            Err(errno) if errno == libc::ENOSYS || errno == libc::EINVAL => {
                // Kernel < 5.11 without CLOSE_RANGE_CLOEXEC: skip gracefully.
                unsafe { libc::close(high_fd) };
                unsafe { libc::close(low_fd) };
                return 0;
            }
            Err(_) => return 5,
        }

        // high_fd must remain OPEN and now have FD_CLOEXEC set.
        let high_flags = unsafe { libc::fcntl(high_fd, libc::F_GETFD) };
        if high_flags < 0 || (high_flags & libc::FD_CLOEXEC) == 0 {
            return 6;
        }

        // low_fd (< min_fd) must remain OPEN without FD_CLOEXEC.
        let low_flags = unsafe { libc::fcntl(low_fd, libc::F_GETFD) };
        if low_flags < 0 || (low_flags & libc::FD_CLOEXEC) != 0 {
            return 7;
        }

        unsafe { libc::close(high_fd) };
        unsafe { libc::close(low_fd) };
        0
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_set_cloexec_fds_from_marks_high_fd_without_closing() {
        run_in_child(
            "test_set_cloexec_fds_from_marks_high_fd_without_closing",
            child_set_cloexec_fds_from_marks_without_closing,
        );
    }
}
