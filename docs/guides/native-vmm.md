# Native VMM engine

The native engine runs a box on BoxLite's own VMM (`boxlite-vmm`) instead of
the default `libkrun` engine. It currently targets Linux x86_64 and supports
virtio-blk, reporting balloon, vsock, aggregate virtio-fs, Linux gvproxy
networking, and virtio-console. On Linux x86_64, `boxlite-shim` embeds the
standard pinned ELF64 guest kernel and uncompressed `newc` cpio initramfs
directly into its `.rodata` section at compile time via `include_bytes!`
(without writing sidecar files to `runtime/` or `shim_cache`, and without
duplicating them into `libboxlite`). When building from source, run
`make runtime` or `make runtime:debug` first; a bare `cargo build` does not
prepare the built-in kernel and initramfs. It receives the guest ready
notification and can initialize and execute an Alpine box without a separate
`CustomKernel` opt-in. `EngineCapabilities` advertises `builtin_kernel` and
`builtin_initramfs` as `true` for Native on Linux x86_64, while Libkrun
behavior is unchanged. Unsupported requests fail explicitly: non-ELF kernels,
a disk guest rootfs, a virtio-fs root, and datagram network backends. On Linux x86_64
builds with the `native` feature, both unjailed boxes (`jailer_enabled = false`)
and jailed boxes (`jailer_enabled = true`) on cgroup v2 support full memory
checkpoint export (`ExportOptions::full()`) and cross-box restore
(`runtime.import_box`). Jailed restore verifies the per-box cgroup v2
`cgroup.procs` is absent or empty before launch, refuses silent degradation if
cgroup v2 setup fails, and waits for `cgroup.procs` to drain on `stop()` of a
`Paused` box; non-Linux hosts, cgroup v1 hosts, and non-empty cgroups fail
closed.

Selecting a VMM (`libkrun` or `native`) is a formal local-runtime option on
`create` and `run`. Overriding the bundled kernel via `--kernel` or
`advanced.kernel` requires the `custom-kernel` RC feature (for example, build
the pinned kernel with `make vmm:boot` and pass
`target/vmm/boot/x86_64/vmlinux`). Runtime directory mounts (`boxlite mount`
/ `box.mount()`) require a Linux x86_64 native box without `CAP_SYS_ADMIN`.

## Selecting the VMM

### CLI

```bash
boxlite run --vmm native --rm alpine:latest echo hello

boxlite inspect -f '{{.Vmm}}' <box-id>
```

To override the embedded kernel, pass `BOXLITE_EXPERIMENTAL=custom-kernel`
along with `--kernel /absolute/path/to/vmlinux --kernel-format elf`.
Use `--vmm libkrun` to request libkrun explicitly, or omit `--vmm` to keep
the default (`libkrun`). `--vmm` is supported by the local runtime only and
cannot be combined with `--checkpoint`.

### Rust

```rust
use boxlite::{BoxOptions, BoxliteOptions, BoxliteRuntime, VmmKind};

let runtime = BoxliteRuntime::new(BoxliteOptions::default())?;

let mut options = BoxOptions::default();
options.advanced.vmm = Some(VmmKind::Native);

let box_ = runtime.create(options, None).await?;
assert_eq!(box_.info().await?.vmm, Some(VmmKind::Native));
```

To override the bundled kernel with a custom image (for example one built with
`make vmm:boot` at `target/vmm/boot/x86_64/vmlinux`), enable
`ExperimentalFeature::CustomKernel` via `RuntimeBuilder` and configure
`advanced.kernel` via `boxlite::experimental::custom_kernel::configure`. See
[Custom kernel](./custom-kernel.md) for initramfs and kernel requirements.

### SDKs

Every SDK selects the VMM on `AdvancedBoxOptions` (`"libkrun"` or `"native"`,
unset for default) for local runtimes and exposes the persisted VMM on `BoxInfo`
(empty / unset for REST boxes):

- **Python**: `BoxOptions(image="alpine:latest", advanced=AdvancedBoxOptions(vmm="native"))`, read via `info.vmm` (`None` over REST).
- **Node/TS**: `{ image: "alpine:latest", advanced: { vmm: "native" } }` (`BoxVmm = "libkrun" | "native"`), read via `info.vmm` (`undefined` over REST).
- **Go**: `advanced.SetVmm(boxlite.VmmNative)` (or `boxlite.VmmLibkrun`), read via `info.Vmm` (`""` over REST).
- **C**: `boxlite_advanced_options_set_vmm(advanced, "native", &error)`, read via `info->vmm` (`NULL` over REST).

The VMM choice is persisted with the box and is immutable after creation:
`get_or_create` refuses to reuse a box running on a different VMM, and a
request without a `vmm` asks for the default `libkrun` VMM, so it does not
reuse a native box either. The REST runtime rejects `advanced.vmm` (`Unsupported`),
and uploaded archives containing `advanced.vmm` are rejected on REST import.

## Memory footprint

Three mechanisms keep steady-state host RSS low for Linux x86_64 native boxes:

- **Guest binary size optimization.** For release builds,
  `scripts/build/build-guest.sh` passes `opt-level=z`, `codegen-units=1`, and
  `lto=fat` to `cargo build` (each overridable via
  `CARGO_PROFILE_RELEASE_OPT_LEVEL`, `CARGO_PROFILE_RELEASE_CODEGEN_UNITS`, and
  `CARGO_PROFILE_RELEASE_LTO`). It keeps the default `panic=unwind` strategy
  because `clone` and `zygote` in `boxlite-guest` rely on `catch_unwind`.
- **Finer balloon free-page reporting.** The default native kernel command line
  passes `page_reporting.page_reporting_order=6` (256 KiB reporting granularity)
  so `virtio_balloon` reclaims fragmented free blocks after `free_initrd_mem()`.
  Per Linux `mm/page_reporting.c` (`PAGE_REPORTING_CAPACITY (32) << order`),
  this lowers the expected zone reporting watermark from 128 MiB (order 10) to
  8 MiB (order 6). A custom `command_line` replaces the default command line and
  overrides this setting.
- **Releasing embedded boot assets after load.** `boxlite-shim` emits
  `BUILTIN_KERNEL` and `BUILTIN_INITRAMFS` as `pub static` items so each
  `include_bytes!` payload lives once in `.rodata`, and passes them through
  `unsafe { BuiltinBootAssets::from_embedded_rodata(...) }`. Right after
  `Vm::new()` copies those `BootBlob::Bytes` slices into guest RAM in
  `NativeVmmInstance::run()`, and before `vm.run()`, the native engine calls
  `madvise(MADV_DONTNEED)` on the strictly interior page-aligned subranges of
  those read-only, file-backed `.rodata` mappings. Slices passed via the safe
  `BuiltinBootAssets::new(...)` constructor are never advised.

## Nested KVM

On Linux x86_64, rebuild the kernel with `make vmm:boot:host`, then rebuild
the runtime (`make runtime` or `make runtime:debug`) to embed the new kernel
into `boxlite-shim`, or pass it explicitly via
`ExperimentalFeature::CustomKernel` and `advanced.kernel`.
Enable `ExperimentalFeature::NestedVirtualization` (and add
`ExperimentalFeature::CustomKernel` only when overriding the built-in kernel),
keeping these permissions on restart. Before creating the box, set
`options.advanced.vmm = Some(VmmKind::Native)` and call
`boxlite::experimental::nested_virtualization::configure(&mut options)`.

The host must enable nested KVM and expose VMX or SVM in its supported guest
CPUID. Build KVM and the matching vendor driver into the guest kernel.

Native uses the same device mapping as libkrun. The workload receives the
guest's `/dev/kvm` and opens it with its own credentials and resource limits.

Native hides VMX and SVM and omits the device by default.
Linux x86_64 native boxes with nesting enabled support full memory checkpoint
export, import, and restore (including jailed restore on cgroup v2) using V5
snapshots carrying VMX/SVM `X86NestedState`. The destination host must enable
matching-vendor nested KVM and report sufficient `KVM_CAP_NESTED_STATE`
capacity; snapshots that advertise VMX/SVM without `nested_state` fail closed,
and REST or `ArchiveImportPolicy::UntrustedRemote` imports remain blocked.

Run `make test:integration:vmm:nested` with a static C toolchain and Python 3.
It runs the ignored nested KVM unit tests in `boxlite-hypervisor`
(`kvm_nested_vcpu_round_trips_and_rejects_missing_nested_state`) and
`boxlite-vmm` (`snapshot::tests::restore::nested_kvm_export_restore_and_reexport`),
then runs `native_nested` to check isolation alongside an ordinary box, run a
child vCPU to `KVM_EXIT_HLT`, boot the pinned Linux kernel with two child vCPUs
(and after restart), round-trip unjailed V5 full memory checkpoints twice,
restore a jailed V5 checkpoint on cgroup v2, and export/restore an active L2
guest.

## Application-level snapshot fast create

On Linux x86_64 with the Native VMM, BoxLite supports lazy template
pre-warming and read-only-hit fast-create driven by the internal
`BOXLITE_APP_SNAPSHOTS` environment variable. `BoxliteRuntime::new()` only
parses and validates the configuration and template directory path (without
pulling images, booting VMs, building templates, or spawning extra threads).
On the runtime's first `create()` or `get_or_create()` call, a
`tokio::sync::OnceCell` lazily pre-warms all configured profiles and atomically
publishes templates under `<app_snapshots_dir>/<key>/meta.json` before
returning. Concurrent initial `create()` calls coalesce onto that single
initialization. Matching boxes (`start()`) then read the published template and
fast-restore instead of running a full cold boot. Creating a box (`create()`)
only persists it in `Configured` state; template lookup and restore happen
during startup.

When a matching template is absent or pre-warming has not succeeded, regular
boxes perform a plain cold boot directly—they never run `warmup_cmd`, never
acquire a template creation lock, and never implicitly capture a template.

### Prerequisites and eligibility

A regular box is eligible for read-only application-level snapshot restore
when all of the following hold:

- Linux x86_64 host running with the `native` feature and `VmmKind::Native`.
- Application snapshots enabled via `BOXLITE_APP_SNAPSHOTS` (see
  [Configuration](../reference/configuration.md#boxlite_app_snapshots)), matching
  a configured profile on `image` (exact, normalized OCI reference, or
  same-repository `@sha256:` candidate verified through the 32-field template
  key), `cpus`, `memory_mib`, `disk_size_gb`, `max_cpus`,
  `boot_memory_limit_mib`, `network_enabled`, and `nested_virtualization`.
- Built-in pinned ELF64 kernel and uncompressed `newc` cpio initramfs embedded
  in `boxlite-shim` (or an optional direct-boot ELF override via
  `options.advanced.kernel` with `KernelFormat::Elf`), with no guest rootfs
  disk (`guest_rootfs: None`) and a single `[vda (Qcow2, rw)]` block layout.
- `RootfsSpec::Image(_)` started through the standard managed-container path
  (internal auto-start bootstrap mode), without rootfs reuse or checkpoint
  restore. Nested virtualization is supported when both the runtime enables
  `ExperimentalFeature::NestedVirtualization` and the matching profile sets
  `nested_virtualization: true`; templates are strictly isolated by
  `nested_virtualization` (never shared across `true` and `false`).
- No container-level overrides (7 fields): `cmd` (`is_some()`), `entrypoint`
  (`is_some()`), `working_dir` (`is_some()`), `user` (`is_some()`),
  `tty: true`, `advanced.privileged: true`, or non-empty
  `advanced.capabilities`.
- No `options.mounts`, `ports`, or `secrets`, and mount declarations must
  contain only plain creation-time host directory or single-file volumes
  (`Mounts::has_only_plain_creation_volumes()`); managed volumes
  (`managed_volume`), `sub_path` (`ManagedSubDirectory`), cloud volumes, and
  runtime mount changes are rejected at preflight and profile matching via
  `plain_volumes_only`.
- `options.env`, plain host `options.volumes` (read-only or read-write,
  directory or single-file), `outbound_policy` (a fresh host-side gvproxy is
  created per restore), and `inbound_network` (metadata field) are allowed on
  matching boxes and are excluded from the template key; dynamic volumes and
  `env` are applied after restore via `Container.PostRestore` (see below).
  `build_post_restore_mounts` keeps the `ManagedSubDirectory` rejection as
  defense in depth, and dynamic `PostRestore` mounts do not currently run
  cold-boot auto-idmap. On warm restore hits, `ctx.confirmed` is cleared so
  creation-time volumes cannot be removed online with `mount().remove()` and
  require stopping the box first.
- For jailed boxes (`jailer_enabled = true`), cgroup v2 must be available and
  ready for restore; otherwise the box skips application snapshots.

Boxes that do not satisfy these conditions follow the standard cold-boot path.

### Configuration and lazy pre-warming

Configure fixed profiles via the internal `BOXLITE_APP_SNAPSHOTS` JSON
environment variable. Every profile requires `image`, `cpus`, and `memory_mib`;
`disk_size_gb`, `max_cpus`, and `boot_memory_limit_mib` match strictly (`None`
matches only `None`). Multiple profiles sharing the same base spec can coexist
with distinct `(max_cpus, boot_memory_limit_mib)` boot limits.

By default, templates are stored in `{BOXLITE_HOME}/app-snapshots`. Set `dir`
to an absolute path to store them elsewhere. Leave `kernel` as `null` to use
the built-in embedded kernel and initramfs, or to inherit a trimmed non-empty
`BOXLITE_NATIVE_KERNEL_PATH` from the process environment when present. Set
`security_enabled` to `true` (default) for full jailer defaults, or `false`
in environments without bubblewrap permissions.

```json
{
  "enabled": true,
  "dir": null,
  "kernel": null,
  "security_enabled": true,
  "profiles": [
    {
      "image": "ghcr.io/boxlite-ai/boxlite-agent-node:v0.1.0",
      "cpus": 1,
      "memory_mib": 256,
      "disk_size_gb": 10,
      "max_cpus": 4,
      "boot_memory_limit_mib": 8192,
      "network_enabled": true,
      "nested_virtualization": false,
      "warmup_cmd": null,
      "warmup_timeout_secs": 60
    }
  ]
}
```

Parsing and pre-warming are fail-open:

- Invalid JSON or failed field/directory validation logs `tracing::warn!` and
  disables application snapshots without failing `BoxliteRuntime::new()`.
- On non-Linux-x86_64 hosts or builds without the `native` feature, pre-warming
  logs and returns without blocking runtime initialization or box creation.
- When `BOXLITE_APP_SNAPSHOTS` is valid and enabled, `BoxliteRuntime::new()`
  validates the template directory path and stores the configuration without
  pulling images, booting VMs, building templates, or spawning threads.
- On the first `create()` or `get_or_create()` call, `tokio::sync::OnceCell`
  runs sequential pre-warming for all configured profiles once per runtime.
  Concurrent initial calls wait on the same initialization; subsequent calls
  skip initialization immediately.
- Before completing initialization, BoxLite checks `shutdown_token` between
  profiles and drains pending rollback cleanup so any failed builder box is
  completely torn down. Once initialization completes, every successfully
  prepared template is atomically published at
  `<app_snapshots_dir>/<key>/meta.json`.
- Per-profile success (new or reused) is logged via `tracing::info!` (with
  `image`, `key`, `reused`, and `template_dir`). Per-profile failures log
  `tracing::warn!` and continue pre-warming remaining profiles without blocking
  regular cold boots.
- Supplying a custom kernel path (via `kernel` or `BOXLITE_NATIVE_KERNEL_PATH`)
  checks `ExperimentalFeature::CustomKernel`, `KernelOptions::sanitize()`, and
  the `\x7fELF` magic header; omitting it uses the built-in embedded kernel and
  initramfs anchored by the `boxlite-shim` fingerprint.

### Pre-warm and hit restore flow

1. **Lazy pre-warming (`BOXLITE_APP_SNAPSHOTS`):**
   - For each profile, BoxLite pins the image manifest digest, applies
     `profile.max_cpus` and `profile.boot_memory_limit_mib` to the builder
     options, and computes the deterministic 32-field template key
     (`app-v1-<sha256[..32]>`), which includes `max_cpus`, the derived hotplug
     memory ceiling, and `warmup_cmd` (and excludes `warmup_timeout_secs`). For
     the default built-in kernel and initramfs, the `boxlite-shim` binary
     fingerprint anchors both embedded assets without requiring a separate guest
     rootfs disk.
   - BoxLite acquires the per-key in-process mutex and cross-process `flock`
     (`.{key}.lock`), then double-checks whether a valid template already
     exists; if so, it logs `reused = true` without spawning a builder box.
   - On a template miss, BoxLite creates an isolated temporary builder box
     with `auto_delete: Some(0)`, `detach: false`, `inbound_network: Disabled`,
     `vmm: Some(VmmKind::Native)`, the profile's fixed resources and boot
     limits, and the optional `kernel` override and `security_enabled` setting,
     then cold-boots it with application snapshot lookup skipped.
   - After verifying the resolved manifest digest matches the pinned digest,
     BoxLite runs `warmup_cmd` (if configured) under `warmup_timeout_secs`
     (default `60`), making a best-effort kill on timeout and failing
     preparation on timeout or non-zero exit.
   - Matching the full-memory checkpoint sequence, BoxLite resets the guest
     session (waiting `20 ms` to drain vsock) and runs
     `pause -> save -> copy disk.qcow2 -> resume` (10 s pause/resume timeouts,
     up to 6 attempts with `50 ms` delay on retryable errors, checking resume
     on ambiguous pause outcomes), and atomically publishes the three immutable
     generation artifacts inside an exclusive mode-`0700` directory
     `roots/{key}-{gen_uuid}/` (`root.qcow2`, `state`, and `memory`, each mode
     `0400` and synced) before writing, syncing, `chmod 0400`, and atomically
     replacing `{key}/meta.json` (directory mode `0700`, file mode `0400`) as
     the generation pointer and releasing the lock. Private template directories
     and files enforce non-symlink `mode & 0o077 == 0` (created as `0700`) /
     `0400` permissions and, on Unix, `uid == geteuid()` (never applied to
     shared parent directories such as `/tmp`). Replacing `{key}/` never
     modifies or deletes older generation directories under `roots/`.
   - A `BuilderBoxCleanupGuard` stays armed across the entire builder lifecycle
     and teardown so the temporary builder box is stopped and force-removed
     (both its SQLite row and `boxes/{id}` directory) on success or error, and
     scheduled for best-effort background teardown on future cancellation or
     panic.
2. **Matching box hit (fast restore):**
   - Requests carrying an `@sha256:` digest match same-repository tag profiles
     as preflight candidates; during spawn, BoxLite computes the full 32-field
     template key using the resolved `image_manifest_digest` for each matching
     candidate profile (including exact `max_cpus` and `boot_memory_limit_mib`
     boot limits) and hits only when all 32 fields match and the on-disk
     template passes validation. Different digests or boot limits miss cleanly
     and fall back to cold boot.
   - BoxLite validates `{key}/meta.json` along
     with the exclusive generation directory `roots/{generation_dir}/` (real
     non-symlink directory, `mode & 0o077 == 0`, Unix `uid == geteuid()`) and
     its three immutable files (`root.qcow2`, `state`, and `memory`: regular
     non-symlink files, mode `0400`, Unix `uid == geteuid()`, exact file sizes,
     and the QCOW2 header and backing chain of `root.qcow2`, plus
     `guest_rootfs_path` only when a disk-backed guest rootfs is recorded).
     The resolved immutable `state` and `memory` paths are passed directly via
     `ValidatedAppTemplate.checkpoint_files` into
     `InstanceSpec.checkpoint_restore` so a concurrent repair replacing
     `{key}/meta.json` cannot tear a restore across generations.
   - It prepares the per-box `shared/containers/{restored_cid}` directory,
     creates a private `disks/disk.qcow2` backed by
     `roots/{generation_dir}/root.qcow2`, preopens `vda`, and opens the
     immutable `roots/{generation_dir}/memory` read-only. Because the jailer
     read-only binds the backing file's parent directory into `bwrap`, each
     jailed restore exposes only `roots/{generation_dir}/`, isolating other
     templates and generations. When `options.volumes` are configured,
     the host appends them as extra `fs_shares` exports (`uservol0..N`); with
     `rebind_root == true`, `AggregateFs::restore` accepts that superset while
     still strictly verifying presence and `read_only` consistency for every
     saved export (`rebind_root == false` keeps exact export-count matching).
     By default it maps the file
     `PROT_READ | PROT_WRITE` with `MAP_PRIVATE` (copy-on-write private
     isolation). On Linux, when `BOXLITE_VMM_USE_THP=1` and host THP is active
     (`[always]` or `[madvise]` in
     `/sys/kernel/mm/transparent_hugepage/enabled`), it allocates private
     anonymous memory, applies `MADV_HUGEPAGE`, and sparsely copies non-hole
     extents in 2 MiB chunks. When `bwrap` forwards `BOXLITE_VMM_USE_THP=1`, it
     also read-only bind-mounts that single status file into the sandbox; the
     VMM fails closed to `MAP_PRIVATE` if it is unreadable or `[never]`.
   - Once the restored shim signals `ready.sock` (10 s timeout), BoxLite skips
     redundant guest bootstrap and connects the guest session directly. When the
     box carries dynamic `options.volumes` or `options.env`, `VmmSpawnTask`
     calls the lightweight `Container.PostRestore` RPC (15 s timeout) right
     after `wait_for_guest_ready` (omitted when neither is present). Inside the
     container mount namespace, `boxlite-guest` applies directory and
     single-file bind mounts (reusing `open_tree` +
     `mount_setattr(MOUNT_ATTR_RDONLY)` + `clone3`/`setns`/`move_mount`;
     cold-boot auto-idmap is not currently applied) and merges `options.env` into
     the container's default `Container.env` (overriding matching keys and
     preserving the remaining image defaults). If `Container.PostRestore` fails
     or times out, BoxLite stops and cleans up the restored VM. When no writable
     host volume is attached, it falls back cleanly to cold boot
     (`RestoreFailure::CanFallback`). When at least one writable host volume is
     attached, BoxLite fails closed (`RestoreFailure::PostRestoreFailed`)
     without falling back to cold boot so irreversible host writes are never
     re-executed.
   - **Post-bootstrap boundary:** `app_post_bootstrap` templates capture a
     container whose PID 1 already started during pre-warming. Merged
     `options.env` therefore applies to all subsequent `exec` invocations
     (including SSH workloads) and does not modify the already-running PID 1
     startup environment. Dynamic volumes are mounted before restore returns,
     so subsequent `exec` calls and runtime file access see them immediately.
3. **Matching box miss (plain cold boot):**
   - If no valid template exists for the computed key (or key computation
     fails), the matching box proceeds straight to a standard cold boot without
     acquiring `.{key}.lock`, running `warmup_cmd`, or publishing a template.

See [File formats](../reference/file-formats.md#application-snapshot-templates)
for the directory layout.

### Hit restore fallback

A validation miss skips restore and proceeds straight to a standard cold boot
without calling `vm.stop()`. Pre-launch failures—such as defense-in-depth
rejection in `build_post_restore_mounts`, `SharedGuestLayout::prepare`,
COW child disk creation, or socket setup before the shim starts—clean up
temporary restore artifacts and fall back to cold boot without calling
`vm.stop()`. Post-launch failures—a `start_restore` error after the `before_write` callback
has run, a `wait_for_guest_ready` exit or timeout (10 s), or a
`Container.PostRestore` failure or timeout (15 s)—call `vm.stop()` first (and
wait up to 2 s for jailed cgroup drain); only after `vm.stop()` and cgroup
verification succeed does BoxLite remove the temporary template-backed
`disk.qcow2` and stale exit/PID files. For `Container.PostRestore` failures
with at least one writable host volume attached, BoxLite returns
`RestoreFailure::PostRestoreFailed` and does not fall back to cold boot
(fail-closed to avoid re-executing irreversible host writes); otherwise it falls
back to cold boot using the base image disk.

If `vm.stop()` fails after a readiness failure, BoxLite leaves the persistent
disk intact and returns an error without attempting a cold-boot fallback
(fail-closed).

During lazy pre-warming, if `resume` fails after `pause` (or cannot
confirm the builder VM is running after an ambiguous pause), BoxLite fences
the builder box as `Paused`, cleans up staging artifacts, tears down the
builder box, and logs a warning without publishing a template.

### Multi-instance isolation

- **Storage:** each restored box writes to its own
  `boxes/{box-id}/disks/disk.qcow2` layered on top of the immutable
  `app-snapshots/roots/{key}-{gen_uuid}/root.qcow2` (see
  [Storage](../concepts/storage.md#application-snapshot-cow-chains)). Because
  each generation lives in its own `0700` subdirectory, jailed `bwrap` restores
  only `--ro-bind` that single generation directory and cannot read other
  templates' or generations' disks, state, or memory.
- **Memory:** published `roots/{key}-{gen_uuid}/memory` files are exported sparsely (4 KiB blocks,
  skipping all-zero blocks while preserving the exact logical size), are
  immutable per generation, and are never modified in place. By default each
  restored box opens the file
  read-only and maps it `PROT_READ | PROT_WRITE` with `MAP_PRIVATE` for
  demand-paged clean-page sharing and higher density; on Linux with
  `BOXLITE_VMM_USE_THP=1` and host THP active (`[always]` or `[madvise]`),
  each box instead allocates private anonymous memory with `MADV_HUGEPAGE` and
  sparsely copies non-hole extents for lower concurrent restore latency. Both
  modes isolate guest writes per box.
- **virtio-fs:** each box keeps its own host `shared/` directory rebound to the
  restored container root via `rebind_fs_roots`, so guest writes and
  `exit.json` reporting remain isolated per box.

### Operational notes

- **Matching `RUST_LOG`, `RUST_BACKTRACE`, and `isolate_mounts`:** guest boot
  environment entries (`RUST_LOG` and `RUST_BACKTRACE` read from the host
  process environment) and `advanced.isolate_mounts` are hashed into the
  template key. Keep `RUST_LOG` and `RUST_BACKTRACE` identical between the
  preparation process and regular-box processes, and keep
  `advanced.isolate_mounts` at its default (`false`) on eligible regular boxes
  to match the builder box configuration.
- **Cleaning up templates:** remove stopped boxes restored from a template
  before deleting `{BOXLITE_HOME}/app-snapshots` (or a custom `dir`,
  especially its `roots/` subdirectory). Changing `warmup_cmd` produces a new
  `{key}/` directory while leaving existing templates and `roots/` generation
  directories intact; replacing a corrupted `{key}/` directory only swaps its
  `meta.json` pointer and never deletes older generation directories
  (`roots/{key}-{gen_uuid}/` containing `root.qcow2`, `state`, and `memory`),
  so stopped boxes continue to restart. Manually deleting referenced
  `roots/{key}-{gen_uuid}/` directories breaks subsequent restarts. Running
  boxes remain unaffected while their open descriptors and mappings live, but
  any subsequent full checkpoint export (`ExportOptions::full()`) re-opens and
  validates `roots/{key}-{gen_uuid}/root.qcow2` at export time, so deleting the
  referenced generation directory prevents future full exports from that box.
- **Deferred custom-kernel staging:** when an explicit `CustomKernel` override
  is configured, warm-restored boxes defer per-box boot asset staging (kernel
  and optional initramfs copies) until a cold-boot fallback or the first
  `stop()` -> `start()` restart. Keep the host kernel source file intact
  until that first materialization; once staged, the box's private copy is
  permanently independent of the source file. Default built-in kernel boxes
  require no per-box kernel staging.
- **Lazy memory-resize baseline:** warm-restored boxes skip startup
  `memory_resize` baseline probing and capture the baseline lazily on the first
  `resize()` call (when no baseline is persisted). That capture requires the
  live hotplug window to be converged and empty (`requested_mib == boot_mib`,
  `plugged_hotplug_mib == 0`, and `retained_empty_mib == 0`); otherwise
  `resize()` returns `InvalidState`.
- **Full checkpoint export:** boxes restored from an application snapshot —
  including boxes stopped via `stop()` and restarted after re-fetching the
  handle via `runtime.get()` and calling `start()` — support full memory
  checkpoint export (`ExportOptions::full()`). Under `disk_lock` + `op_lock`
  across Pause -> Save -> Resume, export validates the backing chain (including
  `app-snapshots/roots/{key}-{gen_uuid}/root.qcow2`) with `O_NOFOLLOW`,
  canonical direct-child containment, cycle/alias detection, and a depth limit
  of 64, then flattens `top -> root.qcow2 -> base_disk` into a standalone
  `disk.qcow2` so the exported archive is independent of `app-snapshots/`. When
  using a custom `BOXLITE_APP_SNAPSHOTS.dir`, keep the same `dir` configured
  with `enabled: true` and non-empty `profiles` in any process that performs
  full checkpoint export (disabled configs or empty `profiles` fall back to
  defaults and ignore `dir`).

## Full memory checkpoint E2E tests

Run the ignored Rust KVM E2E test (`src/boxlite/tests/checkpoint_e2e.rs`) with
`VMM_KERNEL` set to an ELF kernel and a `boxlite-shim` built with the `native`
feature:

```sh
VMM_KERNEL=/path/to/vmlinux cargo test -p boxlite --features native --test checkpoint_e2e -- --ignored --test-threads=1
```

The CLI and SDK suites also include local full memory checkpoint cross-box
restore E2E tests. Each requires Linux x86_64, read/write `/dev/kvm`, `VMM_KERNEL` set
to an ELF kernel (for example from `make vmm:boot`), and
`BOXLITE_TEST_REGISTRIES=local` (the default for SDK integration targets); when
prerequisites are absent, each test skips cleanly instead of failing.

| Surface | Test file | Command |
| --- | --- | --- |
| CLI | `src/cli/tests/checkpoint_full_e2e.rs` | `make test:integration:cli FILTER=cli_full_checkpoint_import_and_cross_box_restore` |
| Python | `sdks/python/tests/test_full_checkpoint_e2e.py` | `make test:integration:python PYTEST_FILTER='-k full_checkpoint'` |
| Node.js | `sdks/node/tests/full-checkpoint.integration.test.ts` | `make test:integration:node VITEST_FILTER='tests/full-checkpoint.integration.test.ts'` |
| Go | `sdks/go/integration/archive/full_checkpoint_test.go` | `make test:integration:go FILTER=TestIntegrationFullMemoryCheckpointCrossBoxRestore` |
| C | `sdks/c/tests/test_full_checkpoint_integration.c` | `make test:integration:c CTEST_FILTER='-R test_full_checkpoint_integration'` |

The Python and Node.js `AdvancedBoxOptions` APIs do not expose `kernel_path`
yet, so those two tests seed the initial `Configured` native box with
`BOXLITE_EXPERIMENTAL=custom-kernel boxlite create --vmm native --kernel "$VMM_KERNEL"`
in an isolated home directory before reopening that home through the SDK to
start, export, import, restore, and verify the box.

## Where to look when it stops

The guest's console lands in `logs/console.log` under the box
directory. The runtime-level test in `src/boxlite/tests/native_vmm.rs` checks successful
startup and exec. These native engine boot tests remain `#[ignore]` and are
not selected by `make test:integration` or the E2E local workflow. Run
`make test:integration:vmm:native` manually to exercise them together with the
shim-level kernel boot, using the pinned kernel described above. The
[VMM design](../contributing/architecture/vmm/README.md#where-the-engine-plugs-in-m2)
describes the adapter and platform qualification requirements.

## Linux x86_64 M2 and M3 matrices

```sh
make vmm:boot:host
make runtime:debug
make test:integration:vmm:m2 ENGINE=native SETUP_DONE=1
make test:integration:vmm:m2 ENGINE=krun SETUP_DONE=1
make test:integration:vmm:m3 ENGINE=native SETUP_DONE=1
make test:integration:vmm:m3 ENGINE=krun SETUP_DONE=1
```

Each target explicitly selects the engine in test helpers;
compiling the `native` Cargo feature alone does not select it. `VMM_KERNEL` only
applies to build-time embedding (`boxlite-shim`) and test or matrix scripts (use
`advanced.kernel` or `--kernel` to override the kernel at runtime), and
`BOXLITE_RUNTIME_DIR` can select a prepared runtime.
Without `SETUP_DONE=1`, each target first rebuilds the runtime. `FILTER`
or `NEXTEST_FILTER_EXPR` narrows the same matrix for diagnosis. The default
runner uses four workers and zero retries. Each run records inputs, logs and
its exit status under `target/vmm-matrix/`; `VMM_REPORT_DIR` overrides the run
directory, which must be empty. Kernel and runtime hashes, host kernel, source
revision/diff, test input hashes and untracked test inputs accompany the actual
selected-test list. Recovery subprocesses inherit the same engine and runtime.
It includes the normally ignored network VM tests and requires their egress
preflight checks; unavailable external endpoints fail the run instead of skipping.

M2 covers lifecycle, shutdown, detach, recovery, exec options and users,
main commands, TTY, zygote, copy and ownership, disk snapshots, clone/export/import,
network policy and gvproxy. M3 covers copy ownership, mount security, secret
substitution, security enforcement, network policy and directory volumes at
2, 3, 8 and 32 mounts. Each directory case checks host-to-guest reads,
guest-to-host writes, stop and removal; security enforcement checks mixed
read-only and writable exports. Secret-substitution cases are configuration
checks, and mount ID-mapping output is diagnostic rather than an acceptance assertion.
With `ENGINE=native`, M3 also runs `runtime_mounts`: host directories and managed
volumes added, listed and removed at runtime, including mounts declared at creation.
Kernel/guest probes are run separately with `make test:integration:vmm:native`,
`make test:integration:vmm:linux` and `make test:integration:vmm:mounts`.

Normal test invocations retain libkrun. Both engines keep existing jailer defaults;
the common shim currently skips seccomp with in-process gvproxy networking.
The native kernel includes the script loader for shebang entrypoints; the Linux
x86_64 seccomp profile allows `fstatfs`, `getpeername`, `getegid` and `fchmodat`
for filesystem metadata, Unix peer addresses, aggregate root ownership and modes.
Run all four combinations against the same artifacts, retaining failed runs
before proceeding to the next combination. Record test failures, diagnostic skips
and missing prerequisites with the run artifacts; a completed run is not an
all-green result. ARM64/macOS, virtio-rng, host-sleep clock resync,
full per-thread filtering and filesystem conformance remain outside these runs,
so these matrices alone cannot establish complete M2 or M3 acceptance.
