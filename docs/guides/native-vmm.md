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
