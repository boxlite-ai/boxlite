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

| Mechanism | Purpose |
|-----------|---------|
| Namespaces | Isolate mount, PID, network, IPC, UTS |
| Chroot/pivot_root | Restrict filesystem view |
| Seccomp | Whitelist allowed syscalls |
| Privilege dropping | Run as unprivileged uid/gid |
| cgroups v2 | Limit CPU, memory, PIDs |

Linux seccomp profiles are allowlists, so any syscall used by the VMM must be
listed explicitly. The x86_64 profiles allow every syscall the virtio-fs
passthrough issues for guest requests, from `renameat2`, `mknodat` and `syncfs`
to `utimensat`, `fchownat` and `fallocate`; trapping one of them kills the VMM.
ACCESS uses `faccessat2` with `AT_EACCESS` and only read, write and execute mode
bits. `tests/seccomp_virtio_fs.rs` checks successful access and rejected arguments
under the x86_64 filter, alongside the other syscall admission probes. The ARM64
probe covers `renameat2` and `mknodat`; ARM64 hardware coverage is unverified.
ARM64 profiles omit `syncfs`: native virtio-fs is x86_64-only, and libkrun does
not dispatch SYNCFS.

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

On Linux (`x86_64` and `aarch64`) with a Bubblewrap-only sandbox (or
unsandboxed direct spawn), `ShimSpawner` spawns via raw
`clone3(CLONE_VM | CLONE_VFORK | CLONE_INTO_CGROUP)` on a 64 KiB heap-allocated
child stack and raw syscalls (`src/boxlite/src/vmm/controller/linux_spawn.rs`),
avoiding `fork()` page-table duplication, `mmap_lock` contention, and TLB
shootdowns under concurrent box startup. The spawn path introduces no symbols
newer than `GLIBC_2.28` (matching the `manylinux_2_28` distribution floor, with
zero `posix_spawn`, `close_range`, or `clone3` libc symbol dependencies). Inside
`linux_spawn::child_entry`, the child calls `close_extra_fds()` before
`write_pid_file()` so inherited parent file descriptors are released before
opening the PID file under high concurrency or tight `RLIMIT_NOFILE` limits.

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
session/process-group setup (`setsid` when detached, `setpgid` when attached),
and `SIGPIPE` reset before `execve` without mutating the parent process.

## Platform Comparison

| Feature | Linux | macOS |
|---------|-------|-------|
| Hardware virtualization | KVM | Hypervisor.framework |
| Syscall filtering | Seccomp (BPF) | Sandbox (SBPL) |
| Filesystem isolation | pivot_root + namespaces | Sandbox file rules |
| Network isolation | Network namespace | Sandbox network rules |
| Privilege dropping | setuid/setgid | Not supported |
| cgroups | v2 | Not available |
| Resource limits | rlimits + cgroups | rlimits only |

### Security Implications

**Linux**: Full defense-in-depth with multiple independent layers.

**macOS**: Relies primarily on sandbox-exec. Limitations:
- No privilege dropping (sandbox runs as current user)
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
1. Seccomp blocks setuid/setgid syscalls
2. Privilege already dropped to unprivileged user
3. Capabilities dropped (Linux)
4. Sandbox blocks privileged operations (macOS)

### Filesystem Escape

**Attack**: Access files outside allowed paths.

**Mitigations**:
1. pivot_root changes filesystem root (Linux)
2. Sandbox enforces path whitelist (macOS)
3. Only explicit volume and bind-mount paths accessible
4. Symlink attacks prevented by canonicalization

## Security Properties

### Guaranteed Properties

| Property | Description | Enforcement |
|----------|-------------|-------------|
| Guest isolation | Guests cannot access each other | Separate VMs, separate jails |
| Host protection | Guest cannot directly access host | Virtualization + sandbox |
| Resource fairness | One guest cannot starve others | cgroups, rlimits |
| Minimal privileges | Shim runs with minimal capabilities | Privilege dropping |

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
