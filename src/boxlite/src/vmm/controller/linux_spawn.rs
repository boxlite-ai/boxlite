//! Linux no-fork process spawn via `clone3(CLONE_VM | CLONE_VFORK | CLONE_INTO_CGROUP)`.

use boxlite_shared::errors::BoxliteResult;
use std::fs::File;

pub(crate) enum NoForkOutcome {
    Spawned { pid: u32, stdin_write: File },
    FallbackToCommand,
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
pub(crate) fn spawn_no_fork(
    _plan: &crate::jailer::LinuxSpawnPlan,
    _stderr_file: &File,
) -> BoxliteResult<NoForkOutcome> {
    Ok(NoForkOutcome::FallbackToCommand)
}

#[cfg(any(test, target_os = "linux"))]
fn should_retry_without_cgroup(errno: i32, require_cgroup: bool) -> bool {
    !require_cgroup
        && matches!(
            errno,
            libc::EBADF
                | libc::EACCES
                | libc::EROFS
                | libc::ENODEV
                | libc::EOPNOTSUPP
                | libc::ENOENT
                | libc::EINVAL
                | libc::EPERM
        )
}

#[cfg(any(test, target_os = "linux"))]
fn should_fallback_to_command(errno: i32, require_cgroup: bool) -> bool {
    if require_cgroup {
        // Command fallback still enforces required cgroup attachment before exec.
        matches!(errno, libc::ENOSYS | libc::EPERM)
    } else {
        matches!(
            errno,
            libc::ENOSYS | libc::EPERM | libc::EINVAL | libc::E2BIG
        )
    }
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
pub(crate) use arch::spawn_no_fork;

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
mod arch {
    use super::*;
    use crate::jailer::LinuxSpawnPlan;
    use crate::runtime::advanced_options::ResourceLimits;
    use crate::util::pid_file::{
        SHIM_PID_RECORD_MAX_BYTES, ShimPidRecord, parse_start_time_from_stat,
    };
    use boxlite_shared::errors::BoxliteError;
    use libc::{
        AT_FDCWD, EACCES, EINTR, EINVAL, EIO, ELOOP, ENAMETOOLONG, ENOENT, ENOTDIR,
        F_DUPFD_CLOEXEC, O_CLOEXEC, O_CREAT, O_DIRECTORY, O_PATH, O_RDONLY, O_TRUNC, O_WRONLY,
        PR_SET_PDEATHSIG, RLIM_INFINITY, RLIMIT_AS, RLIMIT_CPU, RLIMIT_FSIZE, RLIMIT_NOFILE,
        SIG_DFL, SIG_IGN, SIG_SETMASK, SIGCHLD, SIGKILL, SIGPIPE, SIGSTOP, SYS_chdir, SYS_close,
        SYS_dup3, SYS_execve, SYS_exit, SYS_fcntl, SYS_getdents64, SYS_getpid, SYS_getppid,
        SYS_openat, SYS_pipe2, SYS_prctl, SYS_prlimit64, SYS_read, SYS_rt_sigaction,
        SYS_rt_sigprocmask, SYS_setpgid, SYS_setsid, SYS_write, c_long,
    };
    use std::collections::BTreeMap;
    use std::ffi::{CString, OsStr, OsString, c_char};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::os::unix::ffi::OsStrExt;
    use std::ptr::{null, null_mut};
    use std::sync::atomic::{AtomicI32, AtomicU32, Ordering};

    // Universal Linux syscall numbers kept as named constants in case older libc omits them.
    const SYS_CLONE3: usize = 435;
    const SYS_CLOSE_RANGE: c_long = 436;

    const CLONE_VM: u64 = 0x0000_0100;
    const CLONE_VFORK: u64 = 0x0000_4000;
    const CLONE_NEWUTS: u64 = 0x0400_0000;
    const CLONE_NEWIPC: u64 = 0x0800_0000;
    const CLONE_INTO_CGROUP: u64 = 0x0002_0000_0000;

    const STAGE_PID_FILE: u32 = 1;
    const STAGE_DUP3: u32 = 2;
    const STAGE_PRLIMIT: u32 = 3;
    const STAGE_PGROUP: u32 = 4;
    const STAGE_CHDIR: u32 = 5;
    const STAGE_SIGNAL: u32 = 6;
    const STAGE_EXECVE: u32 = 7;
    const STAGE_PDEATHSIG: u32 = 8;
    const STAGE_DROP_CAPS: u32 = 9;
    const STAGE_LANDLOCK: u32 = 10;
    const STAGE_CLOSE_FDS: u32 = 11;
    const STAGE_NAMES: [&str; 12] = [
        "unknown",
        "pid_file",
        "dup3",
        "prlimit64",
        "setsid/setpgid",
        "chdir",
        "signal",
        "execve",
        "prctl(PR_SET_PDEATHSIG)",
        "drop_caps",
        "landlock_restrict_self",
        "close_extra_fds",
    ];

    /// Linux kernel `struct sigaction` layout for `rt_sigaction` on both
    /// `x86_64` and `aarch64` (both define `SA_RESTORER`; kernel `copy_to_user`
    /// always writes 32 bytes).
    #[repr(C)]
    #[derive(Default)]
    struct KernelSigAction {
        handler: u64,
        flags: u64,
        restorer: u64,
        mask: u64,
    }
    const _: () = assert!(core::mem::size_of::<KernelSigAction>() == 32);

    #[repr(C)]
    #[derive(Default)]
    struct CloneArgs {
        flags: u64,
        pidfd: u64,
        child_tid: u64,
        parent_tid: u64,
        exit_signal: u64,
        stack: u64,
        stack_size: u64,
        tls: u64,
        set_tid: u64,
        set_tid_size: u64,
        cgroup: u64,
    }

    #[repr(C)]
    struct ChildCtx {
        argv: *const *const c_char,
        envp: *const *const c_char,
        candidates: *const *const c_char,
        current_dir: *const c_char,
        pid_file_path: *const c_char,
        stdin_read: i32,
        devnull: i32,
        stderr_src: i32,
        preserved_ptr: *const (i32, i32),
        preserved_len: usize,
        first_close: i32,
        has_fd_gap: bool,
        limits: *const ResourceLimits,
        detach: bool,
        new_session: bool,
        set_pdeathsig: bool,
        parent_pid: i32,
        chdir_root: bool,
        drop_caps: bool,
        landlock_fd: i32,
        old_sigmask: u64,
        err_stage: AtomicU32,
        err_errno: AtomicI32,
    }

    struct SigmaskGuard(u64);
    impl Drop for SigmaskGuard {
        fn drop(&mut self) {
            unsafe { sigmask(&self.0, null_mut()) };
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[inline(always)]
    unsafe fn sc(n: c_long, a: [usize; 6]) -> isize {
        let r: isize;
        unsafe {
            core::arch::asm!("syscall", inlateout("rax") n as usize => r, in("rdi") a[0], in("rsi") a[1], in("rdx") a[2], in("r10") a[3], in("r8") a[4], in("r9") a[5], out("rcx") _, out("r11") _, options(nostack))
        };
        r
    }

    #[cfg(target_arch = "aarch64")]
    #[inline(always)]
    unsafe fn sc(n: c_long, a: [usize; 6]) -> isize {
        let r: isize;
        unsafe {
            core::arch::asm!("svc #0", in("x8") n as usize, inlateout("x0") a[0] => r, in("x1") a[1], in("x2") a[2], in("x3") a[3], in("x4") a[4], in("x5") a[5], options(nostack))
        };
        r
    }

    #[inline(always)]
    unsafe fn sc1(n: c_long, a1: usize) -> isize {
        unsafe { sc(n, [a1, 0, 0, 0, 0, 0]) }
    }
    #[inline(always)]
    unsafe fn sc3(n: c_long, a1: usize, a2: usize, a3: usize) -> isize {
        unsafe { sc(n, [a1, a2, a3, 0, 0, 0]) }
    }
    #[inline(always)]
    unsafe fn sc4(n: c_long, a1: usize, a2: usize, a3: usize, a4: usize) -> isize {
        unsafe { sc(n, [a1, a2, a3, a4, 0, 0]) }
    }
    #[inline(always)]
    unsafe fn open_at(p: *const c_char, fl: i32, m: usize) -> isize {
        unsafe { sc4(SYS_openat, AT_FDCWD as usize, p as usize, fl as usize, m) }
    }
    #[inline(always)]
    unsafe fn sigmask(set: *const u64, old: *mut u64) -> isize {
        unsafe {
            sc4(
                SYS_rt_sigprocmask,
                SIG_SETMASK as usize,
                set as usize,
                old as usize,
                8,
            )
        }
    }
    #[inline(always)]
    unsafe fn rt_sigaction(
        sig: usize,
        act: *const KernelSigAction,
        old: *mut KernelSigAction,
    ) -> isize {
        unsafe { sc4(SYS_rt_sigaction, sig, act as usize, old as usize, 8) }
    }
    #[inline(always)]
    unsafe fn prlimit64(res: u32, new: *const [u64; 2], old: *mut [u64; 2]) -> isize {
        unsafe { sc4(SYS_prlimit64, 0, res as usize, new as usize, old as usize) }
    }

    #[cfg(target_arch = "x86_64")]
    #[inline(never)]
    unsafe fn clone3_trampoline(
        args: *const CloneArgs,
        entry: extern "C" fn(*const ChildCtx) -> !,
        ctx: *const ChildCtx,
    ) -> isize {
        let r: isize;
        unsafe {
            core::arch::asm!("syscall", "test rax, rax", "jnz 2f", "xor ebp, ebp", "and rsp, -16", "mov rdi, r9", "call r8", "ud2", "2:", inlateout("rax") SYS_CLONE3 => r, in("rdi") args, in("rsi") core::mem::size_of::<CloneArgs>(), in("r8") entry, in("r9") ctx, out("rcx") _, out("r11") _)
        };
        r
    }

    #[cfg(target_arch = "aarch64")]
    #[inline(never)]
    unsafe fn clone3_trampoline(
        args: *const CloneArgs,
        entry: extern "C" fn(*const ChildCtx) -> !,
        ctx: *const ChildCtx,
    ) -> isize {
        let r: isize;
        unsafe {
            core::arch::asm!("svc #0", "cbnz x0, 2f", "mov x29, xzr", "mov x30, xzr", "mov x0, x10", "blr x9", "brk #0", "2:", in("x8") SYS_CLONE3, inlateout("x0") args as usize => r, in("x1") core::mem::size_of::<CloneArgs>(), in("x9") entry, in("x10") ctx)
        };
        r
    }

    fn cstr(b: &[u8], lbl: &str) -> BoxliteResult<CString> {
        CString::new(b).map_err(|e| BoxliteError::Engine(format!("Invalid {lbl}: {e}")))
    }
    fn os_err(e: i32) -> std::io::Error {
        std::io::Error::from_raw_os_error(e)
    }
    fn sys_res(r: isize, what: &str) -> BoxliteResult<i32> {
        if r < 0 {
            Err(BoxliteError::Engine(format!(
                "{what}: {}",
                os_err((-r) as i32)
            )))
        } else {
            Ok(r as i32)
        }
    }
    fn dup_above(fd: RawFd, floor: RawFd) -> BoxliteResult<OwnedFd> {
        let n = sys_res(
            unsafe {
                sc3(
                    SYS_fcntl,
                    fd as usize,
                    F_DUPFD_CLOEXEC as usize,
                    floor as usize,
                )
            },
            "fcntl",
        )?;
        Ok(unsafe { OwnedFd::from_raw_fd(n) })
    }
    fn ensure_above(fd: OwnedFd, floor: RawFd) -> BoxliteResult<OwnedFd> {
        if fd.as_raw_fd() >= floor {
            Ok(fd)
        } else {
            dup_above(fd.as_raw_fd(), floor)
        }
    }
    fn to_ptrs(v: &[CString]) -> Vec<*const c_char> {
        v.iter().map(|s| s.as_ptr()).chain([null()]).collect()
    }

    pub(crate) fn spawn_no_fork(
        plan: &LinuxSpawnPlan,
        stderr_file: &File,
    ) -> BoxliteResult<NoForkOutcome> {
        let mut env_map: BTreeMap<OsString, OsString> = if plan.clear_env {
            BTreeMap::new()
        } else {
            std::env::vars_os().collect()
        };
        for (k, v) in plan.cmd.get_envs() {
            if let Some(val) = v {
                env_map.insert(k.into(), val.into());
            } else {
                env_map.remove(k);
            }
        }
        let path_val = env_map
            .get(OsStr::new("PATH"))
            .map(|v| v.as_bytes().to_vec());
        let env_c: Vec<CString> = env_map
            .into_iter()
            .map(|(k, v)| cstr(&[k.as_bytes(), b"=", v.as_bytes()].concat(), "env"))
            .collect::<BoxliteResult<_>>()?;
        let prog = plan.cmd.get_program().as_bytes();
        let argv_c: Vec<CString> = std::iter::once(plan.cmd.get_program())
            .chain(plan.cmd.get_args())
            .map(|a| cstr(a.as_bytes(), "arg"))
            .collect::<BoxliteResult<_>>()?;
        let cand_c: Vec<CString> = if prog.contains(&b'/') {
            vec![cstr(prog, "program")?]
        } else {
            path_val
                .as_deref()
                .unwrap_or(b"/bin:/usr/bin")
                .split(|&b| b == b':')
                .map(|seg| {
                    let s = if seg.is_empty() { b"." } else { seg };
                    let sep = if s.ends_with(b"/") { &b""[..] } else { b"/" };
                    cstr(&[s, sep, prog].concat(), "PATH")
                })
                .collect::<BoxliteResult<_>>()?
        };
        let (envp, argv, candidates) = (to_ptrs(&env_c), to_ptrs(&argv_c), to_ptrs(&cand_c));
        let cwd_c = plan
            .cmd
            .get_current_dir()
            .map(|p| cstr(p.as_os_str().as_bytes(), "cwd"))
            .transpose()?;
        let pid_c = cstr(plan.pid_file_path.as_os_str().as_bytes(), "pid_file")?;

        let floor = plan.preserved_fds.iter().map(|&(_, d)| d).fold(2, i32::max) + 1;
        let mut pipe_fds = [0i32; 2];
        sys_res(
            unsafe {
                sc3(
                    SYS_pipe2,
                    pipe_fds.as_mut_ptr() as usize,
                    O_CLOEXEC as usize,
                    0,
                )
            },
            "pipe2",
        )?;
        let (stdin_r_raw, stdin_w) = unsafe {
            (
                OwnedFd::from_raw_fd(pipe_fds[0]),
                OwnedFd::from_raw_fd(pipe_fds[1]),
            )
        };
        let stdin_r = ensure_above(stdin_r_raw, floor)?;
        let dn_raw = sys_res(
            unsafe { open_at(c"/dev/null".as_ptr(), O_WRONLY | O_CLOEXEC, 0) },
            "open(/dev/null)",
        )?;
        let devnull = ensure_above(unsafe { OwnedFd::from_raw_fd(dn_raw) }, floor)?;
        let stderr_src = dup_above(stderr_file.as_raw_fd(), floor)?;
        let (mut tmp_fds, mut fd_pairs) =
            (Vec::new(), Vec::with_capacity(plan.preserved_fds.len()));
        for &(s, d) in &plan.preserved_fds {
            let src = if s < floor {
                tmp_fds.push(dup_above(s, floor)?);
                tmp_fds.last().unwrap().as_raw_fd()
            } else {
                s
            };
            fd_pairs.push((src, d));
        }
        fd_pairs.sort_unstable_by_key(|&(_, d)| d);
        let mut expected = 3;
        let has_fd_gap = fd_pairs.iter().filter(|&&(_, d)| d >= 3).any(|&(_, d)| {
            let gap = d > expected;
            expected = expected.max(d + 1);
            gap
        });
        let box_id = plan
            .cgroup_dir
            .as_deref()
            .and_then(|dir| dir.file_name())
            .and_then(|id| id.to_str());
        let cg_fd = match plan.cgroup_dir.as_ref() {
            Some(dir) => match CString::new(dir.as_os_str().as_bytes()) {
                Ok(cd) => {
                    let r = unsafe { open_at(cd.as_ptr(), O_PATH | O_DIRECTORY | O_CLOEXEC, 0) };
                    if r < 0 {
                        let errno = (-r) as i32;
                        if plan.require_cgroup {
                            return Err(BoxliteError::Engine(format!(
                                "jailed checkpoint restore failed to open cgroup {}: {}",
                                dir.display(),
                                os_err(errno)
                            )));
                        }
                        tracing::warn!(box_id, dir = %dir.display(), errno, "open cgroup failed");
                        None
                    } else {
                        Some(unsafe { OwnedFd::from_raw_fd(r as i32) })
                    }
                }
                Err(_) if plan.require_cgroup => {
                    return Err(BoxliteError::Engine(format!(
                        "invalid cgroup directory path: {}",
                        dir.display()
                    )));
                }
                Err(_) => {
                    tracing::warn!(box_id, dir = %dir.display(), "invalid cgroup directory path");
                    None
                }
            },
            None if plan.require_cgroup => {
                return Err(BoxliteError::Engine(
                    "jailed checkpoint restore requires cgroup_dir in LinuxSpawnPlan".into(),
                ));
            }
            None => None,
        };

        let landlock_fd_owned = match plan.landlock_ruleset_fd.as_ref() {
            Some(fd) => Some(dup_above(fd.as_raw_fd(), floor)?),
            None if plan.native_landlock => {
                return Err(BoxliteError::Engine(
                    "native Landlock spawn requires landlock_ruleset_fd in LinuxSpawnPlan".into(),
                ));
            }
            None => None,
        };
        let landlock_fd = landlock_fd_owned.as_ref().map_or(-1, AsRawFd::as_raw_fd);
        let parent_pid = unsafe { sc1(SYS_getpid, 0) as i32 };

        let mut stack = Vec::<u128>::with_capacity(4096);
        let (all, mut old) = (!0u64, 0u64);
        sys_res(unsafe { sigmask(&all, &mut old) }, "rt_sigprocmask")?;
        let sigmask = SigmaskGuard(old);
        let ctx = ChildCtx {
            argv: argv.as_ptr(),
            envp: envp.as_ptr(),
            candidates: candidates.as_ptr(),
            current_dir: cwd_c.as_ref().map_or(null(), |s| s.as_ptr()),
            pid_file_path: pid_c.as_ptr(),
            stdin_read: stdin_r.as_raw_fd(),
            devnull: devnull.as_raw_fd(),
            stderr_src: stderr_src.as_raw_fd(),
            preserved_ptr: fd_pairs.as_ptr(),
            preserved_len: fd_pairs.len(),
            first_close: floor,
            has_fd_gap,
            limits: &plan.resource_limits,
            detach: plan.detach,
            new_session: plan.new_session,
            set_pdeathsig: plan.set_pdeathsig,
            parent_pid,
            chdir_root: plan.chdir_root,
            drop_caps: plan.drop_caps,
            landlock_fd,
            old_sigmask: sigmask.0,
            err_stage: AtomicU32::new(0),
            err_errno: AtomicI32::new(0),
        };
        let ns_flags = if plan.unshare_ipc_uts {
            CLONE_NEWIPC | CLONE_NEWUTS
        } else {
            0
        };
        let cg_flag = if cg_fd.is_some() {
            CLONE_INTO_CGROUP
        } else {
            0
        };
        let mut args = CloneArgs {
            flags: CLONE_VM | CLONE_VFORK | cg_flag | ns_flags,
            exit_signal: SIGCHLD as u64,
            stack: stack.as_mut_ptr() as u64,
            stack_size: 4096 * 16,
            cgroup: cg_fd.as_ref().map_or(0, |f| f.as_raw_fd() as u64),
            ..Default::default()
        };
        let mut ns_retry_errno = None;
        let mut cgroup_retry_errno = None;
        let mut ret = unsafe { clone3_trampoline(&args, child_entry, &ctx) };
        if ret < 0 && ns_flags != 0 && (-ret) as i32 == libc::EPERM {
            let e = (-ret) as i32;
            // Strip only IPC/UTS namespace flags; never drop CLONE_INTO_CGROUP here.
            args.flags &= !ns_flags;
            ns_retry_errno = Some(e);
            ret = unsafe { clone3_trampoline(&args, child_entry, &ctx) };
        }
        if ret < 0 && cg_fd.is_some() {
            let e = (-ret) as i32;
            if super::should_retry_without_cgroup(e, plan.require_cgroup) {
                args.flags &= !CLONE_INTO_CGROUP;
                args.cgroup = 0;
                ret = unsafe { clone3_trampoline(&args, child_entry, &ctx) };
                if ret >= 0 {
                    cgroup_retry_errno = Some(e);
                }
            }
        }
        drop((
            sigmask,
            stdin_r,
            devnull,
            stderr_src,
            tmp_fds,
            cg_fd,
            landlock_fd_owned,
            stack,
        ));
        if ret >= 0
            && let Some(e) = ns_retry_errno
        {
            tracing::warn!(
                box_id,
                errno = e,
                "clone3(CLONE_NEWIPC | CLONE_NEWUTS) returned EPERM; retried without IPC/UTS namespaces"
            );
        }
        if let Some(e) = cgroup_retry_errno {
            tracing::warn!(
                box_id,
                errno = e,
                "clone3(CLONE_INTO_CGROUP) failed; retried without cgroup"
            );
        }
        if ret < 0 {
            let e = (-ret) as i32;
            return if super::should_fallback_to_command(e, plan.require_cgroup) {
                Ok(NoForkOutcome::FallbackToCommand)
            } else {
                Err(BoxliteError::Engine(format!("clone3: {}", os_err(e))))
            };
        }
        let pid = ret as i32;
        let stage = ctx.err_stage.load(Ordering::Acquire);
        if stage != 0 {
            let errno = ctx.err_errno.load(Ordering::Relaxed);
            let mut st = 0i32;
            while unsafe { libc::waitpid(pid, &mut st, 0) } < 0
                && std::io::Error::last_os_error().raw_os_error() == Some(EINTR)
            {}
            let stage_name = STAGE_NAMES
                .get(stage as usize)
                .copied()
                .unwrap_or("unknown");
            return Err(BoxliteError::Engine(format!(
                "child {stage_name}: {}",
                os_err(errno)
            )));
        }
        if args.flags & CLONE_INTO_CGROUP != 0 {
            tracing::info!(box_id, pid, "Process joined cgroup");
        }
        Ok(NoForkOutcome::Spawned {
            pid: pid as u32,
            stdin_write: File::from(stdin_w),
        })
    }

    unsafe fn fail_child_with_code(ctx: &ChildCtx, stage: u32, errno: i32, code: usize) -> ! {
        ctx.err_errno.store(errno, Ordering::Relaxed);
        ctx.err_stage.store(stage, Ordering::Release);
        unsafe { sc1(SYS_exit, code) };
        loop {
            core::hint::spin_loop();
        }
    }

    unsafe fn fail_child(ctx: &ChildCtx, stage: u32, errno: i32) -> ! {
        unsafe { fail_child_with_code(ctx, stage, errno, 127) }
    }

    unsafe fn write_pid_file(path: *const c_char) -> Result<(), i32> {
        let (mut sb, mut st) = ([0u8; 1024], None);
        unsafe {
            let sfd = open_at(c"/proc/self/stat".as_ptr(), O_RDONLY | O_CLOEXEC, 0);
            if sfd >= 0 {
                let mut n = sc3(SYS_read, sfd as usize, sb.as_mut_ptr() as usize, sb.len());
                while n < 0 && (-n) as i32 == EINTR {
                    n = sc3(SYS_read, sfd as usize, sb.as_mut_ptr() as usize, sb.len());
                }
                sc1(SYS_close, sfd as usize);
                if n > 0 {
                    st = parse_start_time_from_stat(&sb[..n as usize]);
                }
            }
            let mut rb = [0u8; SHIM_PID_RECORD_MAX_BYTES];
            let len = ShimPidRecord::from_parts(sc1(SYS_getpid, 0) as u32, st)
                .encode(&mut rb)
                .ok_or(EINVAL)?;
            let fd = open_at(path, O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC, 0o644);
            if fd < 0 {
                return Err((-fd) as i32);
            }
            let (mut off, mut err) = (0, None);
            while off < len {
                let w = sc3(
                    SYS_write,
                    fd as usize,
                    rb[off..].as_ptr() as usize,
                    len - off,
                );
                if w > 0 {
                    off += w as usize;
                } else if w < 0 && (-w) as i32 == EINTR {
                    continue;
                } else {
                    err = Some(if w < 0 { (-w) as i32 } else { EIO });
                    break;
                }
            }
            let c = sc1(SYS_close, fd as usize);
            err.or_else(|| (c < 0).then_some((-c) as i32))
                .map_or(Ok(()), Err)
        }
    }

    unsafe fn is_preserved_fd(ctx: &ChildCtx, fd: i32) -> bool {
        unsafe { std::slice::from_raw_parts(ctx.preserved_ptr, ctx.preserved_len) }
            .iter()
            .any(|&(_, d)| d == fd)
    }

    unsafe fn close_extra_fds(ctx: &ChildCtx) -> Result<(), i32> {
        unsafe {
            let mut cr_res = 0isize;
            if ctx.has_fd_gap {
                let mut cur = 3i32;
                for &(_, d) in std::slice::from_raw_parts(ctx.preserved_ptr, ctx.preserved_len) {
                    if d < 3 {
                        continue;
                    }
                    if d > cur {
                        cr_res = sc3(SYS_CLOSE_RANGE, cur as usize, (d - 1) as usize, 0);
                        if cr_res < 0 {
                            break;
                        }
                    }
                    cur = cur.max(d + 1);
                }
            }
            if cr_res >= 0 {
                if ctx.landlock_fd >= ctx.first_close {
                    if ctx.landlock_fd > ctx.first_close {
                        cr_res = sc3(
                            SYS_CLOSE_RANGE,
                            ctx.first_close as usize,
                            (ctx.landlock_fd - 1) as usize,
                            0,
                        );
                    }
                    if cr_res >= 0 && ctx.landlock_fd < i32::MAX {
                        cr_res = sc3(
                            SYS_CLOSE_RANGE,
                            (ctx.landlock_fd + 1) as usize,
                            u32::MAX as usize,
                            0,
                        );
                    }
                } else {
                    cr_res = sc3(
                        SYS_CLOSE_RANGE,
                        ctx.first_close as usize,
                        u32::MAX as usize,
                        0,
                    );
                }
            }
            if cr_res >= 0 {
                return Ok(());
            }
            // `dup3` already installed FD 0, and `stdin_read >= first_close` never overlaps
            // 0..=2 or preserved targets. Closing it when `close_range` fails frees an FD
            // slot so `/proc/self/fd` can open even under a full FD table.
            if ctx.stdin_read >= ctx.first_close {
                sc1(SYS_close, ctx.stdin_read as usize);
            }
            let start_fd = if ctx.has_fd_gap { 3 } else { ctx.first_close };
            let dfd = open_at(
                c"/proc/self/fd".as_ptr(),
                O_RDONLY | O_DIRECTORY | O_CLOEXEC,
                0,
            ) as i32;
            if dfd >= 0 {
                let mut buf = [0u8; 2048];
                let mut scan_ok = true;
                let mut close_err = 0i32;
                'scan: loop {
                    let n = sc3(
                        SYS_getdents64,
                        dfd as usize,
                        buf.as_mut_ptr() as usize,
                        buf.len(),
                    );
                    if n == 0 {
                        break;
                    }
                    if n < 0 {
                        if (-n) as i32 == EINTR {
                            continue;
                        }
                        scan_ok = false;
                        break;
                    }
                    let (n, mut off) = (n as usize, 0usize);
                    while off + 19 < n {
                        let rl = u16::from_ne_bytes([buf[off + 16], buf[off + 17]]) as usize;
                        if rl < 20 || off + rl > n {
                            scan_ok = false;
                            break 'scan;
                        }
                        let name = &buf[off + 19..off + rl];
                        let end = name.iter().position(|&b| b == 0).unwrap_or(name.len());
                        if let Ok(fd) = std::str::from_utf8(&name[..end])
                            .unwrap_or_default()
                            .parse::<i32>()
                            && fd >= start_fd
                            && fd != dfd
                            && fd != ctx.landlock_fd
                            && (!ctx.has_fd_gap || !is_preserved_fd(ctx, fd))
                        {
                            let r = sc1(SYS_close, fd as usize);
                            if r < 0 && r != -(libc::EBADF as isize) {
                                close_err = (-r) as i32;
                                scan_ok = false;
                                break 'scan;
                            }
                        }
                        off += rl;
                    }
                }
                sc1(SYS_close, dfd as usize);
                if scan_ok {
                    return Ok(());
                }
                if (ctx.drop_caps || ctx.landlock_fd >= 0) && close_err != 0 {
                    return Err(close_err);
                }
            }
            // In native Landlock mode, fail closed instead of falling back to a
            // bounded brute-force scan that could leave fds >= 65536 open.
            if ctx.drop_caps || ctx.landlock_fd >= 0 {
                return Err(if cr_res < 0 { (-cr_res) as i32 } else { EIO });
            }
            let mut cur = [0u64; 2];
            #[allow(clippy::unnecessary_cast)]
            let max_fd = if prlimit64(RLIMIT_NOFILE as u32, null(), &mut cur) == 0 {
                (cur[0].min(65536) as i32).max(start_fd)
            } else {
                65536i32.max(start_fd)
            };
            for fd in start_fd..max_fd {
                if fd != ctx.landlock_fd && (!ctx.has_fd_gap || !is_preserved_fd(ctx, fd)) {
                    sc1(SYS_close, fd as usize);
                }
            }
            Ok(())
        }
    }

    #[inline(never)]
    extern "C" fn child_entry(ctx_ptr: *const ChildCtx) -> ! {
        unsafe {
            let ctx = &*ctx_ptr;
            for &(s, d) in [(ctx.stdin_read, 0), (ctx.devnull, 1), (ctx.stderr_src, 2)]
                .iter()
                .chain(std::slice::from_raw_parts(
                    ctx.preserved_ptr,
                    ctx.preserved_len,
                ))
            {
                let r = sc3(SYS_dup3, s as usize, d as usize, 0);
                if r < 0 {
                    fail_child(ctx, STAGE_DUP3, (-r) as i32);
                }
            }
            if let Err(e) = close_extra_fds(ctx) {
                fail_child_with_code(ctx, STAGE_CLOSE_FDS, e, 126);
            }
            if let Err(e) = write_pid_file(ctx.pid_file_path) {
                fail_child(ctx, STAGE_PID_FILE, e);
            }
            let lim = &*ctx.limits;
            let nofile = lim.max_open_files.map(|mf| {
                let mut cur = [0u64; 2];
                #[allow(clippy::unnecessary_cast)]
                if prlimit64(RLIMIT_NOFILE as u32, null(), &mut cur) == 0 && cur[1] != RLIM_INFINITY
                {
                    mf.min(cur[1])
                } else {
                    mf
                }
            });
            #[allow(clippy::unnecessary_cast)]
            for (res, val) in [
                (RLIMIT_NOFILE as u32, nofile),
                (RLIMIT_FSIZE as u32, lim.max_file_size),
                (RLIMIT_AS as u32, lim.max_memory),
                (RLIMIT_CPU as u32, lim.max_cpu_time),
            ] {
                if let Some(v) = val {
                    let r = prlimit64(res, &[v, v], null_mut());
                    if r < 0 {
                        fail_child(ctx, STAGE_PRLIMIT, (-r) as i32);
                    }
                }
            }
            let pg = if ctx.new_session || ctx.detach {
                sc1(SYS_setsid, 0)
            } else {
                sc3(SYS_setpgid, 0, 0, 0)
            };
            if pg < 0 {
                fail_child(ctx, STAGE_PGROUP, (-pg) as i32);
            }
            if ctx.set_pdeathsig {
                let r = sc(
                    SYS_prctl,
                    [PR_SET_PDEATHSIG as usize, SIGKILL as usize, 0, 0, 0, 0],
                );
                if r < 0 {
                    fail_child(ctx, STAGE_PDEATHSIG, (-r) as i32);
                }
                if sc1(SYS_getppid, 0) as i32 != ctx.parent_pid {
                    sc1(SYS_exit, 137);
                    loop {
                        core::hint::spin_loop();
                    }
                }
            }
            if ctx.chdir_root {
                let r = sc1(SYS_chdir, c"/".as_ptr() as usize);
                if r < 0 {
                    fail_child(ctx, STAGE_CHDIR, (-r) as i32);
                }
            } else if !ctx.current_dir.is_null() {
                let r = sc1(SYS_chdir, ctx.current_dir as usize);
                if r < 0 {
                    fail_child(ctx, STAGE_CHDIR, (-r) as i32);
                }
            }
            let dfl = KernelSigAction::default();
            for sig in 1..=64usize {
                if matches!(sig as i32, SIGKILL | SIGSTOP) {
                    continue;
                }
                let reset = if sig == SIGPIPE as usize {
                    true
                } else {
                    let mut old = KernelSigAction::default();
                    let r = rt_sigaction(sig, null(), &mut old);
                    if r < 0 {
                        fail_child(ctx, STAGE_SIGNAL, (-r) as i32);
                    }
                    old.handler != SIG_DFL as u64 && old.handler != SIG_IGN as u64
                };
                if reset {
                    let r = rt_sigaction(sig, &dfl, null_mut());
                    if r < 0 {
                        fail_child(ctx, STAGE_SIGNAL, (-r) as i32);
                    }
                }
            }
            let sm = sigmask(&ctx.old_sigmask, null_mut());
            if sm < 0 {
                fail_child(ctx, STAGE_SIGNAL, (-sm) as i32);
            }
            if ctx.drop_caps
                && let Err(e) = crate::jailer::common::caps::drop_all_capabilities_raw()
            {
                fail_child_with_code(ctx, STAGE_DROP_CAPS, e, 126);
            }
            if ctx.landlock_fd >= 0
                && let Err(e) = crate::jailer::landlock::restrict_self_raw(ctx.landlock_fd)
            {
                fail_child_with_code(ctx, STAGE_LANDLOCK, e, 126);
            }
            let (mut i, mut first_eacces, mut last_err) = (0usize, 0i32, ENOENT);
            while !(*ctx.candidates.add(i)).is_null() {
                let cand = *ctx.candidates.add(i);
                let e = (-sc3(
                    SYS_execve,
                    cand as usize,
                    ctx.argv as usize,
                    ctx.envp as usize,
                )) as i32;
                last_err = e;
                if e == EACCES && first_eacces == 0 {
                    first_eacces = e;
                }
                if !matches!(e, ENOENT | ENOTDIR | EACCES | ELOOP | ENAMETOOLONG) {
                    fail_child(ctx, STAGE_EXECVE, e);
                }
                i += 1;
            }
            fail_child(
                ctx,
                STAGE_EXECVE,
                if first_eacces != 0 {
                    first_eacces
                } else {
                    last_err
                },
            );
        }
    }
}

#[cfg(all(test, any(target_arch = "x86_64", target_arch = "aarch64")))]
mod tests {
    use super::*;
    use crate::jailer::LinuxSpawnPlan;
    use crate::runtime::advanced_options::ResourceLimits;
    use crate::util::pid_file::PidFileReader;
    use std::fs::File;
    use std::os::fd::{FromRawFd, OwnedFd};
    use std::path::Path;
    use std::process::Command;

    const EMFILE_CHILD_ENV: &str = "BOXLITE_TEST_LINUX_SPAWN_EMFILE_CHILD";
    const EMFILE_TEST_NAME: &str =
        "vmm::controller::linux_spawn::tests::write_pid_file_succeeds_when_parent_fd_table_is_full";

    #[test]
    fn write_pid_file_succeeds_when_parent_fd_table_is_full() {
        if std::env::var_os(EMFILE_CHILD_ENV).is_none() {
            let exe = std::env::current_exe().expect("resolve current test binary");
            let output = Command::new(exe)
                .args(["--exact", EMFILE_TEST_NAME, "--nocapture"])
                .env(EMFILE_CHILD_ENV, "1")
                .output()
                .expect("spawn isolated test subprocess");
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                output.status.success(),
                "isolated EMFILE test subprocess failed (status={:?})\nstdout:\n{}\nstderr:\n{}",
                output.status,
                stdout,
                stderr,
            );
            assert!(
                stdout.contains("1 passed"),
                "isolated EMFILE test subprocess did not execute target test\nstdout:\n{}\nstderr:\n{}",
                stdout,
                stderr,
            );
            return;
        }

        let dir = tempfile::tempdir().expect("create tempdir");
        let stderr_file = File::create(dir.path().join("stderr.log")).expect("create stderr file");
        let pid_file_path = dir.path().join("shim.pid");

        let true_bin = if Path::new("/bin/true").exists() {
            "/bin/true"
        } else {
            "/usr/bin/true"
        };
        let plan = LinuxSpawnPlan {
            cmd: Command::new(true_bin),
            resource_limits: ResourceLimits::default(),
            pid_file_path: pid_file_path.clone(),
            preserved_fds: Vec::new(),
            detach: false,
            cgroup_dir: None,
            require_cgroup: false,
            native_landlock: false,
            landlock_ruleset_fd: None,
            clear_env: false,
            chdir_root: false,
            set_pdeathsig: false,
            new_session: false,
            unshare_ipc_uts: false,
            drop_caps: false,
        };

        // Lower soft RLIMIT_NOFILE in this isolated subprocess so we can fill the FD table
        // quickly without touching any other test in the suite.
        let mut rlim = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        assert_eq!(
            unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut rlim) },
            0,
            "getrlimit(RLIMIT_NOFILE) failed: {}",
            std::io::Error::last_os_error()
        );
        let target_soft = rlim.rlim_cur.min(128);
        let lowered = libc::rlimit {
            rlim_cur: target_soft,
            rlim_max: rlim.rlim_max,
        };
        assert_eq!(
            unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &lowered) },
            0,
            "setrlimit(RLIMIT_NOFILE) failed: {}",
            std::io::Error::last_os_error()
        );

        // Fill every remaining FD slot with unrelated CLOEXEC FDs until EMFILE.
        let mut dummy_fds: Vec<OwnedFd> = Vec::new();
        loop {
            let fd = unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
            if fd < 0 {
                let err = std::io::Error::last_os_error();
                assert_eq!(
                    err.raw_os_error(),
                    Some(libc::EMFILE),
                    "expected EMFILE while filling FD table, got: {err}"
                );
                break;
            }
            dummy_fds.push(unsafe { OwnedFd::from_raw_fd(fd) });
        }

        // Leave exactly 4 free FD slots: just enough for spawn_no_fork's parent-side setup
        // (pipe2 x2, /dev/null x1, dup_above(stderr) x1), so the child enters child_entry with
        // 0 free FD slots until close_extra_fds runs.
        assert!(
            dummy_fds.len() >= 4,
            "expected at least 4 dummy FDs, got {}",
            dummy_fds.len()
        );
        for _ in 0..4 {
            dummy_fds.pop();
        }

        let outcome = spawn_no_fork(&plan, &stderr_file);

        // Release dummy FDs before inspecting files/assertions.
        drop(dummy_fds);

        let pid = match outcome.expect(
            "spawn_no_fork must succeed when child closes extra FDs before writing pid_file",
        ) {
            NoForkOutcome::Spawned { pid, stdin_write } => {
                drop(stdin_write);
                pid
            }
            NoForkOutcome::FallbackToCommand => return,
        };

        let mut status = 0i32;
        loop {
            let ret = unsafe { libc::waitpid(pid as libc::pid_t, &mut status, 0) };
            if ret < 0 {
                if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                panic!("waitpid({pid}) failed: {}", std::io::Error::last_os_error());
            }
            break;
        }
        assert!(
            libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0,
            "expected child to exit cleanly, status={status}"
        );

        let record = PidFileReader::at(&pid_file_path)
            .read_shim()
            .expect("read and parse pid file record");
        let identity = record.identity();
        assert_eq!(identity.pid, pid);
        assert!(
            identity.start_time.is_some(),
            "expected /proc/self/stat start time to be recorded once extra FDs are closed"
        );
    }
}

#[cfg(test)]
mod cgroup_policy_tests {
    use super::{should_fallback_to_command, should_retry_without_cgroup};

    #[test]
    fn require_cgroup_disables_unconfined_retry_and_restricts_fallback_to_enosys_or_eperm() {
        for errno in [
            libc::EBADF,
            libc::EACCES,
            libc::EROFS,
            libc::ENODEV,
            libc::EOPNOTSUPP,
            libc::ENOENT,
            libc::EINVAL,
            libc::EPERM,
        ] {
            assert!(should_retry_without_cgroup(errno, false));
            assert!(!should_retry_without_cgroup(errno, true));
        }

        for errno in [libc::ENOSYS, libc::EPERM] {
            assert!(should_fallback_to_command(errno, false));
            assert!(should_fallback_to_command(errno, true));
        }
        for errno in [libc::EINVAL, libc::E2BIG] {
            assert!(should_fallback_to_command(errno, false));
            assert!(!should_fallback_to_command(errno, true));
        }
    }
}
