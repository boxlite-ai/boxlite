//! Cross-platform jailer utilities.
//!
//! These modules provide:
//! - [`caps`]: Linux raw capability dropping (zero libc/TLS/GOT)
//! - [`fd`]: File descriptor cleanup (async-signal-safe for pre_exec)
//! - [`rlimit`]: Resource limit management (async-signal-safe for pre_exec)
//!
//! Note: PID file writing lives in [`crate::util::pid_file::PidFileWriter`]
//! (the format is owned by `PidRecord` / `PidFileReader` / `PidFileWriter`
//! in `util/pid_file.rs`). Environment sanitization is handled by
//! bwrap/sandbox-exec at spawn time.

#[cfg(target_os = "linux")]
pub mod caps;
pub mod fd;
pub mod rlimit;

/// Get errno in an async-signal-safe way.
///
/// Shared across modules that need errno access in pre_exec context.
#[inline]
pub(crate) fn get_errno() -> i32 {
    #[cfg(target_os = "macos")]
    unsafe {
        *libc::__error()
    }

    #[cfg(target_os = "linux")]
    unsafe {
        *libc::__errno_location()
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        libc::ENOSYS
    }
}
