# BoxLite Jailer Threat Model

This document describes the security design and threat model for BoxLite's jailer
module, which provides defense-in-depth isolation for the shim process.

## Overview

BoxLite runs untrusted code inside lightweight virtual machines. The **jailer**
provides OS-level process isolation for the shim process (which manages the VM),
adding security layers beyond hardware virtualization.

```
┌─────────────────────────────────────────────────────────────────────┐
│                              HOST OS                                │
│  ┌───────────────────────────────────────────────────────────────┐  │
│  │                         JAILER BOUNDARY                       │  │
│  │  ┌─────────────────────────────────────────────────────────┐  │  │
│  │  │                     SHIM PROCESS                        │  │  │
│  │  │  ┌───────────────────────────────────────────────────┐  │  │  │
│  │  │  │                 VM (libkrun/KVM)                  │  │  │  │
│  │  │  │  ┌─────────────────────────────────────────────┐  │  │  │  │
│  │  │  │  │              GUEST (untrusted)              │  │  │  │  │
│  │  │  │  │         User code runs here                 │  │  │  │  │
│  │  │  │  └─────────────────────────────────────────────┘  │  │  │  │
│  │  │  └───────────────────────────────────────────────────┘  │  │  │
│  │  └─────────────────────────────────────────────────────────┘  │  │
│  └───────────────────────────────────────────────────────────────┘  │
└─────────────────────────────────────────────────────────────────────┘
```

## Threat Actors

### Primary Threat: Malicious Guest Code

**Assumption**: All guest code is considered malicious from the moment it starts.

This is the core security assumption. BoxLite is designed for:
- AI agent sandboxes executing untrusted LLM-generated code
- Multi-tenant environments running customer workloads
- Regulated environments requiring strong isolation

We assume an attacker has:
- Full control of code running inside the guest VM
- Knowledge of BoxLite internals and isolation mechanisms
- Ability to attempt any guest-accessible operation

### Secondary Threats

| Threat Actor | Description | Mitigation |
|--------------|-------------|------------|
| Malicious volumes and bind mounts | Attacker-controlled host paths mounted into guest | Sandbox restricts file access to explicit paths |
| Resource exhaustion | Guest attempting to consume host resources | cgroups (Linux) and rlimits limit resources |
| Information leakage | Guest attempting to read host secrets | Environment sanitization, FD cleanup |
| Privilege escalation | Guest/shim attempting to gain root | Privilege dropping, seccomp filtering |

## Trust Zones

BoxLite defines four trust zones, from least to most trusted:

```
┌─────────────────────────────────────────────────────────────────────┐
│  LEAST TRUSTED                                                      │
│  ┌───────────────────────────────────────────────────────────────┐  │
│  │  Zone 0: Guest VM                                             │  │
│  │  - All guest code assumed malicious                           │  │
│  │  - Isolated by hardware virtualization (KVM/HVF)              │  │
│  │  ┌─────────────────────────────────────────────────────────┐  │  │
│  │  │  Zone 1: Shim Process (jailed)                          │  │  │
│  │  │  - Manages VM lifecycle                                  │  │  │
│  │  │  - Constrained by jailer (sandbox, rlimits, etc.)        │  │  │
│  │  │  ┌───────────────────────────────────────────────────┐  │  │  │
│  │  │  │  Zone 2: BoxLite Runtime                          │  │  │  │
│  │  │  │  - Spawns and manages shim processes              │  │  │  │
│  │  │  │  - Runs with user privileges                      │  │  │  │
│  │  │  │  ┌─────────────────────────────────────────────┐  │  │  │  │
│  │  │  │  │  Zone 3: Host OS / Kernel                   │  │  │  │  │
│  │  │  │  │  - Most trusted                             │  │  │  │  │
│  │  │  │  │  - Enforces all isolation                   │  │  │  │  │
│  │  │  │  └─────────────────────────────────────────────┘  │  │  │  │
│  │  │  └───────────────────────────────────────────────────┘  │  │  │
│  │  └─────────────────────────────────────────────────────────┘  │  │
│  └───────────────────────────────────────────────────────────────┘  │
│  MOST TRUSTED                                                       │
└─────────────────────────────────────────────────────────────────────┘
```

### Zone Transitions

| From | To | Boundary | Enforcement |
|------|-----|----------|-------------|
| Guest | Shim | VM exit | KVM/Hypervisor.framework |
| Shim | Runtime | IPC | gRPC over vsock |
| Shim | Host | Syscalls | Seccomp (Linux), Sandbox (macOS) |
| Runtime | Host | Syscalls | Normal process isolation |

## Defense in Depth

The jailer implements multiple independent isolation layers. If one layer fails,
others continue to provide protection.

### Layer 1: Hardware Virtualization

**Mechanism**: KVM (Linux) / Hypervisor.framework (macOS)

| Property | Description |
|----------|-------------|
| Memory isolation | Guest cannot access host memory |
| CPU isolation | Guest runs in non-root VMX mode |
| Device isolation | Paravirtualized devices only |
| Instruction filtering | Privileged instructions trap to hypervisor |

**Limitations**: Hypervisor vulnerabilities can allow guest escape.

### Layer 2: Process Isolation (Jailer)

**Mechanism**: OS-level sandboxing applied to shim process

#### Linux Implementation

BoxLite supports two peer Linux sandbox backends behind `CompositeSandbox`,
selected by `BOXLITE_LINUX_SANDBOX`:

| Value | Backend | Behavior on ABI < v6 / invalid input |
|-------|---------|--------------------------------------|
| Unset, empty, or `bwrap` | `BwrapSandbox` (default) | Bubblewrap namespace wrapper + cgroup v2 (does not probe Landlock) |
| `native` or `landlock` | `LandlockSandbox` | Fails closed with `IsolationError::Landlock` |
| `auto` | `LandlockSandbox` if ABI ≥ v6 | Logs warning and falls back to `BwrapSandbox` when available; fails closed with `IsolationError::Landlock` if neither is available |
| Any other / non-UTF-8 | Fail closed | Returns `ConfigError::InvalidConfig` |

Both backends share cgroup v2 setup and `pre_exec` helpers in `cgroup.rs` with
zero cross-dependency. When `jailer_enabled` is `true`, `JailerBuilder::build()`
calls `PlatformSandbox::try_platform_new()?` so configuration and ABI gate
errors surface immediately during jailer construction.

| Mechanism | `bwrap` backend | Native `LandlockSandbox` backend |
|-----------|-----------------|----------------------------------|
| Filesystem isolation | Mount namespace (implicit via bind mounts) + `pivot_root` | Host FS view restricted by Landlock ABI v6 allowlist + `PathKind` (no `pivot_root`) |
| Process / IPC / UTS isolation | `--unshare-user`, `--unshare-pid`, `--unshare-ipc`, `--unshare-uts` | ABI v6 `Scope` (`SIGNAL` + `ABSTRACT_UNIX_SOCKET`); optional `CLONE_NEWIPC \| CLONE_NEWUTS` |
| Network isolation | Host network ns (does not pass `--unshare-net`) + seccomp `socket()` restriction | ABI v4 `AccessNet` (TCP denied when `!security.network_enabled`) + seccomp `socket()` restriction |
| Seccomp | `SeccompRole::Vmm` / `VmmNet` with `TSYNC` | `SeccompRole::Vmm` / `VmmNet` with `TSYNC` |
| Capabilities & UID model | Host UID/GID; `PR_SET_NO_NEW_PRIVS` | Host UID/GID (no `setuid(65534)`); explicit cap-drop + `PR_SET_NO_NEW_PRIVS(1)` |
| Dumpability | `PR_SET_DUMPABLE(0)` at shim entry | `PR_SET_DUMPABLE(0)` at shim entry |
| Resource limits | cgroups v2 + rlimits | cgroups v2 + rlimits |

##### Native Landlock ABI v6 baseline, allowlist, and kernel boundaries

The native backend requires **Landlock ABI v6** (`MIN_NATIVE_LANDLOCK_ABI = 6`,
Linux 6.12+) enforced with `CompatLevel::HardRequirement` (no silent
`BestEffort` downgrade). `detect_landlock_abi()` probes and caches the kernel
ABI version with `OnceLock`.

- **No wholesale `/proc`, `/etc`, `/dev`, or `/tmp`**: only explicit entries are
  granted:
  - Read-only system dirs: `/usr`, `/lib`, `/lib64`, `/bin`, `/sbin`,
    `/etc/ld.so.conf.d`.
  - Read-only system files: `/etc/ld.so.cache`, `/etc/ld.so.conf`,
    `/etc/localtime`.
  - Minimal read-only procfs/sysfs entries: `/proc/cpuinfo`, `/proc/stat`,
    `/proc/meminfo`, `/proc/version`, `/proc/filesystems`,
    `/proc/sys/net/core/somaxconn`, `/proc/sys/vm/overcommit_memory`,
    `/proc/sys/kernel/osrelease`, `/sys/devices/system/cpu`,
    `/sys/devices/system/node`.
  - Optional THP sysfs file (`/sys/kernel/mm/transparent_hugepage/enabled`,
    `ReadFile`): granted only when host THP is enabled and `KRUN_USE_THP` or
    `BOXLITE_VMM_USE_THP` is set.
  - Core required RW directories (`logs_dir`, `sockets_dir`, `tmp_dir`) fail
    closed if missing, symlinked, or unreadable; canonicalized shim binary paths
    are added read-only.
- **`PathKind` least-privilege rights**:
  - Writable directories strip `AccessFs::IoctlDev | MakeChar | MakeBlock`.
  - Regular files receive `ReadFile | WriteFile | Truncate` (RW) or
    `ReadFile | Execute` (RO).
  - Basic devices (`/dev/null`, `/dev/zero`, `/dev/urandom`, `/dev/random`)
    receive `ReadFile | WriteFile` (no `IoctlDev`).
  - Only the explicit device allowlist (`/dev/kvm`, plus `/dev/net/tun` when
    `security.network_enabled`) receives `ReadFile | WriteFile | IoctlDev`;
    general `PathAccess` entries never receive `IoctlDev` for arbitrary device
    nodes.
- **Network and Scope (`security.network_enabled` vs `network_backend_spec`)**:
  - `security.network_enabled` controls Landlock `AccessNet` and network host
    files: when `false`, `AccessNet::from_all(ABI::V6)` denies all TCP `bind`
    and `connect`; when `true`, `AccessNet` is omitted so `gvproxy` can dial
    outbound endpoints and bind dynamic forwarding ports, and `/dev/net/tun`
    plus `/etc/{hosts,nsswitch.conf,resolv.conf}` are granted.
  - When `/etc/resolv.conf` resolves to a file whose canonical parent matches an
    explicit trusted resolver directory (`/run/systemd/resolve`,
    `/var/run/systemd/resolve`, `/run/NetworkManager`,
    `/var/run/NetworkManager`, `/run/resolvconf`, `/var/run/resolvconf`,
    `/run/connman`, `/var/run/connman`), that parent directory receives
    `AccessFs::ReadFile` to survive atomic file replacement; otherwise only the
    canonical target file receives `ReadFile`.
  - `network_backend_spec` independently selects the seccomp role
    (`SeccompRole::Vmm` when `None`, `SeccompRole::VmmNet` when `Some`). With
    `NetworkSpec::Disabled` and `security.network_enabled = true`, Landlock
    omits `AccessNet` and grants `/dev/net/tun` + resolver files, while seccomp
    remains `SeccompRole::Vmm` (`socket(AF_UNIX)` only).
  - `Scope::from_all(ABI::V6)` is always enforced to isolate `SIGNAL` and
    `ABSTRACT_UNIX_SOCKET` across sandbox domains without requiring a PID
    namespace.
- **Known Landlock ABI v6 kernel limits (vs `bwrap`)**:
  - The native backend keeps the host filesystem view and host UID/GID ownership
    model (no mount namespace and no `pivot_root`).
  - Landlock ABI v6 restricts open/read/write/exec/truncate/create/unlink/rename/`ioctl_dev`,
    TCP (when `!security.network_enabled`), abstract Unix sockets, and
    cross-domain signals.
  - It does **not** block same-UID path-based metadata calls (such as `chmod`,
    `chown`, `utimensat`, or `setxattr`) on host files, and
    `Scope::AbstractUnixSocket` restricts abstract Unix sockets only — **not**
    pathname Unix socket `connect()`.
  - Multi-tenant workloads requiring strong filesystem view hiding or pathname
    Unix socket isolation should use the default `bwrap` backend.

##### Explicit capability dropping and dumpability

BoxLite does not call `setuid(65534)` or change the shim's UID/GID; the shim
retains the host launcher's UID/GID ownership model. Instead, both `clone3` and
`pre_exec` paths call `common::caps::drop_all_capabilities_raw()` using direct
inline-assembly syscalls (zero libc, TLS, or GOT access):

1. `SYS_capget` (V3) checks whether `CAP_SETPCAP` is effective.
2. `PR_CAPBSET_DROP` drops bounding caps `0..=63` (stops on `-EINVAL`, or on
   `-EPERM` only when the caller lacked `CAP_SETPCAP`).
3. `PR_CAP_AMBIENT_CLEAR_ALL` clears ambient capabilities (tolerates only
   `-EINVAL`).
4. `SYS_capset` (V3) zeroes effective, permitted, and inheritable sets.
5. `PR_SET_NO_NEW_PRIVS(1)` irreversibly blocks regaining privileges via
   `setuid` binaries or file capabilities.

As root (holding `CAP_SETPCAP`), all five sets (`CapEff`, `CapPrm`, `CapInh`,
`CapAmb`, `CapBnd`) are zeroed. As non-root without `CAP_SETPCAP`, `CapBnd`
cannot be dropped (`EPERM`), while `CapEff`, `CapPrm`, `CapInh`, and `CapAmb`
are zeroed and `NoNewPrivs = 1` irreversibly blocks privilege gain.

`boxlite-shim` also calls `prctl(PR_SET_DUMPABLE, 0, ...)` at `main()` entry
before reading configuration JSON (secrets and CA keys) from `stdin`, because
`execve()` resets `dumpable` to `1` in the kernel. It restores `dumpable = 1`
only when `security.jailer_enabled` is `false`.

##### Seccomp filtering (including `net-on`)

Linux seccomp profiles are allowlists defined across all four targets
(`x86_64`/`aarch64`, `gnu` and `musl`) and compiled to BPF bytecode at build
time. `boxlite-shim` installs the filter with `SECCOMP_FILTER_FLAG_TSYNC` after
optional `gvproxy` setup and before `vmm::create_engine()`, ensuring Go runtime
threads (started via `c-archive` `.init_array`) and the background logging
thread all receive the filter:

- `SeccompRole::Vmm` (`network_backend_spec` is `None`): restricts `socket()` to
  `AF_UNIX`.
- `SeccompRole::VmmNet` (`network_backend_spec` is `Some`, in-process Go
  `gvproxy`): restricts `socket()` to `AF_UNIX`, `AF_INET`, `AF_INET6`, and
  `AF_NETLINK`, and allows `splice`, `sendmmsg`, `recvmmsg`, and `getrlimit`
  (plus `ppoll` on `x86_64`, where `aarch64` already allows `ppoll` in `vmm`).
- All `vmm` and `vmm_net` profiles exclude `io_uring_setup`, `io_uring_register`,
  and `io_uring_enter` so `io_uring` cannot bypass `socket()` or Landlock v4 TCP
  restrictions.
- `prctl` is restricted to a minimal safe `arg0` allowlist that excludes
  `PR_SET_DUMPABLE`, locking startup `dumpable = 0`.
- All four targets (`x86_64`/`aarch64`, `gnu` and `musl`) remove tautological
  `ge 0` catch-all rules, enforce explicit allowlists on `accept4`, `fcntl`,
  and `prctl`, and allow `ioctl`, `mmap`, `futex`, and `rt_sigaction` as
  single explicit unconstrained entries (device `ioctl` is constrained on the
  native backend by Landlock ABI v5+ `IoctlDev` to `/dev/kvm` and optional
  `/dev/net/tun`).
- `musl` profiles allow `SIGTERM (15)` and `SIGSYS (31)` in `tkill` to support
  `raise()`.
- `SIGSYS` uses `sigaction(SA_SIGINFO | SA_ONSTACK | SA_RESETHAND)` in
  `crash_capture.rs`, logs `si_syscall` and `si_arch` in an async-signal-safe
  path when `si_code == SYS_SECCOMP`, unblocks `SIGSYS`, and re-raises under
  `SIG_DFL` without falling back to the allocating crash handler.

The x86_64 profiles allow every syscall the virtio-fs passthrough issues for
guest requests, from `renameat2`, `mknodat` and `syncfs` to `utimensat`,
`fchownat` and `fallocate`; trapping one of them kills the VMM. ACCESS uses
`faccessat2` with `AT_EACCESS` and only read, write and execute mode bits.
`tests/seccomp_virtio_fs.rs` checks successful access and rejected arguments
under the x86_64 filter, alongside `vmm`/`vmm_net` socket-domain probes and
profile invariants across all four targets. ARM64 profiles omit `syncfs` (native
virtio-fs is x86_64-only, and libkrun does not dispatch SYNCFS); ARM64 hardware
coverage is unverified.

##### Checking the bundled Bubblewrap

BoxLite prefers a working `bwrap --version` on `PATH`. To test the bundled
binary directly, run `make test:integration:bwrap` on Linux with the
Bubblewrap submodule initialized, Meson, Ninja, libcap headers, `jq`,
`util-linux` and `strace` with syscall injection support. The host must
allow nested user namespaces, private proc mounts and tracing child
processes. The test needs neither KVM nor a guest image.

When a writable host directory contains `current -> real`, mounting that
directory first exposes the link in the sandbox. Bubblewrap 0.12+ rejects
a second mount onto `current` itself. Use the real child directory as the
read-only source in this layout. A symlink used only as a source can still
work when the sandbox destination is absent.

The bundled build can fall back to remounting via `/proc/self/mountinfo`
when `mount_setattr` returns `ENOSYS`. An outer policy returning `EPERM`
instead causes the jailer's user namespace probe to fail before shim startup.

##### No-fork Linux spawn and atomic cgroup placement

On Linux (`x86_64` and `aarch64`) with either `BwrapSandbox` or
`LandlockSandbox` (or unsandboxed direct spawn), `ShimSpawner` spawns via raw
`clone3(CLONE_VM | CLONE_VFORK | CLONE_INTO_CGROUP)` on a 64 KiB heap-allocated
child stack and raw syscalls (`src/boxlite/src/vmm/controller/linux_spawn.rs`),
avoiding `fork()` page-table duplication, `mmap_lock` contention, and TLB
shootdowns under concurrent box startup. The spawn path introduces no symbols
newer than `GLIBC_2.28` (matching the `manylinux_2_28` distribution floor, with
zero `posix_spawn`, `close_range`, or `clone3` libc symbol dependencies).

In native Landlock mode, `clone3` additionally requests
`CLONE_NEWIPC | CLONE_NEWUTS` (on `EPERM`, only those namespace flags are
stripped and retried with a warning; only when `!require_cgroup` may a
subsequent cgroup-join failure degrade without `CLONE_INTO_CGROUP`, whereas
`require_cgroup = true` always fails closed), runs with a clean minimal `envp`
(`clear_env`), always calls `setsid()` regardless of `detach`, sets
`PR_SET_PDEATHSIG(SIGKILL)` with a `getppid()` race check when `!detach`,
anchors cwd with `chdir("/")`, drops all capabilities via
`drop_all_capabilities_raw()`, and enforces the pre-built Landlock ABI v6
ruleset fd via inline-assembly `restrict_self_raw()` before `execve()`. Extra
inherited FDs are closed with `close_extra_fds()` (preserving the Landlock fd
until `restrict_self_raw()`). The `Command::spawn()` fallback in
`pre_exec.rs` applies the same isolation steps and calls
`CLOSE_RANGE_CLOEXEC` (`set_cloexec_fds_from(3)`) before `dup2`-ing preserved
FDs from pre-duplicated high-FD copies so Rust's internal exec-error pipe stays
open until `execve()` to report isolation failures synchronously.

Kernel and cgroup behavior by case:

- **Linux 5.7+ with writable cgroup v2**: `clone3` sets `CLONE_INTO_CGROUP` so
  the child joins the box cgroup v2 directory atomically at clone time,
  preventing `bwrap --unshare-pid` descendants from escaping the cgroup.
- **Linux 5.3–5.6**: without a cgroup, `clone3(CLONE_VM | CLONE_VFORK)` runs
  directly; with a cgroup, `CLONE_INTO_CGROUP` fails with `E2BIG` (or `ENOSYS`
  on kernels older than 5.3) and falls back seamlessly to
  `std::process::Command`, preserving `pre_exec` cgroup migration.
- **Resource-limit exhaustion vs. best-effort cgroup degradation**: when
  `pids.max` or memory limits cause `clone3` to fail with `EAGAIN` or `ENOMEM`,
  spawn fails hard and never strips `CLONE_INTO_CGROUP` or retries without
  cgroup containment. By contrast, when the cgroup directory cannot be opened
  or is read-only, undelegated, or not a cgroup v2 directory (`EBADF`,
  `EACCES`, `EROFS`, `ENODEV`, `EOPNOTSUPP`, `ENOENT`, `EINVAL`, `EPERM`),
  spawn follows the runtime's best-effort cgroup policy and retries
  `clone3(CLONE_VM | CLONE_VFORK)` without `CLONE_INTO_CGROUP` while logging a
  warning.
- **Other fallbacks**: seccomp-blocked `clone3` (`ENOSYS`/`EPERM`),
  non-`x86_64`/`aarch64` architectures, and custom composite sandboxes fall
  back seamlessly to `std::process::Command`. `Jail::try_command()` is the
  recoverable failure entry point for building confined commands, while
  `Jail::command()` preserves its signature for compatibility: if
  `try_command()` returns an error, it logs the full `BoxliteError` and returns
  a fail-closed `Command` whose `spawn()` fails with `EIO` via an
  async-signal-safe `pre_exec` hook without executing the target binary (callers
  that need the error value or inspect the `Command` without spawning should
  use `Jail::try_command()`).
- **Restart after `cgroup.kill` and stdin failure diagnostics**: `reap_box`
  terminates the box process tree via `cgroup.kill`, which increments the
  cgroup's kernel `kill_seq`; on affected Linux kernels lacking upstream commit
  [`8e3599202166`](https://git.kernel.org/pub/scm/linux/kernel/git/torvalds/linux.git/commit/?id=8e359920216689b3b79e0fe8961a77fe312a511f)
  (unpatched 6.14+ and stable backports carrying the `kill_seq` race fix),
  `clone3(CLONE_INTO_CGROUP)` delivers a spurious `SIGKILL` to the new child
  whenever the parent and target cgroups have different `kill_seq` values.
  To obtain a fresh cgroup inode with `kill_seq == 0`, `setup_cgroup` removes
  and recreates any existing per-box cgroup directory before spawn (briefly
  retrying `EBUSY` while exiting tasks drain; if replacing an existing per-box
  cgroup fails — such as persistent `EBUSY` after the timeout or `EACCES` —
  `prepare()` fails and aborts spawn rather than reusing the old cgroup).
  `ShimController::start` uses `jail.prepare_async()`, whose `EBUSY` backoff
  sleeps via `tokio::time::sleep` so waiting for an exiting cgroup neither
  blocks Tokio worker threads nor continues in a background thread when
  cancelled, while keeping `clone3`/`cmd.spawn()` on the caller thread. When
  writing the JSON config to the shim's stdin pipe fails, `ShimSpawner`
  best-effort logs the child's exit status or signal (if it exits in time) and
  the tail of `shim.stderr` (if readable and non-empty) to the host log
  (`tracing::error!`) while keeping the client-facing error sanitized.

#### macOS Implementation

| Mechanism | Purpose |
|-----------|---------|
| sandbox-exec (Seatbelt) | Kernel-enforced deny-default sandbox profile |
| rlimits | Limit file descriptors, memory, CPU |

**Note**: macOS provides weaker isolation than Linux. Production deployments
requiring maximum security should use Linux.

#### Shared shim cache

The jailer stages the shim and adjacent `libkrunfw.*` files in
`<home>/shims/<digest>/`. Each jailed shim receives read-only access to its
digest directory. The jailer also grants access to the original binary's
library directory for dynamic linking. If staging fails, the jailer runs the
installed shim inside the sandbox; when that fallback binary or adjacent
`libkrunfw.*` entries are symlinks (such as `target/<profile>/runtime/`), the
jailer grants single-file read-only access to each resolved target without
exposing parent directories, and Bubblewrap mounts those resolved files into
`/run/boxlite-shim` so relative symlinks do not dangle.
Custom macOS `sandbox_profile` policies must grant read access to `<home>/shims/`.

Boxes under the same `BOXLITE_HOME` share `boxlite-shim` and `libkrunfw.*`
pages, which read-only binds on Linux and Seatbelt rules on macOS keep
immutable to guests. Sharing eliminates per-box disk copies, avoids `ETXTBSY`
during upgrades, and reduces macOS per-inode code-signature validation overhead.

### Layer 3: Resource Limits

**Mechanism**: cgroups (Linux), rlimits (both platforms)

| Resource | Limit Type | Purpose |
|----------|------------|---------|
| Open files | RLIMIT_NOFILE | Prevent FD exhaustion |
| File size | RLIMIT_FSIZE | Cap growth of individual host files |
| Processes | RLIMIT_NPROC | Prevent fork bombs |
| Memory | RLIMIT_AS | Prevent OOM |
| CPU time | RLIMIT_CPU | Prevent CPU monopolization |

At startup, the jailer sets both `RLIMIT_NOFILE` limits to `ResourceLimits.max_open_files` (default `65536` for virtio-fs inode FDs), clamped to the host process's inherited `rlim_max` when finite so constrained hosts and macOS do not fail with `EPERM`. Inside the guest, container `init` and `exec` processes (both TTY and non-TTY) set `RLIMIT_NOFILE` to `1048576` / `1048576`.

At startup, the jailer sets both `RLIMIT_FSIZE` limits to the configured
`ResourceLimits.max_file_size` in bytes. If the setting is absent, the shim
inherits both limits from the host launcher.

The VMM checks guest block I/O against the current virtual capacity. The host
kernel enforces the shim's soft limit on individual files. A sparse image can
grow in virtual capacity before later writes extend the host file and reach
that limit.

### Layer 4: Environment Sanitization

**Mechanism**: Clear environment variables, close inherited FDs, reset `SIGPIPE`, write `shim.pid`

| Operation | Purpose |
|-----------|---------|
| Close FDs > 2 | Prevent leaking credentials, sockets (preserving explicit FDs such as watchdog FD 3) |
| Reset `SIGPIPE` | Restore `SIG_DFL` before `execve` |
| Write `shim.pid` | Record `<pid>`, `<start_time>`, and `services-mux-v1` before parent spawn returns |
| Clear environment | Prevent leaking API keys, secrets |
| Allowlist env vars | Keep only necessary vars (PATH, RUST_LOG) |

On Linux, the no-fork `clone3` path performs `rlimit` enforcement (`prlimit64`),
`shim.pid` creation, collision-safe low-FD remapping, extra-FD cleanup,
session/process-group setup (native Landlock always calls `setsid()`; `bwrap`
and unsandboxed modes call `setsid()` when detached and `setpgid` when
attached), and `SIGPIPE` reset before `execve` without mutating the parent
process.

## Platform Comparison

| Feature | Linux (`bwrap` / native Landlock) | macOS |
|---------|-----------------------------------|-------|
| Hardware virtualization | KVM | Hypervisor.framework |
| Syscall filtering | Seccomp BPF (`vmm`/`vmm_net` with `TSYNC`) | Sandbox (SBPL) |
| Filesystem isolation | `pivot_root` + mount ns (`bwrap`) or host FS view + Landlock ABI v6 allowlist (native) | Sandbox file rules |
| Network isolation | Host network ns (no `--unshare-net`) + seccomp `socket()` (`bwrap`); Landlock v4 TCP + seccomp `socket()` (native) | Sandbox network rules |
| Cross-process scope | PID/IPC/UTS namespaces (`bwrap`) or Landlock v6 `Scope` + optional IPC/UTS ns (native) | Seatbelt rules |
| Capabilities & UID model | Host UID/GID; explicit cap-drop + `PR_SET_NO_NEW_PRIVS(1)` + `PR_SET_DUMPABLE(0)` (native) | Not supported |
| cgroups | v2 | Not available |
| Resource limits | rlimits + cgroups | rlimits only |

### Security Implications

**Linux**: Defense-in-depth with multiple independent layers. Neither backend
changes the shim UID/GID via `setuid(65534)`; the native backend pairs host UID
ownership with zeroed capabilities, `PR_SET_NO_NEW_PRIVS(1)`,
`PR_SET_DUMPABLE(0)`, Landlock ABI v6 (`AccessFs`/`AccessNet`/`Scope`), and
`TSYNC` seccomp.

**macOS**: Relies primarily on sandbox-exec. Limitations:
- No capability dropping (sandbox runs as current user)
- No network namespace (sandbox rules less granular)
- No cgroups (rlimits only resource control)
- Hypervisor.framework may be less hardened than KVM

## Attack Vectors and Mitigations

### Guest VM Escape

**Attack**: Exploit hypervisor vulnerability to execute code on host.

**Mitigations**:
1. KVM/HVF provides hardware-enforced isolation
2. Shim process runs in jail (even if escaped, still sandboxed)
3. Seccomp limits syscalls available to escaped code
4. Privilege dropping limits damage from successful escape

### Shim Process Compromise

**Attack**: Exploit bug in shim to gain code execution.

**Mitigations**:
1. Shim written in Rust (memory safety)
2. Seccomp filters limit available syscalls
3. Chroot/sandbox limits filesystem access
4. Privilege dropping limits capabilities

### Resource Exhaustion (DoS)

**Attack**: Guest or shim consumes excessive host resources.

**Mitigations**:
1. cgroups limit CPU, memory, PIDs (Linux)
2. rlimits limit FDs, file size, CPU time
3. VM memory limits enforced by libkrun

### Information Disclosure

**Attack**: Guest reads sensitive host data.

**Mitigations**:
1. Environment sanitized (secrets removed)
2. Inherited FDs closed (no leaked handles)
3. Sandbox restricts file read paths
4. Only explicit volume and bind mounts accessible

### Privilege Escalation

**Attack**: Shim attempts to gain root privileges.

**Mitigations**:
1. `PR_SET_NO_NEW_PRIVS(1)` blocks regaining privileges via `setuid` or file caps
2. Explicit capability drop (`drop_all_capabilities_raw`) clears effective,
   permitted, inheritable, ambient, and (when `CAP_SETPCAP` is effective)
   bounding capabilities on the native Linux path
3. Seccomp blocks privileged syscalls (Linux)
4. Sandbox blocks privileged operations (macOS)

### Filesystem Escape

**Attack**: Access files outside allowed paths.

**Mitigations**:
1. `pivot_root` changes filesystem root (`bwrap` backend) or Landlock ABI v6
   allowlist restricts open/read/write/exec/truncate/create/unlink/rename/`ioctl_dev`
   on the host FS view (native backend; note same-UID metadata ops such as
   `chmod`/`chown`/`utimensat`/`setxattr` are not blocked by Landlock ABI v6)
2. Sandbox enforces path whitelist (macOS)
3. Only explicit volume and bind-mount paths accessible
4. Symlink attacks prevented by canonicalization and `O_NOFOLLOW` on required
   writable directories

## Security Properties

### Guaranteed Properties

| Property | Description | Enforcement |
|----------|-------------|-------------|
| Guest isolation | Guests cannot access each other | Separate VMs, separate jails |
| Host protection | Guest cannot directly access host | Virtualization + sandbox |
| Resource fairness | One guest cannot starve others | cgroups, rlimits |
| Minimal privileges | Shim runs with minimal capabilities | Explicit cap-drop + `PR_SET_NO_NEW_PRIVS(1)` (Linux) |

### Best-Effort Properties

| Property | Description | Limitation |
|----------|-------------|------------|
| Side-channel resistance | Timing attacks mitigated | Hardware-dependent |
| Hypervisor hardening | VM escape prevented | Depends on KVM/HVF security |

## Assumptions

### Trusted Components

1. **Host kernel**: Assumed to correctly enforce isolation
2. **KVM/Hypervisor.framework**: Assumed to correctly virtualize
3. **libkrun**: Assumed to correctly implement VMM
4. **BoxLite runtime**: Assumed to correctly spawn jailed processes

### Untrusted Components

1. **Guest code**: Assumed malicious from start
2. **Guest filesystem**: Assumed to contain malicious data
3. **Volume and bind-mount contents**: Assumed potentially malicious

## Non-Goals

The jailer does **not** protect against:

1. **Host kernel vulnerabilities**: Kernel bugs can bypass all isolation
2. **Hardware attacks**: Spectre/Meltdown-class side channels
3. **Physical access**: Attacker with physical host access
4. **Supply chain attacks**: Compromised BoxLite binaries
5. **Operator error**: Misconfigured security options

## Operational Security

### Recommended Configuration

```rust
// Maximum security for untrusted workloads
let security = SecurityOptions::enabled();

// This enables:
// - jailer_enabled: true
// - seccomp_enabled: true (Linux)
// - chroot_enabled: true (Linux)
// - close_fds: true
// - sanitize_env: true
// - resource_limits: restrictive defaults
```

### Debugging Sandbox Issues

#### Linux
```bash
# Check seccomp denials
dmesg | grep -i seccomp

# Check namespace isolation
ls -la /proc/<pid>/ns/
```

#### macOS
```bash
# Check sandbox violations
log show --predicate 'subsystem == "com.apple.sandbox"' --last 5m
```

## References

- [Firecracker Design](https://github.com/firecracker-microvm/firecracker/blob/main/docs/design.md)
- [Firecracker Jailer](https://github.com/firecracker-microvm/firecracker/blob/main/docs/jailer.md)
- [Apple Sandbox Guide](https://reverse.put.as/wp-content/uploads/2011/09/Apple-Sandbox-Guide-v1.0.pdf)
- [Linux Namespaces](https://man7.org/linux/man-pages/man7/namespaces.7.html)
- [Seccomp BPF](https://www.kernel.org/doc/html/latest/userspace-api/seccomp_filter.html)
