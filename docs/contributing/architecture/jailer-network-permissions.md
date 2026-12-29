# 1079: Jailer network permission fix

[#1079](https://github.com/boxlite-ai/boxlite/pull/1079) fixes
[#1072](https://github.com/boxlite-ai/boxlite/issues/1072).

## Three settings

- `network.mode` decides whether the guest network backend is created
  ([definition](../../../src/boxlite/src/runtime/options.rs#L730-L761),
  [creation](../../../src/boxlite/src/litebox/init/tasks/vmm_spawn.rs#L350-L365)).
- `security.networkEnabled` controls whether the jailer grants host-side IP
  networking to the shim
  ([definition](../../../src/boxlite/src/runtime/advanced_options.rs#L170-L176),
  [propagation](../../../src/boxlite/src/jailer/mod.rs#L595-L603)).
- `security.jailerEnabled` controls whether the host sandbox is enabled. When
  it is disabled, `networkEnabled` has no effect
  ([check](../../../src/boxlite/src/jailer/mod.rs#L399-L415)).

## Eight combinations

Bold rows are the three behavior changes made by 1079:

| `network.mode` | `networkEnabled` | `jailerEnabled` | Before 1079 | After 1079 |
| --- | --- | --- | --- | --- |
| `enabled` | `true` | `true` | Guest networking with jailer. | Unchanged. |
| `enabled` | `true` | `false` | Guest networking without jailer. | Unchanged. |
| `enabled` | `false` | `true` | **Seatbelt denied AF_UNIX; startup failed.** | **Rejected at creation.** |
| `enabled` | `false` | `false` | **Guest networking remained enabled; silent fail-open.** | **Rejected at creation.** |
| `disabled` | `true` | `true` | No guest network; jailer enabled. | Unchanged. |
| `disabled` | `true` | `false` | No guest network; jailer disabled. | Unchanged. |
| `disabled` | `false` | `true` | **AF_UNIX control plane denied; startup failed.** | **AF_UNIX allowed; startup succeeds.** |
| `disabled` | `false` | `false` | No guest network; jailer disabled. | Unchanged. |

## Three behavior changes

### Reject two contradictory configurations

`BoxliteRuntime::create()` and `get_or_create()` call `sanitize_common()` first
([creation boundary](../../../src/boxlite/src/runtime/core.rs#L284-L314)). This
condition covers both `enabled / false / true` and `enabled / false / false`:

```rust
if !self.advanced.security.network_enabled
    && matches!(self.network, NetworkSpec::Enabled { .. })
```

The check is implemented in
[`runtime/options.rs`](../../../src/boxlite/src/runtime/options.rs#L592-L609). It
intentionally ignores `jailer_enabled`, preventing a disabled jailer from
silently turning the configuration into a fail-open.

### Allow AF_UNIX for a network-disabled box

`disabled / false / true` still creates no guest network backend
([vmm_spawn.rs](../../../src/boxlite/src/litebox/init/tasks/vmm_spawn.rs#L350-L365)).
The jailer collects the exact AF_UNIX bind/connect paths required by the box
([jailer/mod.rs](../../../src/boxlite/src/jailer/mod.rs#L548-L584)). Seatbelt always
grants those paths but still omits the IP networking policy
([policy branch](../../../src/boxlite/src/jailer/sandbox/seatbelt.rs#L243-L256),
[exact grants](../../../src/boxlite/src/jailer/sandbox/seatbelt.rs#L340-L375)).

The box can therefore start while the guest remains offline.

## Native Linux jailer network boundaries

On Linux, two settings govern distinct layers:

- `network_backend_spec` (derived from `network.mode`) selects the seccomp
  role installed by `boxlite-shim` with `SECCOMP_FILTER_FLAG_TSYNC` after
  optional `gvproxy` setup and before `vmm::create_engine()`.
- `security.network_enabled` controls Landlock ABI v4 `AccessNet` and host
  network device/resolver file grants (`/dev/net/tun` and
  `/etc/{hosts,nsswitch.conf,resolv.conf}`).

All four targets (`x86_64`/`aarch64`, `gnu` and `musl`) define both `vmm` and
`vmm_net`, remove tautological `ge 0` catch-all rules, enforce explicit
allowlists on `accept4`, `fcntl`, and `prctl` (excluding `PR_SET_DUMPABLE`),
allow `ioctl`, `mmap`, `futex`, and `rt_sigaction` as single explicit
unconstrained entries (with device `ioctl` restricted on the native backend by
Landlock ABI v5+ `IoctlDev` to `/dev/kvm` and optional `/dev/net/tun`), and
exclude `io_uring_setup`, `io_uring_register`, and `io_uring_enter` so
`io_uring` cannot bypass `socket()` or Landlock v4 TCP restrictions:

| Setting | Mechanism | Allowed access |
| --- | --- | --- |
| `network_backend_spec` is `None` | `SeccompRole::Vmm` (`TSYNC`) | `socket(AF_UNIX)` only (blocks UDP/ICMP/raw sockets); baseline VMM + virtio-fs allowlist (no `syncfs` on `aarch64`) |
| `network_backend_spec` is `Some` | `SeccompRole::VmmNet` (`TSYNC`) | `socket()` restricted to `AF_UNIX`, `AF_INET`, `AF_INET6`, `AF_NETLINK`; adds `splice`, `sendmmsg`, `recvmmsg`, `getrlimit` (plus `ppoll` on `x86_64`; `aarch64` already allows `ppoll` in `vmm`) |
| `security.network_enabled = false` | Landlock ABI v4 `AccessNet` + v6 `Scope` | Denies all TCP `bind`/`connect`; isolates `SIGNAL` and `ABSTRACT_UNIX_SOCKET` |
| `security.network_enabled = true` | Landlock ABI v6 `Scope` (no `AccessNet`) | Omits `AccessNet` for dynamic outbound/forwarding; grants `/dev/net/tun` (`ReadFile \| WriteFile \| IoctlDev`) and `/etc/{hosts,nsswitch.conf,resolv.conf}` (grants canonical parent dir `ReadFile` only for trusted resolver dirs: `/run/systemd/resolve`, `/var/run/systemd/resolve`, `/run/NetworkManager`, `/var/run/NetworkManager`, `/run/resolvconf`, `/var/run/resolvconf`, `/run/connman`, `/var/run/connman`) |

With `NetworkSpec::Disabled` and `security.network_enabled = true`, Landlock
omits `AccessNet` and grants `/dev/net/tun` plus resolver files, while seccomp
remains `SeccompRole::Vmm` (`socket(AF_UNIX)` only).

Note on Unix sockets: Landlock `Scope::AbstractUnixSocket` restricts abstract
Unix sockets only — it does **not** restrict pathname Unix socket `connect()`.
For workloads requiring pathname Unix socket isolation or hidden host
filesystem views, use the default `bwrap` backend (which shares the host
network namespace without `--unshare-net` while isolating mount, user, PID,
IPC, and UTS namespaces).

## VMM control and checkpoint permissions

- **macOS (Seatbelt):** The shim can bind the exact `vmm.sock` path (including both the binding symlink and resolved-inode path aliases, without granting `connect`, even when guest networking is disabled) to receive VMM control requests. Non-static ancestor directories of authorized paths receive exact-literal `file-read-metadata` access for path canonicalization without granting directory listing, content read, or write permissions on those ancestors.
- **Linux x86-64 (seccomp):** The GNU and musl VMM filters cover dual-file (`state` and raw `memory`) Native VMM checkpoint save/restore and the `vmm.sock` control plane: `rmdir` cleans up transient `TempDir` directories, `fchmodat` sets `0600` permissions, `renameat2` atomically writes checkpoint state, `unlinkat` removes transient or superseded files, `mmap` and `madvise` back `MAP_PRIVATE` memory restoration, `bind`/`listen`/`accept4` serve the control socket, and `ftruncate`/`lseek`/`pread64`/`pwrite64`/`fsync` perform file I/O. Both filters retain the `AT_EACCESS`-bounded `faccessat2` contract and reject unconstrained `faccessat`.
- **Linux jailed checkpoint restore (bwrap or native Landlock + cgroup v2):** Before spawning a jailed restore, `jailer::verify_jailed_restore_ready()` requires Linux cgroup v2 and an absent or empty per-box `cgroup.procs` (`Unsupported` on non-Linux or cgroup v1, `InvalidState` when live PIDs remain, `Engine` on non-directory/symlinked/unreadable/incomplete cgroup paths). `ShimSpawner::spawn_with_permit()` passes `require_cgroup = true` to `jail.prepare_async()`, so an unavailable Linux sandbox, unconfigured composite sandbox, or cgroup v2 setup error fails closed instead of degrading without a cgroup. On `stop()` of a `Paused` jailed Linux box, `jailer::reap_box_and_verify_empty()` drains `cgroup.procs` before `Stopped` is committed.
