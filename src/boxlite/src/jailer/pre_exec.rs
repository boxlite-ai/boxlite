//! Pre-execution hook for process isolation.
//!
//! This module provides the pre-execution hook that runs after `fork()` but
//! before the new program starts in the child process.
//!
//! # What it does
//!
//! 1. **Write PID file** - Single source of truth for process tracking
//! 2. **Close inherited FDs** - Prevents information leakage
//! 3. **Apply rlimits** - Resource limits (max files, memory, CPU time, etc.)
//!
//! The order is load-bearing. `Command::spawn` blocks the parent only until
//! the child closes its CLOEXEC exec-error pipe, and step 2 is what closes
//! it — so anything after that point races the parent. The PID file goes
//! first to keep "spawn returned" meaning "shim.pid is complete".
//!
//! Sandbox-specific pre_exec hooks (cgroup join, Landlock restriction) are
//! added by each sandbox's `apply()` method — they run before this hook
//! since `Command::pre_exec` closures execute in registration order.
//!
//! # Safety
//!
//! The hook runs in a very restricted context:
//! - Only async-signal-safe syscalls are allowed
//! - No memory allocation (no Box, Vec, String)
//! - No mutex operations
//! - No logging (tracing, println)
//!
//! See the [`common`](crate::jailer::common) module for async-signal-safe utilities.

use crate::jailer::common;
use crate::runtime::advanced_options::ResourceLimits;
use crate::util::{PidFileWriter, ShimPidRecord};
use std::os::fd::RawFd;
use std::process::Command;

/// Add pre-execution hook for process isolation (async-signal-safe).
///
/// Runs after fork() but before the new program starts in the child process.
/// Applies, in order: PID file writing, FD preservation (dup2), FD cleanup,
/// rlimits. See the module docs for why the PID file goes first.
///
/// # Arguments
///
/// * `cmd` - The Command to add the hook to
/// * `resource_limits` - Resource limits to apply
/// * `pid_writer` - Async-signal-safe writer (pre-allocated in the parent)
/// * `preserved_fds` - FDs to preserve: each `(source, target)` is dup2'd before cleanup.
///   After dup2, all FDs above the highest target are closed.
///   Pass empty vec for default behavior (close all FDs >= 3).
///
/// # Safety
///
/// This function uses `unsafe` to set the hook. The hook itself
/// only uses async-signal-safe operations:
/// - `dup2()` / `close()` / `close_range()` syscalls
/// - `setrlimit()` syscall
/// - `open()` / `write()` / `close()` syscalls (for PID file)
/// - `getpid()` syscall
///
/// **Do NOT add any of the following to the hook:**
/// - Logging (tracing, println, eprintln)
/// - Memory allocation (Box, Vec, String creation)
/// - Mutex operations
/// - Most Rust standard library functions
pub fn add_pre_exec_hook(
    cmd: &mut Command,
    mut resource_limits: ResourceLimits,
    pid_writer: Option<PidFileWriter>,
    preserved_fds: Vec<(RawFd, i32)>,
    detach: bool,
) {
    use std::os::unix::process::CommandExt;

    if let Some(limit) = resource_limits.max_open_files {
        resource_limits.max_open_files = Some(common::rlimit::clamp_max_open_files_for_host(limit));
    }

    // Detach=false → child's own process group at Command-build time
    // so a later `killpg(shim_pid, SIGKILL)` reaps the shim plus its
    // grandchildren (libkrun threads, gvproxy) atomically.
    //
    // Gated on `!detach` because the detached branch below uses
    // `setsid()`, which creates a new session AND a new pgroup with
    // the child as leader of both. Calling `process_group(0)` here
    // would make the child a pgroup leader before `setsid()` runs;
    // `setsid()` then fails with EPERM (POSIX: setsid is forbidden
    // for an existing pgroup leader). The branches are exclusive on
    // purpose — `setsid()` already covers the pgroup case.
    if !detach {
        cmd.process_group(0);
    }

    // SAFETY: The hook only uses async-signal-safe syscalls.
    // See module documentation for details.
    unsafe {
        cmd.pre_exec(move || {
            // 1. Write PID file.
            //
            // This must precede the FD cleanup below. `Command::spawn` keeps
            // the parent blocked only until the child closes its CLOEXEC
            // exec-error pipe, and closing inherited FDs is what closes it —
            // so every later step races the parent. Publishing the identity
            // first makes "spawn returned" mean "shim.pid is complete", which
            // is the ordering the init pipeline reads it under.
            //
            // Safe to run first: the write opens, writes and closes its own
            // descriptor, so it neither survives into the cleanup below nor
            // collides with a preserved-FD target.
            if let Some(ref writer) = pid_writer {
                writer
                    .write_shim(&ShimPidRecord::current())
                    .map_err(std::io::Error::from_raw_os_error)?;
            }

            // 2. FD preservation + cleanup
            // If preserved_fds is non-empty, dup2 each (source -> target),
            // then close everything above the highest target.
            // Otherwise, close all FDs >= 3 (default behavior).
            if !preserved_fds.is_empty() {
                for &(source, target) in &preserved_fds {
                    if source != target {
                        libc::dup2(source, target);
                    } else {
                        libc::fcntl(target, libc::F_SETFD, 0);
                    }
                }
                let first_close = preserved_fds.iter().map(|(_, t)| *t).max().unwrap() + 1;
                common::fd::close_fds_from(first_close)
                    .map_err(std::io::Error::from_raw_os_error)?;
            } else {
                common::fd::close_inherited_fds_raw().map_err(std::io::Error::from_raw_os_error)?;
            }

            // 3. Apply resource limits (rlimits)
            common::rlimit::apply_limits_raw(&resource_limits)
                .map_err(std::io::Error::from_raw_os_error)?;

            // 4. Detach=true → setsid: child becomes a session leader,
            // detaching from the parent's controlling terminal. Without
            // this a SIGHUP on the parent's terminal cascades into the
            // daemon (the `BoxOptions::detach` contract relies on it).
            // `setsid` is async-signal-safe.
            if detach && libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }

            Ok(())
        });
    }
}

/// Add the native Linux jailer `pre_exec` hook for the `Command::spawn()` fallback path.
///
/// Runs all isolation steps before marking high descriptors `FD_CLOEXEC` with
/// `CLOSE_RANGE_CLOEXEC`, so `std::process::Command`'s internal exec-error pipe
/// stays open until `execve` and reports any isolation or exec failure back to
/// the parent synchronously.
///
/// Execution order in the forked child:
/// 1. Write `shim.pid`
/// 2. `common::fd::set_cloexec_fds_from(3)` (marks all `fd >= 3` `FD_CLOEXEC`, fail-closed)
/// 3. `dup2(safe_source, target)` for each preserved fd (clears `FD_CLOEXEC` on `target`)
/// 4. `apply_limits_raw` (after `dup2` so high preserved targets cannot fail with `EBADF`
///    under a lowered `RLIMIT_NOFILE`, and before `drop_all_capabilities_raw` so
///    `CAP_SYS_RESOURCE` remains available to raise inherited hard limits)
/// 5. `setsid()` (always; intentionally does **not** call `cmd.process_group(0)`)
/// 6. If `!detach`: `PR_SET_PDEATHSIG(SIGKILL)` + `getppid() != parent_pid` check (`_exit(137)`)
/// 7. `chdir("/")`
/// 8. `common::caps::drop_all_capabilities_raw()` (fail-closed)
/// 9. `landlock::restrict_self_raw(ruleset_fd)` (closes `ruleset_fd`, fail-closed)
#[cfg(target_os = "linux")]
pub fn add_native_pre_exec_hook(
    cmd: &mut Command,
    mut resource_limits: ResourceLimits,
    pid_writer: Option<PidFileWriter>,
    preserved_fds: Vec<(RawFd, i32)>,
    detach: bool,
    ruleset_fd: std::os::fd::OwnedFd,
) -> std::io::Result<()> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::process::CommandExt;

    struct SafePreservedFd {
        safe_source: OwnedFd,
        target: i32,
        guarded: bool,
        parent_inode: Option<(libc::dev_t, libc::ino_t)>,
    }

    if let Some(limit) = resource_limits.max_open_files {
        resource_limits.max_open_files = Some(common::rlimit::clamp_max_open_files_for_host(limit));
    }

    let parent_pid = unsafe { libc::getpid() };
    let first_close = preserved_fds.iter().map(|(_, t)| *t).fold(2, i32::max) + 1;
    // Duplicate every preserved source above `first_close` with O_CLOEXEC so
    // step 3 handles `source == target` and cyclic pairs without collision, and
    // reserve free target slots >= 3 so Command::spawn() cannot allocate its
    // internal exec-error channel on a preserved target. For targets already open
    // in the parent, snapshot `(st_dev, st_ino)` before `spawn()` so step 3
    // distinguishes a pre-existing parent pipe/socket from a newly created Rust
    // exec-error channel.
    let mut safe_preserved: Vec<SafePreservedFd> = Vec::with_capacity(preserved_fds.len());
    let mut target_guards: Vec<OwnedFd> = Vec::new();
    let mut guarded_targets: Vec<i32> = Vec::new();
    for (source, target) in preserved_fds {
        let duped = unsafe { libc::fcntl(source, libc::F_DUPFD_CLOEXEC, first_close) };
        if duped < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let safe_source = unsafe { OwnedFd::from_raw_fd(duped) };
        let (guarded, parent_inode) = if target >= 3 {
            if guarded_targets.contains(&target) {
                (true, None)
            } else {
                let probe =
                    unsafe { libc::fcntl(safe_source.as_raw_fd(), libc::F_DUPFD_CLOEXEC, target) };
                if probe < 0 {
                    return Err(std::io::Error::last_os_error());
                } else if probe == target {
                    target_guards.push(unsafe { OwnedFd::from_raw_fd(probe) });
                    guarded_targets.push(target);
                    (true, None)
                } else {
                    unsafe { libc::close(probe) };
                    let mut parent_st: libc::stat = unsafe { std::mem::zeroed() };
                    let inode = if unsafe { libc::fstat(target, &mut parent_st) } == 0 {
                        Some((parent_st.st_dev, parent_st.st_ino))
                    } else {
                        None
                    };
                    (false, inode)
                }
            }
        } else {
            (true, None)
        };
        safe_preserved.push(SafePreservedFd {
            safe_source,
            target,
            guarded,
            parent_inode,
        });
    }
    let ruleset_fd = if ruleset_fd.as_raw_fd() < first_close {
        let duped =
            unsafe { libc::fcntl(ruleset_fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, first_close) };
        if duped < 0 {
            return Err(std::io::Error::last_os_error());
        }
        unsafe { OwnedFd::from_raw_fd(duped) }
    } else {
        ruleset_fd
    };

    // SAFETY: Only async-signal-safe syscalls and inline-asm helpers
    // (drop_all_capabilities_raw, restrict_self_raw) run inside the hook.
    // `ruleset_fd`, `safe_preserved`, and `target_guards` stay owned by the
    // parent-side closure and drop cleanly when `cmd` is dropped; the child
    // closes `ruleset_fd` in `restrict_self_raw` and closes all remaining high
    // fds atomically at execve.
    unsafe {
        cmd.pre_exec(move || {
            let _guards = &target_guards;

            // 1. Write PID file (before Landlock denies /proc/self/stat and shim.pid parent).
            if let Some(ref writer) = pid_writer {
                writer
                    .write_shim(&ShimPidRecord::current())
                    .map_err(std::io::Error::from_raw_os_error)?;
            }

            // 2. Mark all fd >= 3 FD_CLOEXEC without closing Rust's exec-error pipe
            //    so execve failures are still reported synchronously to the parent.
            common::fd::set_cloexec_fds_from(3).map_err(std::io::Error::from_raw_os_error)?;

            // 3. Install preserved descriptors (safe_source >= first_close > target,
            //    so dup2 always runs and clears FD_CLOEXEC on target). For unguarded
            //    targets, refuse to clobber any FIFO or Unix socket whose inode
            //    differs from the parent snapshot (Rust stdlib uses AF_UNIX
            //    SOCK_SEQPACKET on Linux for its exec-error channel; older paths
            //    use pipes).
            for entry in &safe_preserved {
                if !entry.guarded && entry.target >= 3 {
                    let mut st: libc::stat = std::mem::zeroed();
                    if libc::fstat(entry.target, &mut st) == 0
                        && matches!(st.st_mode & libc::S_IFMT, libc::S_IFIFO | libc::S_IFSOCK)
                        && Some((st.st_dev, st.st_ino)) != entry.parent_inode
                    {
                        return Err(std::io::Error::from_raw_os_error(libc::EBUSY));
                    }
                }
                if libc::dup2(entry.safe_source.as_raw_fd(), entry.target) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
            }

            // 4. Apply resource limits after dup2 (avoids EBADF on high preserved
            //    targets under a lowered RLIMIT_NOFILE) and before dropping
            //    capabilities (keeps CAP_SYS_RESOURCE for raising hard limits).
            common::rlimit::apply_limits_raw(&resource_limits)
                .map_err(std::io::Error::from_raw_os_error)?;

            // 5. Always start a new session in native mode (no bwrap --new-session).
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }

            // 6. Foreground boxes die with their parent; close the fork-to-prctl race.
            if !detach {
                if libc::prctl(
                    libc::PR_SET_PDEATHSIG,
                    libc::SIGKILL as libc::c_ulong,
                    0,
                    0,
                    0,
                ) != 0
                {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::getppid() != parent_pid {
                    libc::_exit(137);
                }
            }

            // 7. Anchor cwd at root before Landlock restricts path traversal.
            if libc::chdir(c"/".as_ptr()) != 0 {
                return Err(std::io::Error::last_os_error());
            }

            // 8. Explicitly drop all capabilities and set PR_SET_NO_NEW_PRIVS(1).
            common::caps::drop_all_capabilities_raw().map_err(std::io::Error::from_raw_os_error)?;

            // 9. Enforce strict Landlock ABI v6 ruleset (closes ruleset_fd unconditionally).
            crate::jailer::landlock::restrict_self_raw(ruleset_fd.as_raw_fd())
                .map_err(std::io::Error::from_raw_os_error)?;

            Ok(())
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_add_hook_compiles() {
        let mut cmd = Command::new("/bin/echo");
        let limits = ResourceLimits::default();

        add_pre_exec_hook(&mut cmd, limits, None, vec![], false);
    }

    #[test]
    fn test_add_hook_with_pid_file() {
        let mut cmd = Command::new("/bin/echo");
        let limits = ResourceLimits::default();
        let writer = PidFileWriter::at(std::path::Path::new("/tmp/test.pid")).ok();
        add_pre_exec_hook(&mut cmd, limits, writer, vec![], false);
    }

    #[test]
    fn pre_exec_pid_record_declares_runtime_port_control() {
        use std::os::fd::AsRawFd;

        let dir = tempfile::tempdir().expect("create temp directory");
        let pid_path = dir.path().join("shim.pid");
        let writer = PidFileWriter::at(&pid_path).expect("create PID writer");
        let keepalive = std::fs::File::open("/dev/null").expect("open preserved descriptor");
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "true"]);

        add_pre_exec_hook(
            &mut cmd,
            ResourceLimits::default(),
            Some(writer),
            // Keep the test harness's private Command error pipe below the
            // cleanup boundary. Production supplies its own preserved transport
            // descriptors; this stand-in otherwise has none.
            vec![(keepalive.as_raw_fd(), 1023)],
            false,
        );
        let status = cmd.status().expect("spawn child with pre-exec hook");
        assert!(status.success());

        let contents = std::fs::read_to_string(pid_path).expect("read shim PID record");
        assert_eq!(
            contents.lines().nth(2),
            Some("services-mux-v1"),
            "the spawn boundary must identify ServicesMux ownership before the parent can recover \
             the live shim"
        );
    }

    /// Regression: `spawn()` returning must imply `shim.pid` is readable as a
    /// complete record.
    ///
    /// The parent is released when the child closes `Command`'s CLOEXEC
    /// exec-error pipe, and the hook's FD cleanup is what closes it. Anything
    /// the hook does after that point races every consumer of the file — the
    /// init pipeline reads it as soon as `VmmSpawn` returns.
    ///
    /// Both production hook shapes are covered: the default spawn preserves the
    /// watchdog pipe onto FD 3 and closes from 4 up, while a detached spawn
    /// preserves nothing and closes everything from 3 up.
    #[test]
    fn pid_record_is_complete_before_spawn_returns() {
        use std::os::fd::AsRawFd;

        /// One of the two hook configurations production actually spawns with.
        struct HookShape {
            name: &'static str,
            preserved_fds: Vec<(RawFd, i32)>,
            detach: bool,
        }

        let keepalive = std::fs::File::open("/dev/null").expect("stand in for the watchdog pipe");
        let shapes = [
            HookShape {
                name: "default",
                preserved_fds: vec![(keepalive.as_raw_fd(), 3)],
                detach: false,
            },
            HookShape {
                name: "detached",
                preserved_fds: Vec::new(),
                detach: true,
            },
        ];

        for HookShape {
            name: shape,
            preserved_fds,
            detach,
        } in shapes
        {
            for attempt in 0..32 {
                let dir = tempfile::tempdir().expect("create temp directory");
                let pid_path = dir.path().join("shim.pid");
                let writer = PidFileWriter::at(&pid_path).expect("create PID writer");
                let mut cmd = Command::new("/bin/sh");
                cmd.args(["-c", "exec sleep 5"]);
                add_pre_exec_hook(
                    &mut cmd,
                    ResourceLimits::default(),
                    Some(writer),
                    preserved_fds.clone(),
                    detach,
                );

                let mut child = cmd.spawn().expect("spawn child with pre-exec hook");
                // Read before reaping, through the same decoder production uses:
                // this is the exact instant VmmSpawn hands the box on.
                let observed = crate::util::PidFileReader::at(&pid_path).read_shim();
                let _ = child.kill();
                let _ = child.wait();

                let record = observed.unwrap_or_else(|error| {
                    panic!("{shape} attempt {attempt}: shim.pid unreadable when spawn() returned: {error}")
                });
                assert_eq!(record.identity().pid, child.id());
                assert!(
                    record.has_runtime_port_control(),
                    "{shape} attempt {attempt}: record was truncated before its \
                     capability line, which production reads as a legacy shim"
                );
            }
        }
    }

    #[test]
    fn test_add_hook_with_preserved_fds() {
        let mut cmd = Command::new("/bin/echo");
        let limits = ResourceLimits::default();

        // Simulate preserving fd 5 → target fd 3
        add_pre_exec_hook(&mut cmd, limits, None, vec![(5, 3)], false);
    }
}
