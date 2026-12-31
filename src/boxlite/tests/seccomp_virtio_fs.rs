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
const SHARED_CALLS: [(&str, libc::c_long); 2] = [
    ("renameat2", libc::SYS_renameat2),
    ("mknodat", libc::SYS_mknodat),
];

/// Every syscall the virtio-fs backend issues while serving a guest request.
/// The x86_64 profiles allow all of them; the VMM filter traps anything else
/// with SIGSYS, which kills the Box. The backend's ACCESS check calls
/// `SYS_faccessat2(..., AT_EACCESS)` directly.
const PASSTHROUGH_SYSCALLS: [(&str, libc::c_long); 39] = [
    ("capget", libc::SYS_capget),
    ("capset", libc::SYS_capset),
    ("close", libc::SYS_close),
    ("copy_file_range", libc::SYS_copy_file_range),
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

/// Runs `call` in a forked child under the filter and returns its wait status.
fn filter_status(vmm_filter: &[u64], call: impl FnOnce()) -> i32 {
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
    status
}

/// Fails with `name` when the filtered child dies instead of returning.
fn survives_the_filter(filter: &[u64], name: &str, call: impl FnOnce()) {
    let status = filter_status(filter, call);
    assert!(
        libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0,
        "{name} is trapped by the seccomp filter (SIGSYS=31): status {status}"
    );
}

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
#[test]
fn test_vmm_filter_allows_virtio_fs_syscalls() {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::PermissionsExt;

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
        file.set_permissions(std::fs::Permissions::from_mode(0o700))
            .unwrap();
        let proc_fds = std::fs::File::open("/proc/self/fd").unwrap();
        let name = std::ffi::CString::new(fd.to_string()).unwrap();
        for mode in 0..=(libc::R_OK | libc::W_OK | libc::X_OK) {
            survives_the_filter(vmm_filter, "faccessat2(AT_EACCESS)", || {
                // SAFETY: the directory and name address the owned scratch file.
                let result = unsafe {
                    libc::syscall(
                        libc::SYS_faccessat2,
                        proc_fds.as_raw_fd(),
                        name.as_ptr(),
                        mode,
                        libc::AT_EACCESS,
                    )
                };
                if result != 0 {
                    unsafe { libc::_exit(3) };
                }
            });
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[test]
fn test_vmm_filter_rejects_unsupported_access_arguments() {
    let bytes = include_bytes!(concat!(env!("OUT_DIR"), "/seccomp_filter.bpf"));
    let filters = deserialize_binary(&bytes[..]).expect("deserialize embedded filter");
    let vmm_filter = get_filter(&filters, SeccompRole::Vmm).expect("vmm filter present");
    for (mode, flags) in [
        (libc::R_OK, 0),
        (libc::R_OK, libc::AT_EACCESS | libc::AT_SYMLINK_NOFOLLOW),
        (8, libc::AT_EACCESS),
        (-1, libc::AT_EACCESS),
    ] {
        let status = filter_status(vmm_filter, || {
            // SAFETY: the path is a valid string; the filter must reject the scalars.
            unsafe {
                libc::syscall(
                    libc::SYS_faccessat2,
                    libc::AT_FDCWD,
                    c".".as_ptr(),
                    mode,
                    flags,
                );
            }
        });
        assert!(
            libc::WIFSIGNALED(status) && libc::WTERMSIG(status) == libc::SIGSYS,
            "faccessat2 mode={mode} flags={flags} must trap: status {status}"
        );
    }
    // Plain faccessat must also be trapped so callers cannot bypass faccessat2 bounds.
    let status = filter_status(vmm_filter, || {
        // SAFETY: the path is valid; the filter must trap SYS_faccessat.
        unsafe {
            libc::syscall(
                libc::SYS_faccessat,
                libc::AT_FDCWD,
                c".".as_ptr(),
                libc::R_OK,
            );
        }
    });
    assert!(
        libc::WIFSIGNALED(status) && libc::WTERMSIG(status) == libc::SIGSYS,
        "plain faccessat must trap: status {status}"
    );
}

#[cfg(target_arch = "x86_64")]
#[test]
fn test_vmm_filter_allows_only_append_pwritev2() {
    use std::io::Write;
    use std::os::fd::AsRawFd;

    let bytes = include_bytes!(concat!(env!("OUT_DIR"), "/seccomp_filter.bpf"));
    let filters = deserialize_binary(&bytes[..]).expect("deserialize embedded filter");
    let vmm_filter = get_filter(&filters, SeccompRole::Vmm).expect("vmm filter present");
    let scratch = tempfile::tempdir().unwrap();
    let path = scratch.path().join("append");
    let mut file = std::fs::File::create(&path).unwrap();
    file.write_all(b"before").unwrap();
    let parts: [&[u8]; 2] = [b"-", b"after"];
    let iovecs = parts.map(|part| libc::iovec {
        iov_base: part.as_ptr().cast_mut().cast(),
        iov_len: part.len(),
    });
    survives_the_filter(vmm_filter, "pwritev2(RWF_APPEND)", || {
        // SAFETY: both immutable buffers and the owned descriptor outlive the call.
        let written = unsafe {
            libc::syscall(
                libc::SYS_pwritev2,
                file.as_raw_fd(),
                iovecs.as_ptr(),
                iovecs.len(),
                0 as libc::c_long,
                0 as libc::c_long,
                libc::RWF_APPEND as libc::c_long,
            )
        };
        if written != 6 {
            unsafe { libc::_exit(3) };
        }
    });
    assert_eq!(std::fs::read(&path).unwrap(), b"before-after");
    for flags in [0, libc::RWF_DSYNC, libc::RWF_APPEND | libc::RWF_DSYNC] {
        let status = filter_status(vmm_filter, || {
            // SAFETY: arguments are valid; the installed filter rejects the flags.
            unsafe {
                libc::syscall(
                    libc::SYS_pwritev2,
                    file.as_raw_fd(),
                    iovecs.as_ptr(),
                    iovecs.len(),
                    0 as libc::c_long,
                    0 as libc::c_long,
                    flags as libc::c_long,
                );
            }
        });
        assert!(
            libc::WIFSIGNALED(status) && libc::WTERMSIG(status) == libc::SIGSYS,
            "pwritev2 flags={flags} must trap: status {status}"
        );
    }
    assert_eq!(std::fs::read(&path).unwrap(), b"before-after");
}

#[cfg(target_arch = "x86_64")]
#[test]
fn test_vcpu_filter_allows_kvm_register_ioctls() {
    let bytes = include_bytes!(concat!(env!("OUT_DIR"), "/seccomp_filter.bpf"));
    let filters = deserialize_binary(&bytes[..]).expect("deserialize embedded filter");
    let vcpu_filter = get_filter(&filters, SeccompRole::Vcpu).expect("vcpu filter present");
    for (name, request) in [
        ("KVM_GET_ONE_REG", 0x4010_aeab_u64),
        ("KVM_SET_ONE_REG", 0x4010_aeac_u64),
        ("KVM_GET_REG_LIST", 0xc008_aeb0_u64),
    ] {
        let mut value = 0u64;
        survives_the_filter(vcpu_filter, name, || {
            // SAFETY: the ioctl only reads the pointer after finding a valid fd;
            // fd -1 makes an allowed call return EBADF without touching it.
            let result = unsafe {
                libc::syscall(
                    libc::SYS_ioctl,
                    -1 as libc::c_long,
                    request as libc::c_long,
                    &mut value as *mut u64,
                )
            };
            if result != -1 {
                unsafe { libc::_exit(3) };
            }
        });
    }
}

#[test]
fn test_x86_linux_vcpu_profiles_allow_kvm_register_ioctls() {
    use std::path::Path;

    for profile_name in PROFILE_NAMES {
        if !profile_name.starts_with("x86_64") {
            continue;
        }
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("resources/seccomp")
            .join(profile_name);
        let profile: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(&path)
                .unwrap_or_else(|error| panic!("failed to read {}: {error}", path.display())),
        )
        .unwrap_or_else(|error| panic!("failed to parse {}: {error}", path.display()));
        let rules = profile["vcpu"]["filter"]
            .as_array()
            .expect("vcpu filter is an array");
        for (comment, val) in [
            ("KVM_GET_ONE_REG", 0x4010_aeab_u64),
            ("KVM_SET_ONE_REG", 0x4010_aeac),
            ("KVM_GET_REG_LIST", 0xc008_aeb0),
        ] {
            let rule = rules
                .iter()
                .find(|rule| {
                    rule["syscall"] == "ioctl" && rule["args"][0]["val"].as_u64() == Some(val)
                })
                .unwrap_or_else(|| panic!("{profile_name}: vcpu filter must allow {comment}"));
            assert_eq!(
                rule["args"],
                serde_json::json!([{
                    "index": 1,
                    "type": "dword",
                    "op": "eq",
                    "val": val,
                    "comment": comment
                }]),
                "{profile_name}: {comment} rule"
            );
        }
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
            required.push("faccessat2");
            required.push("pwritev2");
            let append_rules: Vec<_> = profile["vmm"]["filter"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|rule| rule["syscall"] == "pwritev2")
                .collect();
            assert_eq!(
                append_rules.len(),
                1,
                "{profile_name}: one append-only rule"
            );
            assert_eq!(
                append_rules[0]["args"],
                serde_json::json!([
                    {"index": 5, "type": "dword", "op": "eq", "val": 16}
                ]),
                "{profile_name}: pwritev2 requires exactly RWF_APPEND"
            );
            for rule in profile["vmm"]["filter"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|rule| rule["syscall"] == "faccessat2")
            {
                let args = rule["args"].as_array().expect("faccessat2 requires bounds");
                for condition in [
                    serde_json::json!({"index": 3, "type": "dword", "op": "eq", "val": 512}),
                    serde_json::json!({"index": 2, "type": "dword", "op": "le", "val": 7}),
                ] {
                    assert!(
                        args.contains(&condition),
                        "{profile_name}: missing {condition}"
                    );
                }
            }
            assert!(
                !allowed.contains(&"faccessat"),
                "{profile_name}: unconstrained faccessat must not bypass faccessat2"
            );
        } else {
            assert!(
                !allowed.contains(&"syncfs"),
                "{profile_name}: ARM has no host SYNCFS consumer"
            );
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
