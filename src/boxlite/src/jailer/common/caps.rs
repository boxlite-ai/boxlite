// Copyright 2025 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! Raw Linux capability dropping utilities (async-signal-safe, zero libc/TLS/GOT).
//!
//! Designed to run inside both `pre_exec` hooks and `clone3(CLONE_VM | CLONE_VFORK)`
//! children immediately before `landlock_restrict_self` and `execve`. Because
//! `CLONE_VM | CLONE_VFORK` shares memory with the parent until `execve`, this
//! module uses direct inline-assembly syscalls and never touches libc wrappers,
//! `__errno_location()`, TLS, or the GOT.

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
const LINUX_CAPABILITY_VERSION_3: u32 = 0x2008_0522;
#[cfg(any(test, target_arch = "x86_64", target_arch = "aarch64"))]
const CAP_SETPCAP: u32 = 8;

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
const PR_CAPBSET_DROP: usize = 24;
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
const PR_SET_NO_NEW_PRIVS: usize = 38;
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
const PR_CAP_AMBIENT: usize = 47;
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
const PR_CAP_AMBIENT_CLEAR_ALL: usize = 4;

#[cfg(target_arch = "x86_64")]
const SYS_CAPGET: usize = 125;
#[cfg(target_arch = "x86_64")]
const SYS_CAPSET: usize = 126;
#[cfg(target_arch = "x86_64")]
const SYS_PRCTL: usize = 157;

#[cfg(target_arch = "aarch64")]
const SYS_CAPGET: usize = 90;
#[cfg(target_arch = "aarch64")]
const SYS_CAPSET: usize = 91;
#[cfg(target_arch = "aarch64")]
const SYS_PRCTL: usize = 167;

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[repr(C)]
struct CapUserHeader {
    version: u32,
    pid: i32,
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CapUserData {
    effective: u32,
    permitted: u32,
    inheritable: u32,
}

#[cfg(target_arch = "x86_64")]
#[inline(always)]
unsafe fn raw_syscall(
    nr: usize,
    a0: usize,
    a1: usize,
    a2: usize,
    a3: usize,
    a4: usize,
    a5: usize,
) -> isize {
    let ret: isize;
    unsafe {
        core::arch::asm!(
            "syscall",
            inlateout("rax") nr => ret,
            in("rdi") a0,
            in("rsi") a1,
            in("rdx") a2,
            in("r10") a3,
            in("r8") a4,
            in("r9") a5,
            out("rcx") _,
            out("r11") _,
            options(nostack),
        );
    }
    ret
}

#[cfg(target_arch = "aarch64")]
#[inline(always)]
unsafe fn raw_syscall(
    nr: usize,
    a0: usize,
    a1: usize,
    a2: usize,
    a3: usize,
    a4: usize,
    a5: usize,
) -> isize {
    let ret: isize;
    unsafe {
        core::arch::asm!(
            "svc #0",
            in("x8") nr,
            inlateout("x0") a0 => ret,
            in("x1") a1,
            in("x2") a2,
            in("x3") a3,
            in("x4") a4,
            in("x5") a5,
            options(nostack),
        );
    }
    ret
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[inline(always)]
unsafe fn raw_syscall2(nr: usize, a0: usize, a1: usize) -> isize {
    unsafe { raw_syscall(nr, a0, a1, 0, 0, 0, 0) }
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[inline(always)]
unsafe fn raw_syscall5(nr: usize, a0: usize, a1: usize, a2: usize, a3: usize, a4: usize) -> isize {
    unsafe { raw_syscall(nr, a0, a1, a2, a3, a4, 0) }
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[inline(always)]
fn raw_neg_errno(ret: isize) -> i32 {
    if (-4095..0).contains(&ret) {
        (-ret) as i32
    } else {
        libc::EIO
    }
}

/// Drop all Linux capabilities for the calling thread and lock `PR_SET_NO_NEW_PRIVS`.
///
/// Executes strictly in order using raw inline-assembly syscalls only (zero libc,
/// TLS, or GOT access):
/// 1. `capget(V3, pid=0)` to read the current effective set and check `CAP_SETPCAP`.
/// 2. `prctl(PR_CAPBSET_DROP, cap, 0, 0, 0)` for `cap = 0..=63`:
///    - `0` continues;
///    - `-EINVAL` stops (passed the kernel's `CAP_LAST_CAP`);
///    - `-EPERM` stops only when the caller lacked `CAP_SETPCAP`; if `CAP_SETPCAP`
///      was effective, fails closed with `Err(EPERM)`.
/// 3. `prctl(PR_CAP_AMBIENT, PR_CAP_AMBIENT_CLEAR_ALL, 0, 0, 0)` (tolerates only `-EINVAL`).
/// 4. `capset(V3, pid=0, zeroed)` to clear effective, permitted, and inheritable sets.
/// 5. `prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0)` to irreversibly block privilege gain.
///
/// # Safety
///
/// Must only be called when dropping privileges is intended (typically in a child
/// process right before `landlock_restrict_self` and `execve`). Irreversible.
///
/// # Returns
///
/// `Ok(())` on success, or `Err(errno)` (positive Linux errno) on failure.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
pub unsafe fn drop_all_capabilities_raw() -> Result<(), i32> {
    let mut header = CapUserHeader {
        version: LINUX_CAPABILITY_VERSION_3,
        pid: 0,
    };

    // 1. Read current capabilities to determine whether CAP_SETPCAP is effective.
    let mut current = [CapUserData::default(); 2];
    let ret = unsafe {
        raw_syscall2(
            SYS_CAPGET,
            (&mut header as *mut CapUserHeader) as usize,
            current.as_mut_ptr() as usize,
        )
    };
    if ret != 0 {
        return Err(raw_neg_errno(ret));
    }
    let has_setpcap = (current[0].effective & (1u32 << CAP_SETPCAP)) != 0;

    // 2. Drop the bounding set before clearing effective caps (requires CAP_SETPCAP).
    for cap in 0..=63usize {
        let ret = unsafe { raw_syscall5(SYS_PRCTL, PR_CAPBSET_DROP, cap, 0, 0, 0) };
        if ret == 0 {
            continue;
        }
        if ret == -(libc::EINVAL as isize) {
            break;
        }
        if ret == -(libc::EPERM as isize) && !has_setpcap {
            break;
        }
        return Err(raw_neg_errno(ret));
    }

    // 3. Clear the ambient capability set (only -EINVAL is tolerated for older kernels).
    let ret = unsafe { raw_syscall5(SYS_PRCTL, PR_CAP_AMBIENT, PR_CAP_AMBIENT_CLEAR_ALL, 0, 0, 0) };
    if ret != 0 && ret != -(libc::EINVAL as isize) {
        return Err(raw_neg_errno(ret));
    }

    // 4. Clear effective, permitted, and inheritable sets.
    let zeroed = [CapUserData::default(); 2];
    let ret = unsafe {
        raw_syscall2(
            SYS_CAPSET,
            (&header as *const CapUserHeader) as usize,
            zeroed.as_ptr() as usize,
        )
    };
    if ret != 0 {
        return Err(raw_neg_errno(ret));
    }

    // 5. Lock NO_NEW_PRIVS so setuid/file-cap binaries cannot regain privileges.
    let ret = unsafe { raw_syscall5(SYS_PRCTL, PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) };
    if ret != 0 {
        return Err(raw_neg_errno(ret));
    }

    Ok(())
}

/// Fail-closed fallback on unsupported Linux architectures.
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
pub unsafe fn drop_all_capabilities_raw() -> Result<(), i32> {
    Err(libc::ENOSYS)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status_field<'a>(status: &'a str, key: &str) -> &'a str {
        status
            .lines()
            .find_map(|line| line.strip_prefix(key).map(str::trim))
            .unwrap_or_else(|| panic!("missing {key} in /proc/self/status:\n{status}"))
    }

    fn write_all_raw(fd: i32, data: &[u8]) -> bool {
        let mut written = 0usize;
        while written < data.len() {
            let n =
                unsafe { libc::write(fd, data[written..].as_ptr().cast(), data.len() - written) };
            if n < 0 {
                let errno = unsafe { *libc::__errno_location() };
                if errno == libc::EINTR {
                    continue;
                }
                return false;
            }
            if n == 0 {
                return false;
            }
            written += n as usize;
        }
        true
    }

    fn read_all_fd(fd: i32) -> Vec<u8> {
        let mut out = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n < 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                panic!("read from child pipe failed: {err}");
            }
            if n == 0 {
                break;
            }
            out.extend_from_slice(&buf[..n as usize]);
        }
        out
    }

    #[test]
    fn test_drop_all_capabilities_raw_zeroes_caps_and_sets_nnp() {
        let parent_status =
            std::fs::read_to_string("/proc/self/status").expect("read parent /proc/self/status");
        let parent_cap_eff =
            u64::from_str_radix(status_field(&parent_status, "CapEff:"), 16).expect("parse CapEff");
        let parent_has_setpcap = (parent_cap_eff & (1u64 << CAP_SETPCAP)) != 0;

        let mut fds = [0i32; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0, "pipe failed");
        let (read_fd, write_fd) = (fds[0], fds[1]);

        let pid = unsafe { libc::fork() };
        assert!(pid >= 0, "fork failed");

        if pid == 0 {
            unsafe { libc::close(read_fd) };
            if let Err(errno) = unsafe { drop_all_capabilities_raw() } {
                let _ = write_all_raw(write_fd, &errno.to_ne_bytes());
                unsafe { libc::close(write_fd) };
                unsafe { libc::_exit(10) };
            }

            let status_fd = unsafe {
                libc::open(
                    c"/proc/self/status".as_ptr(),
                    libc::O_RDONLY | libc::O_CLOEXEC,
                )
            };
            if status_fd < 0 {
                unsafe { libc::close(write_fd) };
                unsafe { libc::_exit(11) };
            }

            let mut buf = [0u8; 8192];
            let mut total = 0usize;
            loop {
                if total == buf.len() {
                    break;
                }
                let n = unsafe {
                    libc::read(
                        status_fd,
                        buf[total..].as_mut_ptr().cast(),
                        buf.len() - total,
                    )
                };
                if n < 0 {
                    let errno = unsafe { *libc::__errno_location() };
                    if errno == libc::EINTR {
                        continue;
                    }
                    unsafe { libc::close(status_fd) };
                    unsafe { libc::close(write_fd) };
                    unsafe { libc::_exit(12) };
                }
                if n == 0 {
                    break;
                }
                total += n as usize;
            }
            unsafe { libc::close(status_fd) };

            let ok = write_all_raw(write_fd, &buf[..total]);
            unsafe { libc::close(write_fd) };
            unsafe { libc::_exit(if ok { 0 } else { 13 }) };
        }

        unsafe { libc::close(write_fd) };
        let child_bytes = read_all_fd(read_fd);
        unsafe { libc::close(read_fd) };

        let mut wait_status = 0i32;
        assert_eq!(
            unsafe { libc::waitpid(pid, &mut wait_status, 0) },
            pid,
            "waitpid failed"
        );
        assert!(
            libc::WIFEXITED(wait_status),
            "child did not exit normally (status={wait_status})"
        );
        let exit_code = libc::WEXITSTATUS(wait_status);
        if exit_code == 10 && child_bytes.len() == 4 {
            let errno = i32::from_ne_bytes(child_bytes.try_into().unwrap());
            panic!(
                "drop_all_capabilities_raw failed in child with errno {errno} ({})",
                std::io::Error::from_raw_os_error(errno)
            );
        }
        assert_eq!(exit_code, 0, "child failed with exit code {exit_code}");

        let child_status =
            std::str::from_utf8(&child_bytes).expect("child /proc/self/status is valid utf-8");

        assert_eq!(status_field(child_status, "CapEff:"), "0000000000000000");
        assert_eq!(status_field(child_status, "CapPrm:"), "0000000000000000");
        assert_eq!(status_field(child_status, "CapInh:"), "0000000000000000");
        assert_eq!(status_field(child_status, "CapAmb:"), "0000000000000000");
        assert_eq!(status_field(child_status, "NoNewPrivs:"), "1");

        if parent_has_setpcap {
            assert_eq!(
                status_field(child_status, "CapBnd:"),
                "0000000000000000",
                "CapBnd must be zeroed when caller holds CAP_SETPCAP"
            );
        }
    }
}
