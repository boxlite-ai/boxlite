//! Regression coverage for the syscalls the virtio-fs backend issues in the
//! VMM seccomp allowlist.

#![cfg(target_os = "linux")]

use boxlite::jailer::seccomp::{SeccompRole, apply_filter, deserialize_binary, get_filter};

const PROFILE_NAMES: [&str; 4] = [
    "aarch64-unknown-linux-gnu.json",
    "aarch64-unknown-linux-musl.json",
    "x86_64-unknown-linux-gnu.json",
    "x86_64-unknown-linux-musl.json",
];

/// Calls every profile allows for the virtio-fs backend.
const SHARED_CALLS: [(&str, libc::c_long); 3] = [
    ("renameat2", libc::SYS_renameat2),
    ("mknodat", libc::SYS_mknodat),
    ("syncfs", libc::SYS_syncfs),
];

/// Every syscall the virtio-fs backend issues while serving a guest request.
/// The x86_64 profiles allow all of them; the VMM filter traps anything else
/// with SIGSYS, which kills the Box. The backend's ACCESS check calls
/// `faccessat(AT_EACCESS)`, which libc serves through `faccessat2`.
const PASSTHROUGH_SYSCALLS: [(&str, libc::c_long); 40] = [
    ("capget", libc::SYS_capget),
    ("capset", libc::SYS_capset),
    ("close", libc::SYS_close),
    ("copy_file_range", libc::SYS_copy_file_range),
    ("faccessat2", libc::SYS_faccessat2),
    ("fallocate", libc::SYS_fallocate),
    ("fchmod", libc::SYS_fchmod),
    ("fchmodat", libc::SYS_fchmodat),
    ("fchownat", libc::SYS_fchownat),
    ("fcntl", libc::SYS_fcntl),
    ("fdatasync", libc::SYS_fdatasync),
    ("fgetxattr", libc::SYS_fgetxattr),
    ("flistxattr", libc::SYS_flistxattr),
    ("fstat", libc::SYS_fstat),
    ("fstatfs", libc::SYS_fstatfs),
    ("fsync", libc::SYS_fsync),
    ("ftruncate", libc::SYS_ftruncate),
    ("getdents64", libc::SYS_getdents64),
    ("getegid", libc::SYS_getegid),
    ("geteuid", libc::SYS_geteuid),
    ("getgid", libc::SYS_getgid),
    ("getuid", libc::SYS_getuid),
    ("getxattr", libc::SYS_getxattr),
    ("linkat", libc::SYS_linkat),
    ("lseek", libc::SYS_lseek),
    ("mkdirat", libc::SYS_mkdirat),
    ("mknodat", libc::SYS_mknodat),
    ("openat", libc::SYS_openat),
    ("openat2", libc::SYS_openat2),
    ("pread64", libc::SYS_pread64),
    ("pwrite64", libc::SYS_pwrite64),
    ("readlinkat", libc::SYS_readlinkat),
    ("removexattr", libc::SYS_removexattr),
    ("renameat2", libc::SYS_renameat2),
    ("setxattr", libc::SYS_setxattr),
    ("statx", libc::SYS_statx),
    ("symlinkat", libc::SYS_symlinkat),
    ("syncfs", libc::SYS_syncfs),
    ("unlinkat", libc::SYS_unlinkat),
    ("utimensat", libc::SYS_utimensat),
];

/// Runs `call` in a forked child under the filter and fails with `name` when
/// the child dies instead of returning.
fn survives_the_filter(vmm_filter: &[u64], name: &str, call: impl FnOnce()) {
    // fork() so a SIGSYS from the `trap` default action kills only the child.
    let pid = unsafe { libc::fork() };
    assert!(pid >= 0, "fork failed");
    if pid == 0 {
        if apply_filter(vmm_filter).is_err() {
            unsafe { libc::_exit(2) };
        }
        call();
        unsafe { libc::_exit(0) };
    }

    let mut status = 0;
    loop {
        let waited = unsafe { libc::waitpid(pid, &mut status, 0) };
        if waited == pid {
            break;
        }
        // waitpid returns -1/EINTR if a signal lands in the parent test
        // thread; retry, but surface any other failure.
        assert!(
            waited == -1 && unsafe { *libc::__errno_location() } == libc::EINTR,
            "waitpid failed: {}",
            std::io::Error::last_os_error()
        );
    }
    assert!(
        libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0,
        "{name} is trapped by the VMM filter (SIGSYS=31): status {status}"
    );
}

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
#[test]
fn test_vmm_filter_allows_virtio_fs_syscalls() {
    use std::os::fd::AsRawFd;

    let bytes = include_bytes!(concat!(env!("OUT_DIR"), "/seccomp_filter.bpf"));
    let filters = deserialize_binary(&bytes[..]).expect("deserialize embedded filter");
    let vmm_filter = get_filter(&filters, SeccompRole::Vmm).expect("vmm filter present");
    let scratch = tempfile::tempdir().unwrap();
    let file = std::fs::File::create(scratch.path().join("probe")).unwrap();
    let fd = file.as_raw_fd();

    // ARM64 coverage is incomplete; its runtime probe checks the shared calls.
    let probed: &[(&str, libc::c_long)] = if cfg!(target_arch = "x86_64") {
        &PASSTHROUGH_SYSCALLS
    } else {
        &SHARED_CALLS
    };
    // The raw syscall numbers are the exact operations that reach the
    // seccomp-filtered VMM process, whatever wrapper the libc offers.
    for &(name, number) in probed {
        // An allowed syscall answers an errno for this descriptor used as
        // every argument; a trapped one never returns.
        survives_the_filter(vmm_filter, name, || {
            // SAFETY: the call only touches a descriptor owned by the test.
            unsafe {
                libc::syscall(number, fd, fd, fd, fd, fd, fd);
            }
        });
    }
    if cfg!(target_arch = "x86_64") {
        // The backend checks ACCESS through faccessat(AT_EACCESS), and libc
        // serves that call through faccessat2, not faccessat.
        survives_the_filter(vmm_filter, "libc faccessat(AT_EACCESS)", || {
            // SAFETY: the call only touches a descriptor owned by the test.
            unsafe {
                libc::faccessat(fd, c"".as_ptr(), libc::R_OK, libc::AT_EACCESS);
            }
        });
    }
}

#[test]
fn test_linux_vmm_profiles_allow_virtio_fs_syscalls() {
    use std::path::Path;

    // CI does not run host tests on every musl target. Keep the source
    // profile contract explicit so a target cannot silently regress.
    for profile_name in PROFILE_NAMES {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("resources/seccomp")
            .join(profile_name);
        let profile: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(&path)
                .unwrap_or_else(|error| panic!("failed to read {}: {error}", path.display())),
        )
        .unwrap_or_else(|error| panic!("failed to parse {}: {error}", path.display()));
        let allowed: Vec<&str> = profile["vmm"]["filter"]
            .as_array()
            .expect("vmm filter is an array")
            .iter()
            .filter_map(|entry| entry["syscall"].as_str())
            .collect();
        let mut required: Vec<&str> = SHARED_CALLS.iter().map(|(name, _)| *name).collect();
        if profile_name.starts_with("x86_64") {
            required.extend(PASSTHROUGH_SYSCALLS.iter().map(|(name, _)| *name));
        }
        for syscall in required {
            assert!(
                allowed.contains(&syscall),
                "{} must allow {} for virtio-fs",
                path.display(),
                syscall
            );
        }
    }
}
