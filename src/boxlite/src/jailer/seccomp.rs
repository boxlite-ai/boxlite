// Copyright 2025 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! Seccomp BPF filter management for VMM process isolation.
//!
//! This module provides build-time compiled seccomp filters for syscall
//! restriction. Filters are defined in JSON format and compiled to BPF
//! bytecode at build time for zero runtime overhead.
//!
//! ## Architecture
//!
//! - JSON filter definitions in `resources/seccomp/*.json`
//! - Build-time compilation to BPF bytecode (via build.rs)
//! - Runtime deserialization and application
//! - Thread-specific filters: `vmm`, `vmm_net`, `vcpu`, `api`
//!
//! ## Filter Application
//!
//! The selected VMM filter is applied with TSYNC (thread synchronization)
//! after optional in-process `gvproxy` setup and before `vmm::create_engine()`.
//! `gvproxy` links Go via `-buildmode=c-archive`, whose `.init_array`
//! constructors start Go runtime threads before Rust `main()`, and shim logging
//! starts a background writer thread before filter installation. TSYNC ensures
//! every existing thread receives the filter, and new threads inherit it.
//!
//! - `vmm`: No-network VMM filter (`socket` restricted to `AF_UNIX`)
//! - `vmm_net`: Network-enabled VMM + in-process Go `gvproxy` filter
//!   (`socket` restricted to `AF_UNIX`, `AF_INET`, `AF_INET6`, `AF_NETLINK`)
//! - `vcpu`: Compiled; vCPU threads inherit the installed main-thread filter
//! - `api`: Reserved for compatibility (not separately installed in BoxLite)
//!
//! ## TODO: Tighten filters
//!
//! The current VMM filter is intentionally broad — all arg-restricted entries
//! from the original Firecracker filters were widened to unrestricted to get
//! libkrun working. Original filters are backed up as `*.original.json` in
//! `resources/seccomp/`. Future work: profile libkrun's actual syscall args
//! and restore per-argument restrictions where possible.

use boxlite_shared::errors::BoxliteError;
use std::collections::HashMap;
use std::io::Read;
use std::sync::Arc;

use bincode::config;
use bincode::config::{Configuration, Fixint, Limit, LittleEndian};

// This byte limit is passed to `bincode` to guard against a potential memory
// allocation DOS caused by binary filters that are too large.
// This limit can be safely determined since the maximum length of a BPF
// filter is 4096 instructions and we have a finite number of threads.
const DESERIALIZATION_BYTES_LIMIT: usize = 100_000;

const BINCODE_CONFIG: Configuration<LittleEndian, Fixint, Limit<DESERIALIZATION_BYTES_LIMIT>> =
    config::standard()
        .with_fixed_int_encoding()
        .with_limit::<DESERIALIZATION_BYTES_LIMIT>()
        .with_little_endian();

/// Each BPF instruction is 8 bytes long and 4 byte aligned.
/// This alignment needs to be satisfied in order for a BPF code to be accepted
/// by the syscalls. Using u64 here is safe as it has same size and even bigger alignment.
pub type BpfInstruction = u64;

/// Program made up of a sequence of BPF instructions.
pub type BpfProgram = Vec<BpfInstruction>;

/// Reference to program made up of a sequence of BPF instructions.
pub type BpfProgramRef<'a> = &'a [BpfInstruction];

/// Type that associates a thread category to a BPF program.
pub type BpfThreadMap = HashMap<String, Arc<BpfProgram>>;

/// Thread categories for seccomp filter application.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SeccompRole {
    /// VMM (Virtual Machine Monitor) — no-network shim filter (`AF_UNIX` only).
    Vmm,
    /// VMM with in-process Go `gvproxy` network backend.
    VmmNet,
    /// vCPU — virtual CPU threads created by libkrun.
    Vcpu,
    /// API — not used in BoxLite (reserved for compatibility).
    Api,
}

impl SeccompRole {
    /// Filter key used in BpfThreadMap.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Vmm => "vmm",
            Self::VmmNet => "vmm_net",
            Self::Vcpu => "vcpu",
            Self::Api => "api",
        }
    }
}

/// Get the BPF filter for a specific thread role.
pub fn get_filter(filters: &BpfThreadMap, role: SeccompRole) -> Option<&Arc<BpfProgram>> {
    filters.get(role.as_str())
}

/// Binary filter deserialization errors.
pub type DeserializationError = bincode::error::DecodeError;

/// Retrieve empty seccomp filters (for --no-seccomp mode).
pub fn get_empty_filters() -> BpfThreadMap {
    let mut map = BpfThreadMap::new();
    map.insert("vmm".to_string(), Arc::new(vec![]));
    map.insert("vmm_net".to_string(), Arc::new(vec![]));
    map.insert("api".to_string(), Arc::new(vec![]));
    map.insert("vcpu".to_string(), Arc::new(vec![]));
    map
}

/// Deserialize binary with BPF filters.
pub fn deserialize_binary<R: Read>(mut reader: R) -> Result<BpfThreadMap, DeserializationError> {
    let result: HashMap<String, _> = bincode::decode_from_std_read(&mut reader, BINCODE_CONFIG)?;

    Ok(result
        .into_iter()
        .map(|(k, v)| (k.to_lowercase(), Arc::new(v)))
        .collect())
}

/// Filter installation errors.
#[derive(Debug, thiserror::Error, displaydoc::Display)]
pub enum InstallationError {
    /// Filter length exceeds the maximum size of 4096 instructions
    FilterTooLarge,
    /// Thread synchronization failed. The value is the TID of the thread that could not sync: {0}
    TsyncFailed(i64),
    /// `prctl` syscall failed with error code: {0}
    Prctl(std::io::Error),
}

/// The maximum seccomp-BPF program length allowed by the Linux kernel.
pub const BPF_MAX_LEN: usize = 4096;

/// BPF structure definition for filter array.
/// See /usr/include/linux/filter.h .
#[repr(C)]
#[derive(Debug)]
struct SockFprog {
    len: u16,
    filter: *const BpfInstruction,
}

/// Apply BPF filter to the calling thread only.
///
/// This function installs a seccomp filter on the calling thread. The filter
/// is applied using the SECCOMP_SET_MODE_FILTER operation, which allows the
/// kernel to filter system calls based on the BPF program.
///
/// ## Safety
///
/// This function sets PR_SET_NO_NEW_PRIVS to prevent privilege escalation
/// before installing the seccomp filter. This is a security requirement for
/// unprivileged processes to use seccomp.
///
/// ## Errors
///
/// - `FilterTooLarge`: Filter exceeds kernel's BPF_MAX_LEN limit
/// - `Prctl`: System call failed (check errno for details)
pub fn apply_filter(bpf_filter: BpfProgramRef) -> Result<(), InstallationError> {
    install_filter(bpf_filter, 0)
}

/// Apply BPF filter to ALL threads in the process (TSYNC).
///
/// Uses `SECCOMP_FILTER_FLAG_TSYNC` to synchronize the filter across all
/// existing threads. New threads created after this call inherit the filter
/// automatically (standard kernel behavior).
///
/// This is defense-in-depth: ensures no thread escapes filtering,
/// even if the process has unexpected threads at filter time.
///
/// ## Errors
///
/// - `FilterTooLarge`: Filter exceeds kernel's BPF_MAX_LEN limit
/// - `TsyncFailed`: A thread could not be synchronized (returns its TID)
/// - `Prctl`: System call failed
pub fn apply_filter_all_threads(bpf_filter: BpfProgramRef) -> Result<(), InstallationError> {
    install_filter(bpf_filter, libc::SECCOMP_FILTER_FLAG_TSYNC)
}

/// Internal: install seccomp filter with the given flags.
fn install_filter(
    bpf_filter: BpfProgramRef,
    flags: libc::c_ulong,
) -> Result<(), InstallationError> {
    // If the program is empty, don't install the filter.
    if bpf_filter.is_empty() {
        return Ok(());
    }

    // If the program length is greater than the limit allowed by the kernel,
    // fail quickly. Otherwise, `prctl` will give a more cryptic error code.
    if BPF_MAX_LEN < bpf_filter.len() {
        return Err(InstallationError::FilterTooLarge);
    }

    let bpf_filter_len =
        u16::try_from(bpf_filter.len()).map_err(|_| InstallationError::FilterTooLarge)?;

    // SAFETY: Safe because the parameters are valid.
    unsafe {
        // Set PR_SET_NO_NEW_PRIVS to prevent privilege escalation
        {
            let rc = libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0);
            if rc != 0 {
                return Err(InstallationError::Prctl(std::io::Error::last_os_error()));
            }
        }

        // Install seccomp filter
        let bpf_prog = SockFprog {
            len: bpf_filter_len,
            filter: bpf_filter.as_ptr(),
        };
        let bpf_prog_ptr = &bpf_prog as *const SockFprog;
        {
            let rc = libc::syscall(
                libc::SYS_seccomp,
                libc::SECCOMP_SET_MODE_FILTER,
                flags,
                bpf_prog_ptr,
            );
            if rc > 0 {
                return Err(InstallationError::TsyncFailed(rc));
            }
            if rc != 0 {
                return Err(InstallationError::Prctl(std::io::Error::last_os_error()));
            }
        }
    }

    Ok(())
}

// ============================================================================
// VMM filter application (Linux only)
// ============================================================================

/// Apply the no-network VMM seccomp filter (`SeccompRole::Vmm`) to all threads (TSYNC).
#[cfg(target_os = "linux")]
pub fn apply_vmm_filter(box_id: &str) -> crate::BoxliteResult<()> {
    apply_vmm_filter_for_role(box_id, SeccompRole::Vmm)
}

/// Apply the selected VMM seccomp filter role to all threads via `TSYNC`.
///
/// Uses `PR_SET_NO_NEW_PRIVS(1)` followed by
/// `SYS_seccomp(SECCOMP_SET_MODE_FILTER, SECCOMP_FILTER_FLAG_TSYNC, &prog)`.
/// `TSYNC` is mandatory because Go `c-archive` `.init_array` constructors
/// (for in-process `gvproxy`) and the shim's logging writer thread start
/// before this call; threads spawned afterwards inherit the filter automatically.
#[cfg(target_os = "linux")]
pub fn apply_vmm_filter_for_role(box_id: &str, role: SeccompRole) -> crate::BoxliteResult<()> {
    use crate::jailer::error::{IsolationError, JailerError};

    let filters = load_filters(box_id)?;

    let vmm_filter = get_filter(&filters, role).ok_or_else(|| {
        tracing::error!(
            box_id = %box_id,
            role = role.as_str(),
            "Seccomp filter role not found in compiled filters"
        );
        BoxliteError::from(JailerError::Isolation(IsolationError::Seccomp(format!(
            "Missing {} filter",
            role.as_str()
        ))))
    })?;

    tracing::debug!(
        box_id = %box_id,
        role = role.as_str(),
        bpf_instructions = vmm_filter.len(),
        "Applying VMM seccomp filter to all threads (TSYNC)"
    );

    apply_filter_all_threads(vmm_filter).map_err(|e| {
        tracing::error!(
            box_id = %box_id,
            role = role.as_str(),
            error = %e,
            "Failed to apply VMM seccomp filter (TSYNC)"
        );
        BoxliteError::from(JailerError::Isolation(IsolationError::Seccomp(
            e.to_string(),
        )))
    })?;

    tracing::info!(
        box_id = %box_id,
        role = role.as_str(),
        vmm_filter_instructions = vmm_filter.len(),
        "VMM seccomp filter applied to all threads (TSYNC)"
    );

    if let Some(vcpu_filter) = get_filter(&filters, SeccompRole::Vcpu) {
        tracing::debug!(
            box_id = %box_id,
            vcpu_filter_instructions = vcpu_filter.len(),
            "vCPU filter available (vCPU threads inherit from main thread)"
        );
    }

    Ok(())
}

/// Non-Linux stub keeping signatures aligned without silently succeeding.
#[cfg(not(target_os = "linux"))]
pub fn apply_vmm_filter(_box_id: &str) -> crate::BoxliteResult<()> {
    Err(BoxliteError::Unsupported(
        "seccomp is only supported on Linux".to_string(),
    ))
}

/// Non-Linux stub keeping signatures aligned without silently succeeding.
#[cfg(not(target_os = "linux"))]
pub fn apply_vmm_filter_for_role(_box_id: &str, _role: SeccompRole) -> crate::BoxliteResult<()> {
    Err(BoxliteError::Unsupported(
        "seccomp is only supported on Linux".to_string(),
    ))
}

/// Load pre-compiled BPF filters from embedded binary.
#[cfg(target_os = "linux")]
fn load_filters(box_id: &str) -> crate::BoxliteResult<BpfThreadMap> {
    use crate::jailer::error::{IsolationError, JailerError};

    let filter_bytes = include_bytes!(concat!(env!("OUT_DIR"), "/seccomp_filter.bpf"));
    deserialize_binary(&filter_bytes[..]).map_err(|e| {
        tracing::error!(
            box_id = %box_id,
            error = %e,
            "Failed to deserialize seccomp filters"
        );
        BoxliteError::from(JailerError::Isolation(IsolationError::Seccomp(
            e.to_string(),
        )))
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::undocumented_unsafe_blocks)]

    use std::collections::HashMap;
    use std::sync::Arc;
    use std::thread;

    use super::*;

    // A parent sandbox may already filter this thread. Mode alone cannot
    // distinguish an inherited filter from an additional installed filter.
    fn seccomp_state() -> (i32, Option<u32>) {
        let mode = unsafe { libc::prctl(libc::PR_GET_SECCOMP) };
        assert!(mode >= 0, "read thread seccomp mode");
        let status = std::fs::read_to_string("/proc/thread-self/status").unwrap();
        let filters = status.lines().find_map(|line| {
            line.strip_prefix("Seccomp_filters:")
                .map(|count| count.trim().parse().unwrap())
        });
        (mode, filters)
    }

    #[test]
    fn test_deserialize_binary() {
        // Malformed bincode binary.
        let data = "invalid data".to_string();
        deserialize_binary(data.as_bytes()).unwrap_err();

        // Test that the binary deserialization is correct, and that the thread keys
        // have been lowercased.
        let bpf_prog = vec![0; 2];
        let mut filter_map: HashMap<String, BpfProgram> = HashMap::new();
        filter_map.insert("VcpU".to_string(), bpf_prog.clone());
        let bytes = bincode::encode_to_vec(&filter_map, BINCODE_CONFIG).unwrap();

        let mut expected_res = BpfThreadMap::new();
        expected_res.insert("vcpu".to_string(), Arc::new(bpf_prog));
        assert_eq!(deserialize_binary(&bytes[..]).unwrap(), expected_res);

        // Test oversized filter is rejected
        let bpf_prog = vec![0; DESERIALIZATION_BYTES_LIMIT + 1];
        let mut filter_map: HashMap<String, BpfProgram> = HashMap::new();
        filter_map.insert("VcpU".to_string(), bpf_prog.clone());
        let bytes = bincode::encode_to_vec(&filter_map, BINCODE_CONFIG).unwrap();
        assert!(matches!(
            deserialize_binary(&bytes[..]).unwrap_err(),
            bincode::error::DecodeError::LimitExceeded
        ));
    }

    #[test]
    fn test_filter_apply() {
        // Test filter too large.
        thread::spawn(|| {
            let filter: BpfProgram = vec![0; 5000];

            // Apply seccomp filter.
            assert!(matches!(
                apply_filter(&filter).unwrap_err(),
                InstallationError::FilterTooLarge
            ));
        })
        .join()
        .unwrap();

        // Test empty filter.
        thread::spawn(|| {
            let filter: BpfProgram = vec![];

            assert_eq!(filter.len(), 0);

            let before = seccomp_state();
            apply_filter(&filter).unwrap();
            assert_eq!(seccomp_state(), before);
        })
        .join()
        .unwrap();

        // Test invalid BPF code.
        thread::spawn(|| {
            let filter = vec![0xFF; 1];

            let before = seccomp_state();
            assert!(matches!(
                apply_filter(&filter).unwrap_err(),
                InstallationError::Prctl(_)
            ));
            assert_eq!(seccomp_state(), before);
        })
        .join()
        .unwrap();
    }

    #[test]
    fn test_get_empty_filters() {
        let filters = get_empty_filters();
        assert_eq!(filters.len(), 4);
        assert!(filters.get("vmm").unwrap().is_empty());
        assert!(filters.get("vmm_net").unwrap().is_empty());
        assert!(filters.get("vcpu").unwrap().is_empty());
        assert!(filters.get("api").unwrap().is_empty());
    }

    #[test]
    fn test_seccomp_role() {
        assert_eq!(SeccompRole::Vmm.as_str(), "vmm");
        assert_eq!(SeccompRole::VmmNet.as_str(), "vmm_net");
        assert_eq!(SeccompRole::Vcpu.as_str(), "vcpu");
        assert_eq!(SeccompRole::Api.as_str(), "api");
    }

    #[test]
    fn test_get_filter() {
        let mut map = BpfThreadMap::new();
        map.insert("vmm".to_string(), Arc::new(vec![1, 2, 3]));
        map.insert("vmm_net".to_string(), Arc::new(vec![6, 7, 8, 9]));
        map.insert("vcpu".to_string(), Arc::new(vec![4, 5]));

        assert!(get_filter(&map, SeccompRole::Vmm).is_some());
        assert_eq!(get_filter(&map, SeccompRole::Vmm).unwrap().len(), 3);
        assert!(get_filter(&map, SeccompRole::VmmNet).is_some());
        assert_eq!(get_filter(&map, SeccompRole::VmmNet).unwrap().len(), 4);
        assert!(get_filter(&map, SeccompRole::Vcpu).is_some());
        assert!(get_filter(&map, SeccompRole::Api).is_none());
    }

    #[test]
    fn test_tsync_failed_display() {
        let err = InstallationError::TsyncFailed(12345);
        assert!(err.to_string().contains("12345"));
    }

    #[test]
    fn test_apply_filter_all_threads_empty() {
        // Empty filter should be a no-op
        thread::spawn(|| {
            let filter: BpfProgram = vec![];
            let before = seccomp_state();
            apply_filter_all_threads(&filter).unwrap();
            assert_eq!(seccomp_state(), before);
        })
        .join()
        .unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_deserialize_embedded_filter() {
        // This test verifies the embedded filter compiled at build time
        let bytes = include_bytes!(concat!(env!("OUT_DIR"), "/seccomp_filter.bpf"));
        let filters = deserialize_binary(&bytes[..]).expect("Failed to deserialize filter");

        // Verify expected thread categories
        assert!(filters.contains_key("vmm"), "Missing vmm filter");
        assert!(filters.contains_key("vmm_net"), "Missing vmm_net filter");
        assert!(filters.contains_key("vcpu"), "Missing vcpu filter");
        assert!(filters.contains_key("api"), "Missing api filter");

        // Verify filters are non-empty (actual filters should have instructions)
        assert!(
            !filters.get("vmm").unwrap().is_empty(),
            "vmm filter is empty"
        );
        assert!(
            !filters.get("vmm_net").unwrap().is_empty(),
            "vmm_net filter is empty"
        );
        assert!(
            !filters.get("vcpu").unwrap().is_empty(),
            "vcpu filter is empty"
        );
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[test]
    fn test_vmm_filter_allows_native_metadata_syscalls() {
        use std::os::fd::AsRawFd;

        // glibc's get_nprocs() calls time(NULL) during vCPU thread init; a
        // missing `time` entry makes the vmm filter's `trap` default action
        // SIGSYS-kill every thread. The raw syscall (not libc::time, which may
        // resolve through the vDSO and bypass seccomp) must be allowed.
        let bytes = include_bytes!(concat!(env!("OUT_DIR"), "/seccomp_filter.bpf"));
        let filters = deserialize_binary(&bytes[..]).expect("deserialize embedded filter");
        let vmm_filter = get_filter(&filters, SeccompRole::Vmm).expect("vmm filter present");
        let scratch = tempfile::tempdir().unwrap();
        std::fs::write(scratch.path().join("probe"), b"").unwrap();
        let directory = std::fs::File::open(scratch.path()).unwrap();
        let (socket, _peer) = std::os::unix::net::UnixStream::pair().unwrap();
        let effective_gid = unsafe { libc::getegid() };

        // virtio-fs snapshots ask for a file handle on every node they save.
        // The probe asks the kernel only for the handle's size.
        let file_handle = || {
            let mut handle = std::mem::MaybeUninit::<libc::file_handle>::zeroed();
            let mut mount_id: libc::c_int = 0;
            // SAFETY: directory owns the descriptor and the literal is
            // NUL-terminated; a zeroed handle only asks for the size.
            let ret = unsafe {
                libc::syscall(
                    libc::SYS_name_to_handle_at,
                    directory.as_raw_fd(),
                    c"probe".as_ptr(),
                    handle.as_mut_ptr(),
                    &mut mount_id,
                    0,
                )
            };
            (ret != -1)
                .then_some(())
                .ok_or_else(|| unsafe { *libc::__errno_location() })
        };
        // fork() so a SIGSYS from the `trap` default action kills only the child.
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0, "fork failed");
        if pid == 0 {
            // A kernel built without the syscall answers ENOSYS with or without the filter.
            let unfiltered = file_handle();
            if apply_filter(vmm_filter).is_err() {
                unsafe { libc::_exit(2) };
            }
            if unsafe { libc::syscall(libc::SYS_getegid) } != i64::from(effective_gid) {
                unsafe { libc::_exit(5) };
            }
            let ret =
                unsafe { libc::syscall(libc::SYS_time, std::ptr::null_mut::<libc::time_t>()) };
            if ret == -1 {
                unsafe { libc::_exit(3) };
            }
            let mut stats = std::mem::MaybeUninit::<libc::statfs>::uninit();
            let ret = unsafe {
                libc::syscall(libc::SYS_fstatfs, directory.as_raw_fd(), stats.as_mut_ptr())
            };
            if ret == -1 {
                unsafe { libc::_exit(4) };
            }
            let mut address = std::mem::MaybeUninit::<libc::sockaddr_un>::uninit();
            let mut len = std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t;
            // SAFETY: the live socket and output buffers remain valid in the child.
            let ret = unsafe {
                libc::syscall(
                    libc::SYS_getpeername,
                    socket.as_raw_fd(),
                    address.as_mut_ptr(),
                    &mut len,
                )
            };
            if ret == -1 {
                unsafe { libc::_exit(6) };
            }
            // A size query ends in EOVERFLOW, or EOPNOTSUPP on a file system
            // without handles. Any other errno is a filter denial, unless the
            // unfiltered call failed the same way.
            if let Err(errno) = file_handle()
                && !matches!(errno, libc::EOPNOTSUPP | libc::EOVERFLOW)
                && !(errno == libc::ENOSYS && unfiltered == Err(libc::ENOSYS))
            {
                unsafe { libc::_exit(7) };
            }
            // SAFETY: directory owns the fd and the literal is NUL-terminated.
            let ret = unsafe {
                libc::syscall(
                    libc::SYS_fchmodat,
                    directory.as_raw_fd(),
                    c"probe".as_ptr(),
                    0o600,
                )
            };
            // Native filesystem and Unix bridge operations must survive both
            // trap-style and errno-style denials.
            unsafe { libc::_exit(i32::from(ret == -1)) };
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
            libc::WIFEXITED(status),
            "child killed by signal {} (SIGSYS=31)",
            libc::WTERMSIG(status)
        );
        assert_eq!(libc::WEXITSTATUS(status), 0);
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[test]
    fn test_vmm_filter_allows_checkpoint_rmdir_syscall() {
        let bytes = include_bytes!(concat!(env!("OUT_DIR"), "/seccomp_filter.bpf"));
        let filters = deserialize_binary(&bytes[..]).expect("deserialize embedded filter");
        let vmm_filter = get_filter(&filters, SeccompRole::Vmm).expect("vmm filter present");
        let scratch = tempfile::tempdir().unwrap();
        let transient = scratch.path().join("transient");
        std::fs::create_dir(&transient).unwrap();
        let path = std::ffi::CString::new(transient.as_os_str().as_encoded_bytes()).unwrap();

        // fork() so a SIGSYS from the `trap` default action kills only the child.
        // SAFETY: standard fork before applying seccomp filter in the child process.
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0, "fork failed");
        if pid == 0 {
            if apply_filter(vmm_filter).is_err() {
                // SAFETY: child exits immediately on filter setup failure.
                unsafe { libc::_exit(2) };
            }
            // SAFETY: `path` is a valid NUL-terminated CString pointing to an existing directory.
            let ret = unsafe { libc::syscall(libc::SYS_rmdir, path.as_ptr()) };
            // SAFETY: child exits immediately without unwinding across fork.
            unsafe { libc::_exit(i32::from(ret == -1)) };
        }

        let mut status = 0;
        loop {
            // SAFETY: `pid` is a valid child process ID and `status` is writable.
            let waited = unsafe { libc::waitpid(pid, &mut status, 0) };
            if waited == pid {
                break;
            }
            // SAFETY: `__errno_location()` is valid on Linux after a failed syscall.
            assert!(
                waited == -1 && unsafe { *libc::__errno_location() } == libc::EINTR,
                "waitpid failed: {}",
                std::io::Error::last_os_error()
            );
        }
        assert!(
            libc::WIFEXITED(status),
            "child killed by signal {} (SIGSYS=31)",
            libc::WTERMSIG(status)
        );
        assert_eq!(libc::WEXITSTATUS(status), 0);
        assert!(!transient.exists());
    }
}
