//! Regression coverage for the syscalls the virtio-fs backend issues in the
//! VMM seccomp allowlist.

#![cfg(target_os = "linux")]

use boxlite::jailer::seccomp::{
    BPF_MAX_LEN, SeccompRole, apply_filter, deserialize_binary, get_filter,
};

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
fn survives_the_filter(vmm_filter: &[u64], name: &str, call: impl FnOnce()) {
    let status = filter_status(vmm_filter, call);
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
        // every argument; a trapped one never returns. `fcntl` enforces a
        // command allowlist on arg1, so pass a valid command (`F_GETFD`)
        // instead of the arbitrary test descriptor number.
        survives_the_filter(vmm_filter, name, || {
            // SAFETY: the call only touches a descriptor owned by the test.
            unsafe {
                if number == libc::SYS_fcntl {
                    libc::syscall(libc::SYS_fcntl, fd, libc::F_GETFD, 0);
                } else {
                    libc::syscall(number, fd, fd, fd, fd, fd, fd);
                }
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

fn load_profile(profile_name: &str) -> serde_json::Value {
    use std::path::Path;

    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("resources/seccomp")
        .join(profile_name);
    serde_json::from_str(
        &std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("failed to read {}: {error}", path.display())),
    )
    .unwrap_or_else(|error| panic!("failed to parse {}: {error}", path.display()))
}

fn socket_domain_rules(section: &serde_json::Value, profile_name: &str, role: &str) -> Vec<u64> {
    let mut domains = Vec::new();
    for rule in section["filter"]
        .as_array()
        .unwrap_or_else(|| panic!("{profile_name}/{role}: filter must be an array"))
        .iter()
        .filter(|rule| rule["syscall"] == "socket")
    {
        let args = rule["args"]
            .as_array()
            .unwrap_or_else(|| panic!("{profile_name}/{role}: socket must restrict arg0"));
        assert_eq!(
            args.len(),
            1,
            "{profile_name}/{role}: socket rule must match only domain arg0: {rule}"
        );
        let cond = &args[0];
        assert_eq!(cond["index"], 0, "{profile_name}/{role}: socket index 0");
        assert_eq!(cond["type"], "dword", "{profile_name}/{role}: socket dword");
        assert_eq!(
            cond["op"], "eq",
            "{profile_name}/{role}: socket must use eq, not catch-all: {cond}"
        );
        domains.push(
            cond["val"]
                .as_u64()
                .unwrap_or_else(|| panic!("{profile_name}/{role}: socket val must be integer")),
        );
    }
    domains.sort_unstable();
    domains
}

#[test]
fn test_all_profiles_define_vmm_and_vmm_net_policies() {
    const HIGH_RISK_SYSCALLS: &[&str] = &[
        "ptrace",
        "mount",
        "umount2",
        "pivot_root",
        "kexec_load",
        "kexec_file_load",
        "init_module",
        "finit_module",
        "delete_module",
        "bpf",
        "unshare",
        "setns",
        "personality",
        "reboot",
        "seccomp",
        "perf_event_open",
        "userfaultfd",
        "process_vm_readv",
        "process_vm_writev",
        "execve",
        "execveat",
        "io_uring_setup",
        "io_uring_register",
        "io_uring_enter",
    ];
    const ALLOWED_PRCTL_OPS: &[u64] = &[3, 15, 16, 29, 30, 39, 0x5356_4d41];
    const VMM_NET_REQUIRED: &[&str] = &["splice", "sendmmsg", "recvmmsg", "getrlimit", "ppoll"];
    const X86_ONLY_SYSCALLS: &[&str] = &["open", "stat", "poll", "dup2", "time", "arch_prctl"];

    for profile_name in PROFILE_NAMES {
        let profile = load_profile(profile_name);
        if profile_name == "x86_64-unknown-linux-musl.json" {
            assert!(
                profile.get("gvproxy").is_none(),
                "{profile_name}: dead gvproxy section must be removed"
            );
        }

        for role in ["vmm", "vmm_net"] {
            let section = profile
                .get(role)
                .unwrap_or_else(|| panic!("{profile_name}: missing {role} section"));
            assert_eq!(
                section["default_action"], "trap",
                "{profile_name}/{role}: default_action must be trap"
            );
            assert_eq!(
                section["filter_action"], "allow",
                "{profile_name}/{role}: filter_action must be allow"
            );

            let rules = section["filter"].as_array().expect("filter is an array");
            let allowed: Vec<&str> = rules
                .iter()
                .filter_map(|entry| entry["syscall"].as_str())
                .collect();

            for forbidden in HIGH_RISK_SYSCALLS {
                assert!(
                    !allowed.contains(forbidden),
                    "{profile_name}/{role}: must not allow high-risk syscall {forbidden}"
                );
            }

            // prctl must be restricted to the safe arg0 allowlist (blocking PR_SET_DUMPABLE=4).
            let prctl_rules: Vec<_> = rules.iter().filter(|r| r["syscall"] == "prctl").collect();
            assert!(
                !prctl_rules.is_empty(),
                "{profile_name}/{role}: missing prctl rules"
            );
            let mut prctl_ops = Vec::new();
            for rule in prctl_rules {
                let args = rule["args"]
                    .as_array()
                    .unwrap_or_else(|| panic!("{profile_name}/{role}: prctl must restrict arg0"));
                assert_eq!(
                    args.len(),
                    1,
                    "{profile_name}/{role}: prctl rule must match arg0: {rule}"
                );
                let cond = &args[0];
                assert_eq!(cond["index"], 0);
                assert_eq!(cond["type"], "dword");
                assert_eq!(cond["op"], "eq");
                let op = cond["val"].as_u64().expect("prctl val must be integer");
                assert_ne!(
                    op, 4,
                    "{profile_name}/{role}: prctl must not allow PR_SET_DUMPABLE (4)"
                );
                prctl_ops.push(op);
            }
            prctl_ops.sort_unstable();
            assert_eq!(
                prctl_ops, ALLOWED_PRCTL_OPS,
                "{profile_name}/{role}: prctl allowlist mismatch"
            );

            if profile_name.contains("musl") {
                let mut tkill_sigs = Vec::new();
                for rule in rules.iter().filter(|r| r["syscall"] == "tkill") {
                    let args = rule["args"].as_array().unwrap_or_else(|| {
                        panic!("{profile_name}/{role}: tkill must restrict arg1")
                    });
                    for cond in args {
                        if cond["index"] == 1 && cond["op"] == "eq" {
                            tkill_sigs.push(cond["val"].as_u64().expect("tkill sig integer"));
                        }
                    }
                }
                for required_sig in [6u64, 15, 31, 35] {
                    assert!(
                        tkill_sigs.contains(&required_sig),
                        "{profile_name}/{role}: musl tkill must allow signal {required_sig}"
                    );
                }
            }

            // No profile may contain tautological `ge 0` catch-all conditions.
            for rule in rules {
                if let Some(args) = rule["args"].as_array() {
                    for cond in args {
                        assert!(
                            !(cond["op"] == "ge" && cond["val"] == 0),
                            "{profile_name}/{role}: must not contain tautological ge 0 rule: {rule}"
                        );
                    }
                }
            }

            // accept4 must match only the explicit safe flag combinations.
            let mut accept4_flags = Vec::new();
            for rule in rules.iter().filter(|r| r["syscall"] == "accept4") {
                let args = rule["args"]
                    .as_array()
                    .unwrap_or_else(|| panic!("{profile_name}/{role}: accept4 must restrict arg3"));
                assert_eq!(args.len(), 1, "{profile_name}/{role}: accept4 rule: {rule}");
                let cond = &args[0];
                assert_eq!(cond["index"], 3);
                assert_eq!(cond["type"], "dword");
                assert_eq!(cond["op"], "eq");
                accept4_flags.push(cond["val"].as_u64().expect("accept4 val integer"));
            }
            accept4_flags.sort_unstable();
            assert_eq!(
                accept4_flags,
                vec![0, 2048, 524288, 526336],
                "{profile_name}/{role}: accept4 flag allowlist mismatch"
            );

            // fcntl must match only the explicit safe command allowlist.
            const ALLOWED_FCNTL_CMDS: &[u64] =
                &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 36, 37, 38, 1030, 1033, 1034];
            let mut fcntl_cmds = Vec::new();
            for rule in rules.iter().filter(|r| r["syscall"] == "fcntl") {
                let args = rule["args"]
                    .as_array()
                    .unwrap_or_else(|| panic!("{profile_name}/{role}: fcntl must restrict arg1"));
                assert_eq!(args.len(), 1, "{profile_name}/{role}: fcntl rule: {rule}");
                let cond = &args[0];
                assert_eq!(cond["index"], 1);
                assert_eq!(cond["type"], "dword");
                assert_eq!(cond["op"], "eq");
                fcntl_cmds.push(cond["val"].as_u64().expect("fcntl val integer"));
            }
            fcntl_cmds.sort_unstable();
            assert_eq!(
                fcntl_cmds, ALLOWED_FCNTL_CMDS,
                "{profile_name}/{role}: fcntl command allowlist mismatch"
            );

            // ioctl/mmap/futex/rt_sigaction must be consistently allowed (no partial Firecracker remnants).
            for sc in ["ioctl", "mmap", "futex", "rt_sigaction"] {
                let matched: Vec<_> = rules.iter().filter(|r| r["syscall"] == sc).collect();
                assert_eq!(
                    matched.len(),
                    1,
                    "{profile_name}/{role}: {sc} must have one explicit rule"
                );
                assert!(
                    matched[0].get("args").is_none(),
                    "{profile_name}/{role}: {sc} must not keep partial arg remnants: {}",
                    matched[0]
                );
            }

            if profile_name.starts_with("aarch64") {
                assert!(
                    !allowed.contains(&"syncfs"),
                    "{profile_name}/{role}: aarch64 must not allow syncfs"
                );
                assert!(
                    !allowed.contains(&"accept"),
                    "{profile_name}/{role}: aarch64 must use accept4, not accept"
                );
                for x86_only in X86_ONLY_SYSCALLS {
                    assert!(
                        !allowed.contains(x86_only),
                        "{profile_name}/{role}: aarch64 must not contain x86 syscall {x86_only}"
                    );
                }
            }
        }

        let vmm_domains = socket_domain_rules(&profile["vmm"], profile_name, "vmm");
        assert_eq!(
            vmm_domains,
            vec![1],
            "{profile_name}/vmm: socket must be restricted to AF_UNIX (1)"
        );

        let vmm_net_domains = socket_domain_rules(&profile["vmm_net"], profile_name, "vmm_net");
        assert_eq!(
            vmm_net_domains,
            vec![1, 2, 10, 16],
            "{profile_name}/vmm_net: socket must allow only AF_UNIX|AF_INET|AF_INET6|AF_NETLINK"
        );
        assert!(
            !vmm_net_domains.contains(&17),
            "{profile_name}/vmm_net: must reject AF_PACKET (17)"
        );

        let vmm_net_allowed: Vec<&str> = profile["vmm_net"]["filter"]
            .as_array()
            .expect("vmm_net filter is an array")
            .iter()
            .filter_map(|entry| entry["syscall"].as_str())
            .collect();
        for required in VMM_NET_REQUIRED {
            assert!(
                vmm_net_allowed.contains(required),
                "{profile_name}/vmm_net: must allow {required}"
            );
        }
    }
}

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
#[test]
fn test_embedded_filters_enforce_socket_domains_and_size_limit() {
    let bytes = include_bytes!(concat!(env!("OUT_DIR"), "/seccomp_filter.bpf"));
    let filters = deserialize_binary(&bytes[..]).expect("deserialize embedded filter");
    let vmm_filter = get_filter(&filters, SeccompRole::Vmm).expect("vmm filter present");
    let vmm_net_filter = get_filter(&filters, SeccompRole::VmmNet).expect("vmm_net filter present");

    assert!(
        !vmm_filter.is_empty() && vmm_filter.len() < BPF_MAX_LEN,
        "vmm BPF length {} out of bounds",
        vmm_filter.len()
    );
    assert!(
        !vmm_net_filter.is_empty() && vmm_net_filter.len() < BPF_MAX_LEN,
        "vmm_net BPF length {} out of bounds",
        vmm_net_filter.len()
    );

    // No-network vmm allows AF_UNIX and traps INET/INET6/NETLINK/PACKET.
    survives_the_filter(vmm_filter, "vmm socket(AF_UNIX)", || unsafe {
        let fd = libc::syscall(
            libc::SYS_socket,
            libc::AF_UNIX,
            libc::SOCK_STREAM | libc::SOCK_CLOEXEC,
            0,
        );
        if fd >= 0 {
            libc::close(fd as libc::c_int);
        }
    });
    for (name, domain) in [
        ("AF_INET", libc::AF_INET),
        ("AF_INET6", libc::AF_INET6),
        ("AF_NETLINK", libc::AF_NETLINK),
        ("AF_PACKET", libc::AF_PACKET),
    ] {
        let status = filter_status(vmm_filter, || unsafe {
            libc::syscall(libc::SYS_socket, domain, libc::SOCK_DGRAM, 0);
        });
        assert!(
            libc::WIFSIGNALED(status) && libc::WTERMSIG(status) == libc::SIGSYS,
            "vmm socket({name}) must trap: status {status}"
        );
    }

    // Network-enabled vmm_net allows AF_UNIX/AF_INET/AF_INET6/AF_NETLINK and traps AF_PACKET/AF_ALG.
    for (name, domain, sock_type) in [
        (
            "AF_UNIX",
            libc::AF_UNIX,
            libc::SOCK_STREAM | libc::SOCK_CLOEXEC,
        ),
        (
            "AF_INET",
            libc::AF_INET,
            libc::SOCK_DGRAM | libc::SOCK_CLOEXEC,
        ),
        (
            "AF_INET6",
            libc::AF_INET6,
            libc::SOCK_DGRAM | libc::SOCK_CLOEXEC,
        ),
        (
            "AF_NETLINK",
            libc::AF_NETLINK,
            libc::SOCK_DGRAM | libc::SOCK_CLOEXEC,
        ),
    ] {
        survives_the_filter(vmm_net_filter, name, || unsafe {
            let fd = libc::syscall(libc::SYS_socket, domain, sock_type, 0);
            if fd >= 0 {
                libc::close(fd as libc::c_int);
            }
        });
    }
    for (name, domain) in [("AF_PACKET", libc::AF_PACKET), ("AF_ALG", libc::AF_ALG)] {
        let status = filter_status(vmm_net_filter, || unsafe {
            libc::syscall(libc::SYS_socket, domain, libc::SOCK_RAW, 0);
        });
        assert!(
            libc::WIFSIGNALED(status) && libc::WTERMSIG(status) == libc::SIGSYS,
            "vmm_net socket({name}) must trap: status {status}"
        );
    }
}

#[test]
fn test_all_profiles_compile_with_seccompiler_within_bpf_limit() {
    use std::io::Cursor;
    use std::path::Path;

    for profile_name in PROFILE_NAMES {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("resources/seccomp")
            .join(profile_name);
        let json_bytes = std::fs::read(&path)
            .unwrap_or_else(|error| panic!("failed to read {}: {error}", path.display()));
        let arch_str = if profile_name.starts_with("x86_64") {
            "x86_64"
        } else {
            "aarch64"
        };
        let arch = seccompiler::TargetArch::try_from(arch_str)
            .unwrap_or_else(|error| panic!("unsupported arch {arch_str}: {error:?}"));
        let compiled = seccompiler::compile_from_json(Cursor::new(json_bytes), arch)
            .unwrap_or_else(|error| panic!("failed to compile {}: {error}", path.display()));

        for role in ["vmm", "vmm_net", "api", "vcpu"] {
            let filter = compiled
                .get(role)
                .unwrap_or_else(|| panic!("{profile_name}: missing compiled role {role}"));
            assert!(
                !filter.is_empty() && filter.len() < BPF_MAX_LEN,
                "{profile_name}/{role}: BPF length {} out of bounds (max {BPF_MAX_LEN})",
                filter.len()
            );
        }
        assert!(
            !compiled.contains_key("gvproxy"),
            "{profile_name}: dead gvproxy role must not be compiled"
        );
    }
}

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
#[test]
fn test_embedded_filters_trap_pr_set_dumpable() {
    let bytes = include_bytes!(concat!(env!("OUT_DIR"), "/seccomp_filter.bpf"));
    let filters = deserialize_binary(&bytes[..]).expect("deserialize embedded filter");

    for role in [SeccompRole::Vmm, SeccompRole::VmmNet] {
        let filter = get_filter(&filters, role)
            .unwrap_or_else(|| panic!("missing {} filter", role.as_str()));
        let status = filter_status(filter, || unsafe {
            libc::syscall(libc::SYS_prctl, libc::PR_SET_DUMPABLE, 1, 0, 0, 0);
        });
        assert!(
            libc::WIFSIGNALED(status) && libc::WTERMSIG(status) == libc::SIGSYS,
            "{} must trap prctl(PR_SET_DUMPABLE, 1): status {status}",
            role.as_str()
        );
    }
}
