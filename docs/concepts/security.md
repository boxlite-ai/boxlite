# Security

Defense-in-depth security layer that sandboxes the shim process, inspired by Firecracker's jailer.
Provides OS-level isolation on top of hardware virtualization.

**Key responsibilities:**

- OS-level process isolation for shim
- Syscall filtering and sandboxing
- Resource limit enforcement
- Environment sanitization

**Security layers:**

**Linux:**
Two peer backends behind `CompositeSandbox`, selected via
`BOXLITE_LINUX_SANDBOX=bwrap|native|landlock|auto` (default: `bwrap`; `native`
and `landlock` fail closed below Landlock ABI v6; `auto` warns and falls back
to `bwrap` when available, or fails closed if neither is available; invalid
values fail closed):

- **Filesystem & scope:** Bubblewrap namespaces + `pivot_root` (`bwrap`), or
  strict Landlock ABI v6 minimal allowlist + `Scope` (`SIGNAL`,
  `ABSTRACT_UNIX_SOCKET`) over the host filesystem view with
  `CompatLevel::HardRequirement` (`native`, no `pivot_root`).
- **Syscall filtering:** Seccomp BPF allowlists applied with
  `SECCOMP_FILTER_FLAG_TSYNC` when `network_backend_spec` is `None`
  (`SeccompRole::Vmm`) or `Some` (`SeccompRole::VmmNet`, covering in-process Go
  `gvproxy` threads). All profiles exclude `io_uring_setup`/`register`/`enter`.
- **Capabilities & dumpability:** Host UID/GID ownership model (no
  `setuid(65534)`). On the native backend, root zeroes all five capability sets
  (`CapEff`/`CapPrm`/`CapInh`/`CapAmb`/`CapBnd`); non-root (without
  `CAP_SETPCAP`) zeroes `CapEff`/`CapPrm`/`CapInh`/`CapAmb` and locks
  `PR_SET_NO_NEW_PRIVS(1)`. Both backends call `PR_SET_DUMPABLE(0)` at
  `boxlite-shim` entry before reading stdin secrets.
- **Resource limits:** cgroups v2 and rlimits (atomic `CLONE_INTO_CGROUP` when
  supported).

| Isolation layer | Linux (`bwrap`, default) | Linux (`native` Landlock) |
| --- | --- | --- |
| Filesystem | Mount ns (implicit) + `pivot_root` | Host FS view + Landlock ABI v6 allowlist + `PathKind` (RW dirs strip `IoctlDev`/`MakeChar`/`MakeBlock`) |
| Process / IPC / UTS | `--unshare-user`, `--unshare-pid`, `--unshare-ipc`, `--unshare-uts` | ABI v6 `Scope` (`SIGNAL`, `ABSTRACT_UNIX_SOCKET`); optional `CLONE_NEWIPC \| CLONE_NEWUTS` |
| Network | Host network ns (no `--unshare-net`) + seccomp `socket()` | ABI v4 `AccessNet` (TCP denied when `!security.network_enabled`) + seccomp `socket()` |
| Seccomp | `vmm` / `vmm_net` with `TSYNC` | `vmm` / `vmm_net` with `TSYNC` |
| Capabilities / dumpable | Host UID/GID + `PR_SET_DUMPABLE(0)` | Host UID/GID + cap-drop (5 sets as root; 4 sets + `NNP=1` non-root) + `PR_SET_DUMPABLE(0)` |

Native Landlock ABI v6 does not hide the host filesystem tree, does not block
same-UID path-based metadata calls (`chmod`, `chown`, `utimensat`, `setxattr`),
and `Scope::AbstractUnixSocket` does not restrict pathname Unix socket
`connect()`. Use the default `bwrap` backend for multi-tenant workloads that
require strong filesystem view hiding or pathname Unix socket isolation.

**macOS:**
- sandbox-exec (Seatbelt) for kernel-enforced sandboxing
- rlimits for resource constraints

**Architecture:**

```text
┌─────────────────────────────────────────────────────────────────────┐
│                              HOST OS                                │
│  ┌───────────────────────────────────────────────────────────────┐  │
│  │                      JAILER BOUNDARY                          │  │
│  │  ┌─────────────────────────────────────────────────────────┐  │  │
│  │  │                  SHIM PROCESS (sandboxed)               │  │  │
│  │  │  ┌───────────────────────────────────────────────────┐  │  │  │
│  │  │  │              VM (libkrun/KVM)                     │  │  │  │
│  │  │  │  ┌─────────────────────────────────────────────┐  │  │  │  │
│  │  │  │  │            GUEST (untrusted)                │  │  │  │  │
│  │  │  │  └─────────────────────────────────────────────┘  │  │  │  │
│  │  │  └───────────────────────────────────────────────────┘  │  │  │
│  │  └─────────────────────────────────────────────────────────┘  │  │
│  └───────────────────────────────────────────────────────────────┘  │
└─────────────────────────────────────────────────────────────────────┘
```

**Configuration:**

```rust
use boxlite::{AdvancedBoxOptions, BoxOptions, SecurityOptions};

// Most users don't need to configure security — defaults prioritize compatibility
// For advanced users who need maximum isolation:
let opts = BoxOptions {
    advanced: AdvancedBoxOptions {
        security: SecurityOptions::enabled(),
        ..Default::default()
    },
    ..Default::default()
};
```

See the [jailer threat model](../../src/boxlite/src/jailer/README.md) for isolation boundaries,
and [jailer network permissions](../contributing/architecture/jailer-network-permissions.md)
for guest networking and host access.

## Shim binary cache

Jailed boxes in the same runtime home share a content-addressed cache of the shim
binary and its firmware. On a cache miss, singleflight staging lets concurrent
requests for the same shim source and cache reuse one build. Per-source file
locks and stable digest memos live in `<runtime home>/shims.sources`, next to
`<runtime home>/shims`, so lock state never appears among the 16-digit hex
generation directories. The builder copies the files into a unique staging
directory, writes the `.complete` marker, and atomically renames the directory
into place so readers never see a partially staged generation.

In-process `RwLock`s let cache hits read the digest memo and validate staged
entries concurrently. Memo updates, publication, and marker refreshes use
exclusive access to their respective state. During `cleanup_stale`, the
in-process `LIFECYCLE_LOCK` write lock is acquired only in `retire_if_stale` to
re-check expiration and atomically rename a stale directory out of the cache
namespace; directory scanning, initial metadata checks, and deleting moved-out
directories or expired `.staging.*` orphan directories run outside the lock, and
the lock applies only within a single process. Staging also bounds how long it
waits on the in-process singleflight and per-source file locks, falling back to
the original shim if the timeout expires.

On a cache hit, the `.complete` marker (`STAMP`) is refreshed only when its
modification time is at least 60 seconds old. The cache uses metadata already
read during validation, avoiding a separate stat for the refresh decision and
skipping most mtime update syscalls. Cache hits still validate the staged files.
