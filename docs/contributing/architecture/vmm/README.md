# BoxLite VMM design

BoxLite is replacing libkrun and libkrunfw with a virtualization stack it owns:

- a Rust VMM in two crates, `boxlite-hypervisor` and `boxlite-vmm`, linked into
  `boxlite-shim`;
- a pinned Linux LTS guest kernel, embedded into `boxlite-shim` on Linux x86_64
  (and overridable via a file path);
- `boxlite-guest` as the guest's PID 1.

This document is the design the VMM milestones build on
([#1512](https://github.com/boxlite-ai/boxlite/issues/1512)). It covers the
hypervisor backend interface, the device model, the VM lifecycle and its
errors, and the guest boot contract. The libkrun backend remains in use until
the new VMM becomes the default in M5.

Diagrams of this design:

- [macOS Hypervisor.framework](./hvf.md)
- [Linux KVM](./kvm.md)
- [Windows Hypervisor Platform](./whp.md)
- [Guest memory](./memory.md)
- [Linux virtio-fs data flow](./virtio-fs.md) traces share configuration, FUSE requests, object ownership and cleanup, and device snapshots, with observed acceptance results.

BoxLite line references are to commit `42ec1a2a6`. External citations name
their project; their revisions are pinned under [References](#references).
`libkrun/` is the vendored copy at `src/deps/libkrun-sys/vendor/libkrun/`
(revision `a66775c`).

This revision includes opt-in Transparent Huge Pages (THP) for Linux guest boot RAM
([boxlite-ai/libkrun#17](https://github.com/boxlite-ai/libkrun/pull/17)),
checkpoint vsock and musl fixes
([boxlite-ai/libkrun#18](https://github.com/boxlite-ai/libkrun/pull/18)), and
virtio-net unixgram TX handling that keeps the backend open on single-frame
internal errors such as macOS `EMSGSIZE` so subsequent frames continue to be
delivered ([boxlite-ai/libkrun#19](https://github.com/boxlite-ai/libkrun/pull/19)).
With bubblewrap enabled, `BwrapSandbox` passes `KRUN_USE_THP=1` to
`boxlite-shim` after clearing the inherited environment. Only the exact value
`1` in the host launcher environment is forwarded; unset or other values are
omitted. `KRUN_USE_THP=1` only takes effect on **Linux x86_64 (non-TEE)** hosts,
and THP backing depends on the host kernel (on managed hosts, pairing it with
`transparent_hugepage/defrag=defer` or `never` is recommended).

For the native VMM, `BwrapSandbox` forwards `BOXLITE_VMM_USE_THP=1` and read-only
bind-mounts `/sys/kernel/mm/transparent_hugepage/enabled` only when that host
file reports `[always]` or `[madvise]`; inside the sandbox, Linux treats that
file as the single source of truth, applies `MADV_HUGEPAGE` to cold guest RAM,
and selects sparse anonymous `MADV_HUGEPAGE` snapshot restore (failing closed to
`MAP_PRIVATE` if the file is unreadable or `[never]`).

## Host and engine contracts

The SDK uses a [host handle](../../../../src/boxlite/src/vmm/handle.rs) for each
libkrun or Native launch. The startup guard and live state share a `VmHandle`.
Recovery, forced removal and synchronous cleanup use the saved PID and start
time when available. Legacy PID-only records keep the original process handler.
A conflicting fingerprint rejects attachment.

Query `VmHandle::engine_capabilities(kind)` before preparing boot resources.
`VmHandle::start(&controller, spec)` returns after spawn.
Clone the handle to wait for exit in one task while another calls `stop()`.
Both handles refer to the same run and share its shutdown state.
`GuestConnectTask` still checks guest readiness. To reconnect, supply the box
ID, layout, engine and saved PID record from the same run. The handle checks
that the box directory, live PID and start time match. A PID alone is
insufficient. The runtime remains responsible for serializing box lifecycle
changes. Keep the original handle alive to retain its launcher watchdog.
Reconnecting by PID record does not transfer that watchdog.

The public `VmmHandler` interface remains available to SDK callers. Synchronous
cleanup and async `stop()` share the same launcher lock and reap the child
once. The launcher timeout bounds the wait after SIGTERM before escalation
to SIGKILL. It does not limit how long another caller can hold the lock.

Cancelling `wait_exit()` leaves the process and its wait status alone. The
shim's crash file supplies diagnostics but cannot identify a guest shutdown
or reset, so process exit alone yields `Unknown`. Call `stop()` to terminate
and reap the shim. A concurrent waiter does not hold the handler lock.
Reconnected handlers check the original start time before each signal.
A natural exit still allows cleanup. If the saved PID record cannot be
verified before the cgroup sweep, `stop()` returns an error and can be retried.

### Running an opt-in engine

The [engine contracts](../../../../src/boxlite/src/vmm/contracts.rs) let an
adapter register a factory separately from the production shim registry.
The internal [VmRun](../../../../src/boxlite/src/vmm/lifecycle.rs) is built
for tests, `krun`, and Linux x86-64 builds with `native`.
`VmRun::create(spec)` requires exactly one matching registration. Register
an engine constructor with `inventory` and declare its platform capabilities
in `EngineCapabilities::for_engine`. The host checks the same boot requirements
before spawning the shim that `VmRun` checks before calling the factory. Omitted
CPU and memory values keep their defaults. Explicit zeros are invalid.
Unsupported root filesystems, unsupported nested virtualization requests,
checkpoint restore on engines or platforms without
`EngineCapabilities::checkpoint_restore`, and nonzero hotplug reserves fail
before creation.

On Linux x86-64, Native accepts nested virtualization requests for both cold
boot and checkpoint restore, checking host and CPU features in the engine.
Native reads persisted mount declarations at boot and groups shares under one
export. Libkrun prepares individual exports. Check `hot_mounts` separately for
changes to a running VM.

`VmRun` owns the listener for one run and releases it on exit, even when idle.

The shim takes `stop_callback()` before calling `enter()` on the owning thread.
An engine can give `RunContext` an `Arc<dyn VmControl>` once or skip registration
for process takeover. Before registration the signal thread falls back to
SIGTERM. Stop submission is independent of the socket,
so a failed bind or a blocked request still permits shutdown. Only `run()`
reports the exit reason or engine error. After exit, new requests cannot
reach the old engine. Requests already in progress can finish.

`VmHandle` verifies the shim identity again on the connected socket before
sending a command or directory descriptor. If the path now belongs to a
replacement shim, the connection closes without sending the request.

`StopRequested` acknowledges the engine's stop request. The host still
waits for launcher exit and reaps it even if the socket request fails.
The in-process stop handle remains available while socket dispatch is busy.

The shared listener forwards stop, pause, resume, root disk growth and mount
operations over the existing `vmm.sock` protocol. Both ends restrict disk
growth to Linux x86-64 Native and require `native` for live mount changes.
The caller sets the pause
deadline. Resume waits up to 15 seconds. Pause and disk growth each give
the engine 10 seconds, independent of the client deadline. A timeout leaves
the outcome uncertain.

The shim still calls `create_engine` and `VmmInstance::enter`. The
[libkrun adapter](../../../../src/boxlite/src/vmm/krun/engine.rs) routes
creation through `VmRun` after the shim prepares the network endpoint.
It configures the context once, then calls `krun_start_enter` on the same
thread. A startup failure retains the hypervisor diagnostic. Libkrun takes
over the process without registering a `VmControl`. Native registers its
control object once before entering the VM. `VmRun` owns the listener and
routes disk and mount requests through the same control object as Stop.

### How the engines stop

`BoxImpl` uses the live SDK session to request `Guest.Shutdown` directly.
The guest stops commands and containers, records exit codes and syncs its
filesystems. The SDK allows ten seconds for this step and proceeds with
process cleanup even if the RPC fails or times out. A guest reply alone
does not establish that the VM has exited.

After guest shutdown succeeds, engines that declare
`EngineCapabilities::control_stop` (Native) accept Stop on `vmm.sock`. The host reserves part of the remaining shutdown budget for signals
and reaping. Without a guest acknowledgment, including synchronous cleanup, the
host uses SIGTERM so the shim can request a guest flush before stopping the VM.
The shim can stop its registered control directly even when a device request
occupies the listener. A detached shim enforces its own exit deadline.

`VmHandle` stops the recorded libkrun launcher without contacting `vmm.sock`.
Both async stop and synchronous cleanup retain the run identity checks.
Runtime recovery accepts PID-only records through `VmHandle::attach`.
Public `reconnect` requires a start time. The SDK owns PID file
cleanup, persisted Box state, watcher coordination and auto-removal.
Force removal checks the recorded process identity before cancelling execution
handles. If that check fails, the caller can still use the existing handle.

The SDK allows two seconds after SIGTERM before escalating to SIGKILL.
With bubblewrap the recorded PID can be the outer launcher. If the shim
receives SIGTERM, its signal handler independently allows up to three seconds
for guest shutdown. If the engine accepts Stop, the shim allows up to five
more seconds for exit before re-raising SIGTERM. The host and parent watchdog
keep their own deadlines.

### Boot options and device controls

`InstanceSpec::network()` distinguishes a configured backend, explicit disable
and default selection. `hotplug_mib` requests extra boot capacity in MiB and
defaults to zero. `VmHandle::start` rejects nonzero requests until the
engines support them. Runtime memory targets are absolute MiB totals.
Missing observations remain unknown. Static capabilities guide preparation.
The host supports Native root disk growth on Linux x86-64 and directory
registration with the `native` feature. Confirm growth against the returned
byte count. Reconcile a lost registration reply by its original 16-byte ID.
Only `Ok(None)` confirms absence. A missing or refused control socket returns
`Unavailable`. The shim's mount errors preserve their original errno. Dynamic
resource changes return `Unsupported` until adapters implement them; full
memory checkpoints are enabled only for `VmmKind::Native` on Linux x86_64
builds with the `native` feature (including nested virtualization when the host
enables matching-vendor nested KVM and reports sufficient `KVM_CAP_NESTED_STATE`
capacity).

## Scope

- **In scope:**
  - one VM per shim process, on macOS arm64 (Hypervisor.framework, "HVF") and
    on Linux x86_64 and arm64 (KVM);
  - boxes that work as they do on libkrun (M0–M5); the
    [guest boot contract](#guest-boot-contract) lists what changes underneath;
  - room for hot-plug mounts, dynamic resources, memory snapshots, GPUs (M6–M9)
    and Windows x86_64 hosts on WHP, the Windows Hypervisor Platform (M10).
- **Out of scope:** more than one VM per process, confidential computing, live
  migration, Intel Macs, and changes to libkrun.

## Decisions

| Decision | Choice | Why | Rejected |
| --- | --- | --- | --- |
| Minimum macOS | 15, using HVF's in-kernel GICv3 | `hv_gic_create` and `hv_gic_set_spi` exist from macOS 15.0 (`hv_gic.h`), so no HVF or KVM host needs an emulated interrupt controller, and libkrun already prefers the in-kernel GIC wherever the host has it | macOS 12 with a userspace GICv3, which libkrun falls back to below macOS 15 (`libkrun/src/vmm/src/builder.rs:892-894`), at about 3–4 engineer-weeks in M1 |
| SHARED share | virtio-fs in two stages: a FUSE server core for the SHARED share in M2, full passthrough for user volumes in M3 | Every box mounts the SHARED share, and guest file copy stages through it, so the first box already needs virtio-fs | Moving container layout and file copy off the SHARED share first, which changes the guest agent before the first box boots |
| Threads | One thread per granted vCPU after boot, one virtio worker thread for every device, and a poller on the thread that calls `run()` | HVF binds a vCPU to the thread that created it. One worker thread runs every device, as Firecracker and libkrun do, and keeps the threads a per-thread seccomp profile must cover to a fixed few. A slow device, such as a blocking virtio-fs request, stalls the others; the `WorkerRuntime` seam lets per-device threads replace the shared one without changing the transport, the devices or `Vm` if M2 measurements show such stalls | Worker threads per device (Cloud Hypervisor, crosvm), kept behind that seam; an async runtime inside the jailed shim, which complicates per-thread seccomp |
| Guest firmware | None: the VMM writes the kernel and its boot data into guest RAM and starts the boot vCPU at the kernel's entry point, as libkrun, Firecracker and crosvm do | The kernel ships with BoxLite as a file, so firmware and a boot loader would only add a step before it and a second guest program to ship, pin and trust | Firmware boot with edk2 UEFI or Rust Hypervisor Firmware, which cloud-hypervisor offers for disk images that carry their own boot loader (`README.md:114-118`, `:134-137`) and which only user-supplied OS images or Secure Boot would need |

macOS 12–14 keep running boxes on libkrun until M5. When M5 removes libkrun,
the support matrix in the root `README.md:241` changes from "macOS 12+" to macOS 15.

## Architecture

```text
boxlite-shim                    one jailed process per box
└─ Native engine adapter        Native implements Vmm, NativeVmmInstance implements VmInstance
   └─ boxlite_vmm::Vm           new(config), then run() → VmExit or Error
      ├─ vcpuN threads          Vcpu::run → VcpuExit → chipset dispatch → run again
      ├─ virtio-worker thread   every device's virtqueues and host backends: disk, fs, vsock, net, console
      ├─ the run() thread       one poller: stop requests, vCPU outcomes, device failures
      └─ boxlite_hypervisor     Vm and Vcpu traits; hvf (macOS arm64), kvm (Linux) or whp (Windows, M10)
guest
└─ pinned LTS kernel → boxlite-guest as PID 1
```

The two crates split the work as follows:

- **`boxlite-hypervisor`** owns what differs between hosts: VM and vCPU handles,
  memory registration, interrupt injection, and decoding exits.
- **`boxlite-vmm`** owns the guest machine: configuration, memory layout,
  devices, threads, and lifecycle.

KVM memory slots stay in the KVM backend, ARM exception syndromes in the HVF
backend and x86 instruction decoding in the WHP one; `boxlite-vmm` sees none.

## Hypervisor backend interface

The backend is chosen at compile time, because no host has more than one of HVF,
KVM and WHP. M1 adds `HvfVm` and `KvmVm`, M10 adds `WhpVm`, and each implements
the traits in `src/hypervisor/src/`. `boxlite-vmm` is written against those
traits, so its tests can drive a mock backend, and M4's fault-injection tests
need no hypervisor.

| Operation | Contract | HVF | KVM | WHP (M10) |
| --- | --- | --- | --- | --- |
| Create the VM | the backend's constructor | `hv_vm_create`, one VM per process (`hv_vm.h`) | `KVM_CREATE_VM` on `/dev/kvm`, then the `KVM_SET_TSS_ADDR` the KVM API requires on Intel hosts | `WHvCreatePartition`; `WHvSetPartitionProperty` for the vCPU count; then `WHvSetupPartition` |
| Create the interrupt controller | the backend's constructor | `hv_gic_create`, after the VM and before any vCPU (`hv_gic.h`) | x86_64: `KVM_CREATE_IRQCHIP` and `KVM_CREATE_PIT2`, before any vCPU; arm64: a `KVM_DEV_TYPE_ARM_VGIC_V3` device with its distributor and redistributor addresses, initialised with `KVM_DEV_ARM_VGIC_CTRL_INIT` once every vCPU exists | local APIC emulation, set with `WHvSetPartitionProperty` before `WHvSetupPartition` |
| Map guest memory | `Vm::map_memory` (`unsafe`) | `hv_vm_map` | `KVM_SET_USER_MEMORY_REGION`; the backend picks the slot | `WHvMapGpaRange` |
| Unmap guest memory | `Vm::unmap_memory` | `hv_vm_unmap` | the same slot, set to size 0 | `WHvUnmapGpaRange` |
| Create a vCPU | `Vm::create_vcpu`, on the thread that will run it | `hv_vcpu_create`, which also returns the `hv_vcpu_exit_t` the vCPU reports its exits in | `KVM_CREATE_VCPU`, then `mmap` of its `kvm_run`; `KVM_ARM_VCPU_INIT` on arm64, with secondaries powered off (`KVM_ARM_VCPU_POWER_OFF`) | `WHvCreateVirtualProcessor` |
| Set boot registers | x86_64: `X86Vcpu::set_cpu_features`, then `X86Vcpu::set_boot_registers`; arm64 adds its own extension trait | `hv_vcpu_set_reg`, `hv_vcpu_set_sys_reg` | `KVM_SET_ONE_REG` on arm64; on x86_64 `KVM_SET_CPUID2`, then `KVM_SET_MSRS`, `KVM_SET_REGS`, `KVM_SET_FPU` and `KVM_SET_SREGS`, in Firecracker's order ([Firecracker `src/vmm/src/arch/x86_64/vcpu.rs:222–301`](https://github.com/firecracker-microvm/firecracker/blob/68698adfee9b252df130b7a98e3ba04eb81f0f54/src/vmm/src/arch/x86_64/vcpu.rs#L222-L301)); unlike Firecracker, the VMM leaves the local APIC LINT pins in their KVM reset state, ExtINT on the boot vCPU LINT0, and Linux programs LINT1 itself | `WHvSetVirtualProcessorRegisters` |
| Run to the next exit | `Vcpu::run` → `VcpuExit` | `hv_vcpu_run` | `KVM_RUN` | `WHvRunVirtualProcessor` |
| Complete pending I/O before stop or state capture | Dispatch exits from `Vcpu::complete_pending_io` until `Ok(IoCompletion::Done)` | Write the read result and advance PC without `hv_vcpu_run` | `KVM_RUN` with `immediate_exit` set may return more exits from the same instruction | Finish emulation and update registers/RIP without `WHvRunVirtualProcessor` |
| Read the exit | the backend decodes it into a `VcpuExit` | `hv_vcpu_exit_t`: the reason and, for an exception, the syndrome and guest address | `kvm_run.exit_reason` and its union | the `WHV_RUN_VP_EXIT_CONTEXT` that `WHvRunVirtualProcessor` fills |
| Kick from another thread | `VcpuHandle::kick` | `hv_vcpus_exit` | set `immediate_exit`, then signal the vCPU thread | `WHvCancelRunVirtualProcessor` |
| Set an interrupt line | `Vm::set_irq_line` | `hv_gic_set_spi` | `KVM_IRQ_LINE` | a userspace IOAPIC, in a crate M10 picks, then `WHvRequestInterrupt` |

HVF and KVM keep these rules; [M10](#room-for-later-milestones) covers WHP:

- **Creation.**
  - The backend's constructor creates the VM and the host's in-kernel
    interrupt controller and timer: a GICv3 on arm64; the PIC, IOAPIC, local
    APICs and PIT on x86_64, as libkrun creates them
    (`libkrun/src/devices/src/legacy/kvmioapic.rs:19-25`).
  - HVF needs its GIC before any vCPU exists (`hv_gic.h`), and so does KVM's
    x86 irqchip.
  - KVM on arm64 initialises its GIC only after every vCPU exists, so that
    backend initialises it once, in the first `run` on any vCPU, before any
    vCPU enters the guest.
  - As a result, the VMM creates every vCPU before it runs any.
- **Thread binding.** HVF accepts vCPU calls only from the thread that created
  the vCPU (`hv_vcpu.h`); KVM only recommends it
  ([KVM API](https://docs.kernel.org/virt/kvm/api.html#general-description)).
  Backend vCPU types are `!Send`, so the compiler enforces the HVF rule on both
  hosts.
- **Kicks.**
  - A `VcpuHandle` is `Clone + Send + Sync`. After a kick, `run` returns
    `VcpuExit::Interrupted`.
  - A kick that lands while the vCPU is outside the guest makes its next `run`
    return at once.
  - Kicking a dropped vCPU does nothing, so a stop can kick every vCPU without
    tracking which ones already ended.
- **Memory lifetime.**
  - `map_memory` is `unsafe`. The caller keeps the host range mapped, backing
    nothing but that guest region, until both the guest mapping is gone
    (successful `unmap_memory`, or the VM and all its vCPUs dropped) and every
    host-side user has stopped accessing the range. This includes the virtio
    workers and in-flight host I/O. A failed unmap can leave the guest
    mapping in place, and on KVM a live vCPU keeps the VM's mappings alive.
    Shutdown joins the vCPU threads, shuts down the virtio workers and drains
    or cancels host I/O before releasing the allocation; workers that do
    not stop keep the allocation registered, and `GuestRam` leaks it.
  - The guest can change that memory at any time. VMM code uses guest-memory
    access primitives that preserve Rust's aliasing rules, not ordinary Rust
    references into guest-accessible memory. Conflicting host-side accesses
    require synchronization or atomic operations. Guest-shared protocols,
    such as virtqueues, require their specified atomicity and memory ordering;
    a host mutex does not synchronize with the guest. Raw pointers and
    [volatile accesses](https://doc.rust-lang.org/std/ptr/fn.read_volatile.html)
    alone do not provide these guarantees.
  - Both ranges align to the host page size, which is 16 KiB on Apple silicon.
- **Interrupt lines.** A line is a GIC SPI INTID (32 and up) on arm64 and a GSI
  on x86_64. Devices set lines from vCPU threads and the virtio worker
  thread. An edge-triggered interrupt is a set followed by a clear.
- **Errors.**
  - `boxlite_hypervisor::Error` names the failed operation and its resource
    (vCPU id, guest address, or line), and keeps the host cause as an
    `io::Error`: `errno` on KVM, the `hv_return_t` on HVF.
  - A host that cannot run VMs reports `io::ErrorKind::Unsupported`. Missing
    access to the hypervisor reports `io::ErrorKind::PermissionDenied`.
  - An exit the backend does not handle becomes `Error::UnhandledExit`, never
    a panic. It carries the backend's description of the exit for
    diagnostics, so raw exit reasons stay inside the backend, as with
    Firecracker's
    [`UnhandledKvmExit(String)`](https://github.com/firecracker-microvm/firecracker/blob/68698adfee9b252df130b7a98e3ba04eb81f0f54/src/vmm/src/vstate/vcpu.rs#L48)
    and hyperlight's
    [`Unknown(String)`](https://github.com/hyperlight-dev/hyperlight/blob/398e7957c194ef6227d79fa729fd8dd43e5dc117/src/hyperlight_host/src/hypervisor/virtual_machine/mod.rs#L155).

The register access that boot needs lives in per-architecture extension
traits, as crosvm's `VcpuX86_64: Vcpu` does, so neither architecture's types
leak into the other. On x86_64, `X86Vm::supported_cpuid` returns the host's
CPUID ceiling, and `X86Vcpu` sets CPUID and MSRs (`set_cpu_features`), then
registers and segments (`set_boot_registers`, on the boot vCPU only). arm64
adds its trait with its boot path: PC, X0, PSTATE and MPIDR_EL1, where
MPIDR_EL1 matches each vCPU to its GIC redistributor. M8 extends them to
saving and restoring full vCPU state.

The names come from a survey of nine projects: crosvm, cloud-hypervisor,
Firecracker, libkrun, hyperlight, alioth, applevisor, kvm-ioctls and QEMU
(links under [References](#references)).

- **`Vm`, `Vcpu`, `run` and `VcpuExit`** each appear in most of them: `Vm` and
  `Vcpu` in seven, `run` in six, `VcpuExit` in five.
- **Kicks, memory mapping, interrupts and errors** have no dominant name, so the
  design takes the most common one for each:
  - the verb "kick", on a `VcpuHandle`;
  - `map_memory`, as the HVF-capable projects name it;
  - `set_irq_line(line, level)`;
  - one `Error` with a variant per operation.

### Exit contract

The guest reads and writes RAM mapped with `map_memory` without an exit to the
VMM. An access to an address no mapping covers, such as a device window, is an
MMIO exit.

A process in the guest runs on a vCPU at EL0 (ring 3 on x86_64), and the guest
kernel at EL1 (ring 0). The process's system calls and context switches stay
inside the guest; only the exits below reach the VMM.

`VcpuExit` (`src/hypervisor/src/exit.rs`) is what `run` returns. MMIO and port
data borrow a per-vCPU buffer inside the backend, as in libkrun and kvm-ioctls.
The VMM handles each exit before it runs that vCPU again. The next `run`
continues the guest's instruction. Before stopping or saving state, the
VMM releases the borrowed exit and calls `complete_pending_io`. If it receives
`Ok(IoCompletion::Exit(exit))`, it handles that exit and releases its borrow
before calling again. For example, KVM can return a second MMIO fragment or the
write phase of a read-modify-write instruction. `Ok(IoCompletion::Done)` confirms
completion without executing another guest instruction. With no pending I/O,
completion is a no-op. `IoCompletion` is `#[must_use]` even after the caller
unwraps the `Result`.

| Exit | Meaning | HVF | KVM | WHP (M10) |
| --- | --- | --- | --- | --- |
| `MmioRead`, `MmioWrite` | Access to an emulated device | HVF data abort: `HV_EXIT_REASON_EXCEPTION` with a data-abort syndrome | `KVM_EXIT_MMIO` | `WHvRunVpExitReasonMemoryAccess` |
| `IoIn`, `IoOut` (x86_64 only) | One port access to the 8250 serial, CMOS RTC or i8042; string port I/O is `Error::UnhandledExit` | none | `KVM_EXIT_IO` | `WHvRunVpExitReasonX64IoPortAccess`, which also carries the ports of the userspace PIC and PIT (M10) |
| `Interrupted` | A kick | `HV_EXIT_REASON_CANCELED`, after `hv_vcpus_exit` | `KVM_RUN` returning `EINTR`; also `EAGAIN`, which a waiting secondary vCPU returns once it accepts INIT or SIPI | `WHvRunVpExitReasonCanceled` |
| `CpuOn` (arm64 only) | PSCI `CPU_ON`: start a powered-off vCPU, with the VMM's answer in a borrowed result | the HVF backend decodes it from HVC | none: the kernel handles PSCI | none |
| `Halted` | The vCPU waits for an interrupt | none: with the in-kernel GIC, HVF waits out `WFI` inside `hv_vcpu_run` and wakes for the vtimer and for SPIs; a trapped `WFI` or `WFE` is a spurious wake the backend steps over | KVM with the in-kernel irqchip waits in the kernel, and the backend still maps `KVM_EXIT_HLT`, which only a VM without one returns (as the probe VM in `src/boxlite/src/system_check.rs` does) | with local APIC emulation, `HLT` waits inside `WHvRunVirtualProcessor`; QEMU handles `WHvRunVpExitReasonX64Halt` only without it (`target/i386/whpx/whpx-all.c:2337-2342`) |
| `Shutdown` | The guest powered off | PSCI `SYSTEM_OFF`, decoded by the HVF backend | `KVM_EXIT_SYSTEM_EVENT` | the i8042 reset below |
| `Reset` | The guest reset | PSCI `SYSTEM_RESET`, decoded by the HVF backend | a `KVM_EXIT_SYSTEM_EVENT` reset on arm64; an x86 triple fault (`KVM_EXIT_SHUTDOWN`) | the i8042 reset below |

On x86_64 the guest resets through the i8042 port. That reset arrives as an
`IoOut`, and the VMM's i8042 device sends `GuestReset` to the event loop,
which ends the VM.

KVM handles PSCI `CPU_ON` for secondary vCPUs in the kernel; HVF leaves it to
the VMM. The HVF backend returns `VcpuExit::CpuOn { target, entry, context_id,
result }`: the target's MPIDR affinity, its entry address and its X0. The VMM
validates the target and its startup state, sends the entry and context to the
target's owning thread, and writes `CpuOnResult` into `result`; the next `run`
returns it to the guest as the PSCI code, and `result` starts as
`InternalFailure` so an unanswered call fails. On arm64 only the boot vCPU
starts at the kernel's entry point, through `Arm64Vcpu::set_boot_registers`;
each secondary starts powered off until `CPU_ON` gives it one. An HVF secondary
waits parked, so the stop path's unpark also wakes one the guest never started.

How each host completes an access on the next `run`:

- **HVF.** The backend decodes a data abort itself: the syndrome gives the
  access size (SAS), direction (WnR), register (SRT) and the load's sign (SSE)
  and width (SF), and `physical_address` the guest address. On the next `run`
  it writes the register for a read, extended as SSE and SF say, and advances
  PC by 4, as libkrun does (`libkrun/src/hvf/src/lib.rs:554-576`, `:615-650`);
  HVF leaves the extension to the VMM. Register 31 is XZR, while HVF numbers
  PC as register 31.
- **KVM.** The kernel completes the access on the next `KVM_RUN`, from the
  data the VMM leaves in `kvm_run`.
- **WHP.** A memory-access exit carries the instruction bytes, so
  `whp::emulator` decodes the access. A port-access exit carries the port,
  size and `RAX`. On the next `run` the backend writes the destination
  register for a read and advances RIP.

Hypervisor.framework can also exit with `HV_EXIT_REASON_VTIMER_ACTIVATED`
(`hv_vcpu_types.h`), but not with the in-kernel GIC, which handles the guest's
virtual timer itself: QEMU asserts that this exit never arrives with it
(`target/arm/hvf/hvf.c:2580-2581`) and notes that HVF then handles vtimer
wake-ups (`:2670-2671`).

Every Linux boot also raises exceptions that the HVF backend resolves itself,
without a `VcpuExit`, before it enters the guest again:

- **PSCI queries.** Linux first calls `PSCI_VERSION` and `MIGRATE_INFO_TYPE`
  (`drivers/firmware/psci/psci.c:638`, `:651`). The backend answers both in
  X0, as libkrun does (`libkrun/src/hvf/src/lib.rs:526-535`), and returns
  `NOT_SUPPORTED` for any other call it does not act on, as KVM does
  (`arch/arm64/kvm/psci.c:306-307`).
- **System registers.** Linux reads ID registers that HVF does not model, such
  as `ID_AA64PFR2_EL1` (`arch/arm64/kernel/cpuinfo.c:457-472`; QEMU
  `target/arm/hvf/hvf.c:1145`). A trapped ID register reads as zero, as in QEMU
  (`hvf.c:1873-1877`) and libkrun
  (`libkrun/src/devices/src/legacy/vcpu.rs:145-150`). The backend also
  emulates the OS lock as QEMU does: a write to `OSLAR_EL1` sets the lock that
  `OSLSR_EL1` reports, and `OSDLR_EL1` is a dummy register
  (`hvf.c:1746-1750`, `:2044-2046`, `:2056-2058`). libkrun ignores writes to
  both (`vcpu.rs:258-260`). The other debug registers HVF traps, such as
  `MDCCSR_EL0`, read as zero and ignore writes.
- **WFI and WFE.** With the in-kernel GIC neither reaches the VMM on the
  hosts tested so far. If one traps, the backend advances PC, as QEMU does
  (`hvf.c:2493-2497`), and the guest sees a spurious wake.

## Device model

### Guest memory layout

Two translations stand between a guest access and host memory. The guest
kernel's page tables map a guest virtual address to a guest physical one, and
the host hypervisor's stage-2 translation, EPT or NPT on x86_64, maps that to
the shim's memory from the regions `map_memory` registers. An address no region
covers is an MMIO exit, except the windows the host's in-kernel interrupt
controller claims.

On arm64 the layout follows Firecracker's, with a PL011 in its serial slot, and
keeps RAM at `0x8000_0000` as libkrun does today.

| Address | Use | Precedent |
| --- | --- | --- |
| below `0x3FFF_0000` | GICv3 redistributors, 128 KiB per vCPU | Firecracker, crosvm, dragonball |
| `0x3FFF_0000` | GICv3 distributor, 64 KiB | Firecracker, crosvm, dragonball |
| `0x4000_1000` | PL031 RTC, SPI INTID 33 | Firecracker |
| `0x4000_2000` | PL011 UART, SPI INTID 32 | Firecracker's serial slot |
| `0x4000_3000`–`0x7000_0000` | virtio-mmio devices, 4 KiB each, with SPIs from INTID 34 | Firecracker's device window; libkrun assigns SPIs in sequence from INTID 32 |
| `0x7000_0000`–`0x8000_0000` | PCI ECAM, reserved for M9 | Firecracker |
| `0x8000_0000` | RAM: the kernel `Image` at its text offset, and the device tree in the last 2 MiB | libkrun, Firecracker, crosvm, dragonball |
| above RAM | hotplug memory, reserved for M7 | cloud-hypervisor (virtio-mem); libkrun puts shared memory there |
| above the hotplug region | 64-bit PCI BAR window, reserved for M9 | Firecracker and alioth reserve a 64-bit MMIO window |

On x86_64 the layout uses the values most surveyed VMMs share.

| Address or port | Use | Precedent |
| --- | --- | --- |
| `0x500` | boot GDT: flat `__BOOT_CS` (`0x10`) and `__BOOT_DS` (`0x18`) | Firecracker, which uses selectors `0x8` and `0x10` |
| `0x7000` | `boot_params` (the zero page) | five of six |
| below `0x8FF0` | boot stack | Firecracker |
| `0x9000`–`0xE000` | identity page tables: PML4, PDPT and one 2 MiB-page directory per GiB of RAM below the hole | Firecracker, which maps 1 GiB |
| `0x2_0000` | kernel command line | five of six |
| `0x9_FC00` | MP table, 284 bytes plus 20 per vCPU (1564 at 64), inside the reserved `[0x9_FC00, 1 MiB)` | Firecracker, libkrun |
| `0x10_0000` | `bzImage` load address; an ELF `vmlinux` loads where its headers say | four of six |
| below `0xC000_0000`, and above 4 GiB | RAM, split around the 32-bit MMIO hole | Firecracker, cloud-hypervisor, dragonball |
| top of the RAM below `0xC000_0000` | initramfs, in the highest 4 KiB-aligned slot | Firecracker, cloud-hypervisor |
| `0xC000_0000`–`0xD000_0000` | 32-bit PCI BAR window, reserved for M9 | Firecracker, cloud-hypervisor and alioth give PCI BARs space in the hole |
| `0xD000_0000`–`0xE000_0000` | virtio-mmio devices, 4 KiB each, with interrupts from GSI 5 | device window: libkrun, crosvm; GSI 5: Firecracker, libkrun, dragonball |
| `0xE000_0000`–`0xF000_0000` | PCI ECAM, reserved for M9 | alioth |
| `0xFEC0_0000`, `0xFEE0_0000` | IOAPIC and local APIC, both in the kernel on KVM; WHP (M10) emulates only the local APIC | architectural |
| above RAM | hotplug memory (M7), then a 64-bit PCI BAR window (M9) | as on arm64 |
| ports `0x3F8`, `0x70`–`0x71`, `0x60` and `0x64` | 8250 UART on GSI 4, CMOS RTC with its alarm on GSI 8, i8042 | PC standard |

x86_64 guests boot without ACPI or a device tree, so the command line announces
each virtio-mmio device (`virtio_mmio.device=4K@0xd0000000:5`), as libkrun does
today. The arguments go at the front of the command line: the kernel hands
everything after a `--` to the init program, and the front is always before
any `--`, so the VMM never parses the caller's text, whose quoted values may
hold ` -- `.

### Buses

- **Which buses.** Every host has an MMIO bus; x86_64 adds a port I/O bus.
- **Device API.** Devices implement `BusDevice` and see offsets from their base:
  `read(&mut self, offset: u64, data: &mut [u8])` and
  `write(&mut self, offset: u64, data: &[u8])`. These are the most common
  shapes among seven surveyed VMMs: `Bus` in six, `BusDevice` in four, and
  offset-based access in all seven.
- **Registration.** Devices register through `chipset::ChipsetBuilder`, the
  one registry of port ranges, MMIO ranges and interrupt lines, as in
  OpenVMM's chipset builder. Platform code reserves the windows the host
  serves in the kernel and adds each device by name with the ranges and lines
  it claims. `build` reports every conflict at once, naming the claimant and
  the owner, or returns an immutable `Chipset` that owns the devices. Devices register while
  the VM is built; M6 and M7 change the guest without adding bus devices.
- **Composition.** `devices::add_all` is the one place that names device
  types: it adds the legacy platform devices, then each configured device in
  slot order through `add_slot_device`, and `virtio::mmio::add_device` claims a
  window and line, adds the worker slot and builds the transport. Adding a
  device type is one line in `add_all`; `Vm::with_devices` and `vm.rs` stay
  unchanged.
- **Dispatch.** `Chipset::dispatch` serves MMIO and port exits through the buses and returns every
  other exit to the vCPU loop. An access must lie entirely inside one range,
  as in Firecracker's bus. Any other access reads `0xFF`, drops its write and
  is counted, as on a PC bus with nothing driving it. A claimed read reaches
  the device zero-filled, so stale `kvm_run` bytes never leak to the guest.
- **Locking.** A vCPU thread holds a device's lock for one register access and
  hands queue work to the virtio workers through a kick. A lock that an
  earlier panic poisoned stops the next access too, as Firecracker and
  cloud-hypervisor do: the panic was a VMM bug, never guest input.

### Virtio-mmio transport

`virtio::mmio::MmioTransport` is a `BusDevice` on a 4 KiB window. It owns the
register file, queue configuration, status and interrupt; the device owns the
queues after DRIVER_OK. Control registers take aligned 4-byte accesses, config
space forwards 1/2/4-byte accesses and splits 8-byte accesses. The transport
offers `VIRTIO_F_VERSION_1` and masks packed rings, notification data,
notification-config data, ring reset and the admin queue; FEATURES_OK calls
`set_features` once and fails synchronously if the accepted subset is invalid.

Before DRIVER_OK the transport holds a dense `QueueConfig` shadow and accepts
queue writes only after FEATURES_OK; `QueueReady=0` keeps the configuration.
DRIVER_OK builds the queues, prepares them into the `VirtQueues` facade, and
moves them into the `ActivationContext`. After DRIVER_OK every
queue-configuration write is rejected and logged, as Firecracker does;
QueueNotify, InterruptACK and Status stay live, and Status=0 is the only
queue-reconfiguration path. Activation failure leaves DRIVER_OK unset, sets
`DEVICE_NEEDS_RESET` and raises the configuration interrupt. The transport
drives the device's slot in the virtio workers: it prepares a worker
generation before activation, starts it after, kicks it on QueueNotify and
stops it before Status=0 resets the device. A fatal device error sends
`Event::DeviceFailed` through `Error::VirtioDevice` without stopping the
worker slot synchronously.

### Interrupts

- **No emulated controller.** HVF and KVM provide in-kernel interrupt
  controllers, so the VMM emulates none. WHP (M10) emulates only local APICs.
- **Line assignment.** The VMM gives each device a line when it builds the
  machine, and the chipset builder rejects a second claim of a line. It
  declares virtio-mmio interrupts edge-triggered, as Firecracker, libkrun and
  dragonball do.
- **Virtio interrupts.** `MmioInterrupt` owns the line, the interrupt status
  bits, the shared device status and the configuration generation. Raising
  always pulses; `InterruptACK` clears only the acked bits and pulses again
  while any remain, so an edge line does not lose a notification that arrived
  between Linux's read and acknowledgement.
- **Raising an interrupt.** Devices raise their lines from the virtio worker
  thread through the VMM's interrupt path, which calls `Vm::set_irq_line`. The
  host's in-kernel controller wakes a vCPU waiting for it, so the VMM wakes no
  thread.
- **Naming.** Devices hold an `IrqLine`, which is not `Clone`, so a device
  cannot share its line. `pulse` raises an edge and lowers a line a failed
  clear left high before raising again; `set_level` holds a level, skipping a
  repeated one; as with OpenVMM's `LineInterrupt`, dropping a line held high
  lowers it. It calls the object-safe `IrqChip` trait, which every
  host VM implements through `Vm::set_irq_line`. The survey found no dominant
  name: `VirtioInterrupt`, `InterruptSourceGroup` and `IrqSender` each appear
  once or twice.

### Devices by milestone

- **M1:**
  - arm64: PL011, PL031 and PSCI;
  - x86_64: 8250 serial, CMOS RTC, and the i8042 reset.
- **M2:**
  - the virtio-mmio transport: a 4 KiB register file with aligned 4-byte
    control accesses and width-split configuration access, synchronous
    FEATURES_OK validation, a dense queue shadow validated at DRIVER_OK,
    post-DRIVER_OK queue-write rejection, Status=0 reset, and a `VirtQueues`
    facade that validates the dense queue set, applies EVENT_IDX, tracks each
    deferred chain's head so completion happens exactly once, keeps
    `save`/`restore` as `SnapshotError::Unsupported` until M8, processes at
    most one complete chain per callback, re-enables notifications and
    schedules pending work through a generation-bound continuation;
  - virtio-blk, virtio-vsock, virtio-net, virtio-console and virtio-rng;
  - reporting-only virtio-balloon: whole-chain validation, raw GPA and aligned
    HVA queue-control protection, inward private-anonymous reclaim before
    used, unchanged capacity and safe reuse; `Immediate` discards with
    `MADV_DONTNEED`, while Linux `Lazy` marks with `MADV_FREE` so reclaim
    follows memory pressure; Darwin `MADV_DONTNEED` may need pressure. Linux
    x86_64, Linux arm64 and macOS arm64 real guests are all completion gates;
    arm64 boot dependencies cannot be replaced by unit tests;
  - the virtio-fs core.
- **M3:** virtio-fs passthrough for user volumes.
- **M7:** virtio-mem.
- **M9:** a PCI transport for passed-through devices, VFIO, and virtio-gpu.

### Threads

- **vCPU threads.**
  - `run()` starts one worker per possible x86 vCPU. After all vCPUs are
    configured, surplus workers detach and join before the boot workers can
    enter the guest.
  - VM pause keeps the threads alive and waits for attached CPU IDs at their
    guest-entry checkpoints, where every worker also checks for stop.
    CPU shrink completes I/O, detaches the
    affected vCPU, and reclaims its thread. Expansion binds that vCPU to a
    new thread.
  - When the VM is running, idle vCPUs wait inside the host. KVM's in-kernel
    irqchip waits out `HLT`; with the in-kernel GIC, HVF waits out `WFI` inside
    `hv_vcpu_run` and wakes the vCPU for its vtimer and for SPIs set from any
    thread, as an M5 Pro on macOS 27 showed
    ([#2103](https://github.com/boxlite-ai/boxlite/issues/2103)). QEMU relies
    on the same: with the in-kernel GIC it arms no wake-up timer of its own
    (`target/arm/hvf/hvf.c:2273-2306`). libkrun, written for a userspace GIC,
    parks until the deadline in `CNTV_CVAL_EL0`
    (`libkrun/src/hvf/src/lib.rs:705-721`).
- **Shared virtio execution.**
  - One lazy `mio::Poll`/waker/thread dispatches generation-bound queue kicks
    and backend events. The device owns the prepared queues and completion.
  - Common drain handles at most one complete chain, then returns. A durable,
    coalesced continuation admits backlog next pass after other ready work,
    even without another guest kick. Balloon has no private scheduler.
  - A reclaim syscall may still block. Count bounds are not syscall-time,
    total CPU or throughput guarantees; stop timeout is Fatal and retains RAM.
  - Status=0 closes admission and waits for the old generation before reset.
    VM exit and Drop stop/join before unmap; after joining, the framework
    quiesces every device while RAM remains registered. The default is a
    successful no-op; console drains published TX before the host console worker
    finishes, block flushes/syncs its backend, and virtio-fs freezes its export table.
  - Shutdown hook failures are cached separately from join failures, so later hooks
    still run and a completed join still permits RAM unmapping.
    `WorkerRuntime` preserves the future per-device seam without adding a
    second runtime in M2; [shutdown details](../../../../src/vmm/README.md#virtio-workers)
    live with the implementation. Other devices retain their existing reset/drop
    cleanup; quiesce success does not imply snapshot support or delivery of
    buffered network traffic.
- **The `run()` thread.**
  - It waits on one `EventLoop` poller for control wakeups, stop requests,
    vCPU outcomes and device failures. During vCPU setup, the same loop
    processes control requests and retries kicks. The driver rechecks startup
    every 10 ms. Once all kick handles are ready and setup finishes,
    `Lifecycle` processes any pending pause and releases workers to their
    first checkpoint under one lock. The idle `RECHECK` interval is one
    second to cover lost wakeups.
  - The poller is `mio`, which uses epoll on Linux and kqueue on macOS and is
    already in `Cargo.lock` through tokio. rust-vmm's event-manager and crosvm's
    `WaitContext` are epoll-only.
- **Stopping** starts when the first terminal event decides the outcome. Sending it
  sets the stop latch before enqueueing, and every worker checks the latch
  before guest entry. The `run()` thread handles shutdown in this order.
  1. Release waiting vCPU workers and kick attached workers.
  2. Join the vCPU threads, then shut down and join the virtio workers.
  3. Finish the console and return.

## VM lifecycle and errors

M1 implements this public API in `boxlite-vmm` on Linux x86_64, and the M2
engine adapter calls it from
`VmmInstance::enter`:

```rust
let mut vm = Vm::new(config, console)?;
let control = vm.control(); // Clone for runtime control.
let exit = vm.run()?;       // Blocks on the thread that owns the VM.
```

`run` returns once: a second call fails with `AlreadyRan`, since a VM never
restarts. `console` is a `Box<dyn Write + Send>` that receives the guest's
serial output through a bounded queue; `run` waits up to one second for the
sink to take the rest, and bytes it never takes are counted as dropped and
logged.

The driver holds exclusive access to `Vm` throughout `run`. `VmControl`
provides backend-independent runtime controls. External threads use
`status()`, `stop()`, `request_pause()`, `wait_paused(timeout)`, `resume()`, and
`resize_disk()` without holding the VM itself. `StopHandle::stop` uses the
same stop latch.

A snapshot-capable VM can reserve its first pause in `Created`. The driver
enters `Pausing` before any vCPU enters the guest. Surplus workers detach
and join before the boot workers reach their first checkpoint.

On x86, `set_online_vcpus()` holds the lifecycle command slot through
worker handoff and rollback. Another resize returns `VcpuResizeBusy`.
On a snapshot-capable VM, `request_pause()` returns `InvalidState` while
the slot is occupied. Request pause after resize to park the attached workers.

At each checkpoint, the worker dispatches pending I/O and calls
`notify_guest_stopped` before acknowledging. A terminal exit, error or stop
during completion skips the acknowledgement. After all participating CPU IDs acknowledge that epoch, the driver pauses
the virtio workers and chipset devices before reporting `Paused`.

`resume()` resumes the chipset and virtio workers before reopening guest entry. A poller wake prompts
the driver to check the mailbox, and terminal events keep their queue priority.

`request_pause()` posts the request and wakes the driver without waiting.
`wait_paused(timeout)` observes the reserved, queued, or active epoch and its
timeout leaves the pause in place. `pause(timeout)` combines queueing and
waiting for one caller: only if `Park` is still unconsumed when timeout handling
reacquires the lifecycle lock does it cancel that request and advance the
lifecycle epoch so later requests never reuse the cancelled epoch. Concurrent
`wait_paused` waiters observing that cancelled epoch return `InvalidState` even
if a later epoch completes before they reacquire the lock. If the driver has
already consumed `Park` into `Pausing`, it is left intact.

A stop or terminal event moves the VM to `Stopping`, releases paused workers,
and wakes pending control calls with `TerminalOutcome`. A stop in `Created`
lets the first `run` skip vCPU creation and take the usual cleanup path.
The first terminal event determines the outcome of an active run.

On teardown, the driver joins all scoped vCPUs, shuts down virtio workers,
finishes the console, and publishes `Exited`. A worker join timeout leaves
the VM in `Stopping` until drop. The VM owns the RAM mappings until drop,
which also publishes `Exited` if the VM was never run.

On Linux x86_64, the crate-internal `#[cfg(test)]` helper
`Vm::new_device_less(config)` shares KVM preflight, RAM registration, and
kernel and initramfs loading with `Vm::new`.
It builds an empty chipset and starts no console worker. Configuring disks,
filesystem, vsock, network, virtio console, or `hotplug_mib` (virtio-mem)
returns `Error::Control` with `ControlReason::UnsupportedDevice` before KVM
setup. Its empty disk registry makes `resize_disk()` return `InvalidInput`.

- **`run` reports how the VM ended, not the box's exit code.**
  - The guest agent writes the box's exit code to `exit.json` on the SHARED
    share, and it keeps travelling that way (`src/guest/src/service/container.rs:406-488`).
  - libkrun never carried it. It ends the shim with `_exit`
    (`libkrun/src/vmm/src/lib.rs:359-372`), and BoxLite never sets a code, so
    the shim exits 0.
- **The VMM never restarts a guest.**
  - A reset ends the VM just as a power-off does, as with libkrun.
  - The guest agent ends every box with `reboot(RESTART)`, because x86_64 has
    no ACPI power-off (`src/guest/src/service/container.rs:472-485`).
- **Nothing in the VMM exits the process,** and no guest-controlled input can
  panic it.
- **Configuration is validated in `Vm::new`.**
  - The checks are vCPU count, memory size and command-line length, against
    the layout's limits.
  - The fields are `vcpu_count` (four of six surveyed VMMs) and `memory_mib`.
    `memory_mib` is BoxLite's own `InstanceSpec` name; no VMM name dominates.
  - The errors for vCPU count and memory size are `InvalidVcpuCount` and
    `InvalidMemorySize`, as in Firecracker, libkrun and dragonball. M1 names
    the command-line error with the rest of the boot configuration.
- **Errors keep their cause.**
  - `boxlite_vmm::Error` wraps `boxlite_hypervisor::Error` and adds
    configuration, device and guest failures, keeping the chain through
    `source()`.
  - The adapter (`src/boxlite/src/vmm/native/engine.rs`) maps an `Unsupported`
    or `PermissionDenied` host cause to `BoxliteError::Unsupported`, the
    configuration bounds (`InvalidVcpuCount`, `InvalidMemorySize`,
    `InvalidCommandLine`, `InvalidDiskCount`) to `BoxliteError::InvalidArgument`,
    and everything else to `BoxliteError::Engine`, keeping the cause chain in
    the message.
  - It keeps the shim's exit-file format (`src/boxlite/src/vmm/exit_info.rs:80`).
  - `create_engine` reports an engine missing from the build as
    `BoxliteError::Unsupported`, so a shim built without the `native` feature
    fails a native box the same typed way.
- **SIGTERM.** After the guest flush window the shim calls its registered
  control directly. See [How the engines stop](#how-the-engines-stop).

### Snapshot export

`VmControl::export(state_path, memory_path)` reserves the control slot for a
paused, snapshot-capable VM on Linux x86_64. While export is pending or active,
`request_pause`, `resume`, and another `export` are rejected.

For a grant of G out of N vCPUs, the paused and attached workers must both
cover IDs 0 through G−1. The driver must own a detached descriptor for each
remaining ID. A mismatch or a failed retirement that closed resizing returns
`InvalidState` before device capture or file creation.

Legacy devices, reporting balloon, virtio-blk, virtio-console, virtio-net,
vsock, active virtio-fs, and virtio-mem support snapshots.

Pause parks vCPUs after pending I/O, pauses workers and quiesces devices.
The driver captures device states, then VM platform state. If capture fails,
the driver releases the slot and returns the error without dispatching vCPU capture.

On success, each paused worker saves its own vCPU. The driver collects all
replies, including failures. If they all succeed it reads parked descriptors
in ID order outside the lifecycle lock.

Each CPU uses the same VM clock
anchor. The driver verifies all N records before writing either file.

```text
After shrinking from four CPUs to two
Driver       save devices and clock → request worker state
Workers 0–1                           save in parallel → reply
Driver                                                  read CPUs 2–3 → write files
Restore      configure CPUs 0–3 → park 2–3 → restore IRQ chips and PIT → release 0–1
```

Following `boxlite-hypervisor`'s capture exclusions, x86 machine state excludes
Hyper-V SynIC and guest-debug state. When nested virtualization is enabled,
VMX/SVM state is captured per vCPU as `X86NestedState` in V5 or V6 snapshots via
`KVM_GET_NESTED_STATE` and restored via `KVM_SET_NESTED_STATE` after
`set_cpuid2`, `set_sregs`, `set_lapic`, and all `set_msrs`, and before
`set_xcrs`, `set_xsave`/`set_xsave2`, `set_debug_regs`, `set_regs`,
`set_mp_state`, and `set_vcpu_events`. Guest CPUID keeps CET shadow stack
(SHSTK) when a probe vCPU shows KVM lists the shadow stack pointer (SSP) for
the supported CPUID; each x86 vCPU record then includes optional SSP in V6
snapshots. Capture checks the vCPU's register list and reads SSP through
one-register access, restore probes SSP for the snapshot CPUID on a temporary
vCPU before writing destination state and writes it after CPUID, MSRs, and
XSAVE. KVM's advertised CET MSRs (`IA32_U_CET`, `IA32_S_CET`, `IA32_PL0_SSP`
through `IA32_PL3_SSP` and `IA32_INT_SSP_TAB`) stay in the ordinary MSR image,
so SSP is the only CET register outside those existing paths. Pausing stops
vCPUs and quiesces userspace devices, but KVM's in-kernel timers continue, so
platform capture is non-atomic. PIT restore loses sub-tick phase and can re-arm
one-shot modes (0, 1, and 4).

The state file has a 32-byte little-endian header with eight-byte magic
`BXLVMST1` and a `u32` version. Remaining fields are `u32` capacity N, `u64`
boot RAM length and `u64` machine-state length. Postcard encodes the vCPU,
platform and named device states.

Without nested virtualization or SSP, full grants (G = N) use V2 or, with
virtio-mem, V3 with a required hotplug record; partial grants use V4, which
appends an optional hotplug record and a `u8` grant (1 ≤ G < N ≤ 64). Nested
virtualization snapshots without SSP use V5 regardless of grant count,
appending an optional hotplug record, a `u8` grant (1 ≤ G ≤ N ≤ 64), and N
`X86NestedState` entries. When any x86 vCPU carries SSP, export selects V6:
after the optional hotplug record, `u8` grant, and nested-state vector (empty
when no nested state, N entries when nested), V6 appends N optional `u64` SSP
values. All versions share the 12-field core `VcpuRecord` prefix
(`x86_vcpu_core_serde`, without `nested_state` or `ssp`) and decode V2–V5 with
SSP absent, keeping V2/V3/V4 non-nested snapshots decodable.

MMIO permits 4096 bytes plus each device's payload bound, including 64 MiB for
fs. The complete `MachineState` encoding is capped at 32 MiB on write and read.
Oversized exports fail before creating either file.

The memory file contains raw boot RAM from offset zero in `ram.ranges()` order,
skipping `[3 GiB, 4 GiB)`. Plugged virtio-mem blocks follow the boot RAM in
ascending `(slot, block)` order. Snapshot export writes `memory` as a sparse
file (4 KiB blocks, skipping all-zero blocks and setting the final file length
with `set_len`) to reduce disk usage and subsequent reads while preserving the
exact logical size.

The driver creates both files exclusively with `create_new` and mode `0600`
(subject to the process `umask`) and writes them synchronously without
interruption by stop requests. Relative paths are resolved against the current
working directory when the export is admitted. The driver handles a stop after
an in-flight platform read, parked vCPU read or file writeout finishes.

During worker capture, a stop lets the driver abandon outstanding replies.
`finish_export` releases the control slot and returns `TerminalOutcome` if the
VM is terminal. `run()` still waits for the workers to exit.

The driver skips `fsync`, and
dropping the files ignores delayed `close(2)` errors. `Ok(())` provides no
guarantee of power-loss durability.

Callers must have exclusive use of both target paths during export. Existing
targets return `AlreadyExists` and retain their contents. If export fails
after creating a file, `boxlite-vmm` leaves it in place, even if partially
written. The caller (runtime or runner) is responsible for cleanup, for example
by exporting into a temporary directory and atomically renaming it on success.

### Snapshot restore

On Linux x86_64,
`Vm::from_state(state_path, memory_path, config: RestoreConfig, console)` opens
the two files produced by `VmControl::export`. It validates the header, grant,
vCPU and IRQ chip order, device configuration, RAM layout, and KVM GPA limit.
Each file must end at its declared payload boundary.

The constructor checks that `memory_path` is a regular file matching the
header's `ram_len` (plus any plugged virtio-mem blocks in V3, V4, V5, or V6
snapshots). By default (or when host THP is `[never]` / unavailable), it opens
the file read-only and maps its boot RAM prefix with `MAP_PRIVATE`
(`PROT_READ | PROT_WRITE`) on demand, so multiple restored VMs share clean file
pages while guest writes stay isolated via copy-on-write without modifying the
snapshot file. On Linux, when `BOXLITE_VMM_USE_THP=1` and
`/sys/kernel/mm/transparent_hugepage/enabled` is readable with active mode
`[always]` or `[madvise]`, it instead allocates private anonymous memory,
applies `MADV_HUGEPAGE` before first touch, and sparsely copies non-hole data
extents (`SEEK_DATA`/`SEEK_HOLE` in 2 MiB chunks) for lower concurrent restore
latency. When `bwrap` forwards `BOXLITE_VMM_USE_THP=1`, it also read-only
bind-mounts that single status file into the sandbox; the VMM fails closed to
`MAP_PRIVATE` whenever it is unreadable or `[never]`. It reads any plugged
blocks into private anonymous memory, creates the host VM, registers RAM, and
restores devices with worker dispatch paused.

Snapshots advertising VMX/SVM without `nested_state` (including V2/V3/V4) fail
closed with `Unsupported`. `RestoreConfig.nested_virtualization` must match
the snapshot (`false` with a nested snapshot fails with `Unsupported`; `true`
with a non-nested snapshot fails with `InvalidInput`). For nested snapshots,
host preflight checks `KVM_CAP_NESTED_STATE` capacity and matching-vendor nested
KVM via `/sys/module/kvm_{intel,amd}/parameters/nested` and supported CPUID
(including AMD `LEAF_SVM` `0x8000_000a`), and restores `Lifecycle.nesting` from
`machine.nesting()` so restored nested VMs support subsequent export rounds.
Snapshots advertising CET SHSTK without SSP (including V2–V5) and V6 snapshots
whose SSP presence disagrees with CPUID fail restore validation. V6 SSP restore
probes a temporary vCPU with the snapshot CPUID before writing destination
state and rejects hosts that cannot expose SSP as `Unsupported`. A successful
import returns a VM in `Created`.

In `MAP_PRIVATE` file-backed mode, because the mapping is demand-paged rather
than pre-read, underlying I/O errors on later page faults occur at access time
instead of being returned by `Vm::from_state`. The backing snapshot memory inode
must not be modified in place or truncated while any restored VM or any retained
guest memory mapping remains live in the process address space—for example,
when `unmap` fails or virtio worker shutdown times out and `Vm::drop` returns
early—(remove with `unlink`, replace with `rename`), otherwise unfaulted reads
may observe corrupted data or raise `SIGBUS`.

`RestoreConfig.filesystem` supplies the boot `FsConfig` tag, share names and
read-only policy. Roots open with the boot flags into `Fs::restoring`, which
restores the session and both queue states before activation. Unactivated fs
export and inactive fs restore are refused.

Exports added through `register_fd` are saved with the session, so the restore
configuration lists them as shares too.

`Vm::run` installs the saved machine state in order.

1. The driver calls `restore_before_vcpus` to restore the VM clock before it
   starts the vCPU threads.
2. Each vCPU owner creates its vCPU, calls `restore_state` with the saved CPU
   state, and calls `notify_guest_stopped` to notify the guest clock. It then
   waits for release if granted. The driver joins other owners after they
   detach their CPUs and exit.
3. The driver handles queued terminal events first. Once every vCPU is ready,
   if the stop latch is clear, the driver calls `restore_after_vcpus` to restore
   the IRQ chips and PIT. The driver resumes devices and workers before opening
   guest entry, unless an initial pause keeps them paused until `control.resume()`.

A setup failure aborts guest entry. The driver joins every started vCPU and
publishes `Exited`. A `control.request_pause()` reservation made in `Created` keeps
guest entry closed through `Paused` until `control.resume()`.

On Linux x86_64 with read/write `/dev/kvm`, `make test:integration:vmm:kvm`
exercises flat-guest restore, including a 3073 MiB snapshot across the
32-bit MMIO hole. `make test:integration:vmm:linux` uses `VMM_KERNEL` for the
Linux restore round trip. `make coverage:vmm:kvm` and `make coverage:vmm:boot`
exercise the same restore paths under coverage.

### Where the engine plugs in (M2)

- **VMM choice.** `AdvancedBoxOptions.vmm` (`Option<VmmKind>` in
  `src/boxlite/src/runtime/advanced_options.rs`, with serde alias `"engine"` for
  legacy persisted records) selects `libkrun` (default) or `native` on the local
  runtime across Rust, CLI (`--vmm`), and local SDKs. `init_box_variables` and
  `provision_box` persist it as `BoxConfig.engine_kind`
  (`src/boxlite/src/litebox/config.rs:44`), and `vmm_spawn.rs` reads it into
  the `InstanceSpec` and `ShimController`. `get_or_create` refuses cross-VMM
  reuse, `BoxInfo.vmm` reports the persisted VMM locally (`None` over REST), and
  both `RestRuntime` and untrusted REST archive imports reject `advanced.vmm`.
- **The native adapter** (`src/boxlite/src/vmm/native/`, Linux x86_64, feature
  `native`, registered through `inventory` like `krun/`) is strict like libkrun:
  a request it cannot serve fails `create` with `Unsupported` (on cold boot,
  a non-ELF kernel or a disk guest rootfs; in any mode, a virtio-fs root or
  datagram network backends). It converts filesystem
  shares, the Linux gvproxy endpoint and host Unix RPC/ready sockets into device
  configuration. On Linux x86_64, `boxlite-shim` embeds both the pinned ELF64
  guest kernel (sourced from `VMM_KERNEL` or `target/vmm/boot/x86_64/vmlinux`)
  and the uncompressed `newc` cpio initramfs directly into its `.rodata` section
  at compile time via `include_bytes!`; neither asset is emitted as a sidecar
  file in `runtime/` or `shim_cache`, and neither is duplicated into
  `libboxlite`. `EngineCapabilities` advertises `builtin_kernel` and
  `builtin_initramfs` as `true` for Native on Linux x86_64 while keeping Libkrun
  unchanged (`builtin_initramfs: false`). On cold boot, when
  `InstanceSpec.kernel` (`advanced.kernel`) is unset, the adapter uses the
  embedded kernel, and an explicit `advanced.kernel` always overrides it. It
  attaches only the `vda` container disk, rejects disk-backed
  `InstanceSpec.guest_rootfs`, and defaults to `console=hvc0`. It always boots
  from the embedded initramfs (overridable by `kernel.initramfs`) via `rdinit=`
  (omitted when a custom `kernel.initramfs` is supplied without an explicit
  `rdinit=`), and the runtime init pipeline skips guest rootfs preparation for
  native boxes.
  The single filesystem device exports logical shares below its aggregate root;
  matching mount instructions are sent only for the native engine.
- **Runtime control.** The host-only `vmm.sock` serves HTTP/1.1 over a serial
  control thread (`src/boxlite/src/vmm/vmm_socket.rs`, exported across Unix hosts
  from `src/boxlite/src/vmm/mod.rs`). Server-side listener binding (`0o600`
  owner-only permissions via `fchmodat`), accept-loop backoff, per-connection
  read/server timeouts, and HTTP dispatch (`serve_until`, `serve_connections`,
  `answer_with_shutdown`, `check_request`, `handle_http`) validate each request
  before invoking the shim handler. Libkrun runs without a control listener
  on both Linux and macOS. `src/boxlite/src/vmm/vmm_socket/transport.rs`
  provides the cross-platform Unix-domain transport: both Linux and macOS share
  the `O_NONBLOCK` + `MSG_DONTWAIT` + Tokio readiness/deadline non-blocking path
  after connect/accept, while Linux uses `SO_SNDTIMEO` connect, `SOCK_CLOEXEC`,
  `MSG_NOSIGNAL`, `MSG_CMSG_CLOEXEC`, and `SO_PEERCRED` (`same_user`), and macOS
  uses `SO_NOSIGPIPE` on the listener and client streams, `FD_CLOEXEC` via
  `fcntl` on received descriptors, and `getpeereid` (`same_user`). Both
  platforms can read the peer UID at the transport layer; at the route layer,
  Linux x86_64 `native` mount routes and `POST /v1/vm-control` enforce
  same-UID peer authorization (while `/v1/resize-disk` preserves its existing
  behavior of ignoring peer UID). `POST /v1/resize-disk` routes a
  target size by `block_id` through
  [`VmControl::resize_disk`](../../../../src/vmm/README.md#virtio-block-device).
  `POST /v1/mount-control` accepts [directory delivery](../../../../src/vmm/README.md#host-directory-delivery)
  operations, with a directory descriptor attached when registering a mount.
  `POST /v1/vm-control` uses the route as its only version. Each request is a
  unit `VmCommand` (`Pause`, `Save`, `Resume`, or `Stop`) tagged by `op`, and each
  reply is a unit `VmReply` (`Paused`, `Saved`, `Resumed`, or `StopRequested`) tagged by
  `status`, with no host paths, file descriptors, or unknown fields.
  `answer_with_shutdown` starts a fresh `CHECKPOINT_WRITE_TIMEOUT` write window
  once execution finishes and, on `ControlError::ShimShutdown`, flushes an HTTP
  500 `ControlError::Failed` reply before terminating the shim process. On the
  client side,
  `vmm_socket::exchange` and `exchange_for_run` use `exchange_blocking_http` to send `ControlOp`
  requests with a whole-exchange deadline across Unix platforms. The
  `vmm_socket::request` wrapper is compiled only for tests.
  The dispatcher routes Stop, Pause and Resume to the registered Native control
  (`NativeControl::status` also reports the live `VmStatus`). `VmCommand::Save`
  is wired through `capture_checkpoint()` to `VmControl::save_checkpoint()`,
  while `EngineCapabilities::{checkpoint_export, checkpoint_restore}` and
  `memory_checkpoint_platform()` are enabled only for `VmmKind::Native` on
  Linux x86_64 builds with the `native` feature (`"linux-x86_64-kvm"`). Mount
  and resize requests are admitted independently at both ends of the socket.

  The `box.sock` listener forwards guest RPCs, including Mount and Detach.
- **Runtime resize.** `LiteBox::resize` confirms the requested device size,
  runs `resize2fs` in the guest, and saves the completed target in box state.
  Queries read the image capacity, and callers can retry the same target
  after an uncertain or partial result.
- **File size limits.** The VMM bounds guest I/O by virtual disk capacity.
  The host kernel enforces the shim's configured or inherited
  [`RLIMIT_FSIZE` soft limit](../../../../src/boxlite/src/jailer/README.md#layer-3-resource-limits).
- **libkrun assumptions outside `krun/`.**
  - The jailer stages the shim and its adjacent libkrunfw files together under
    `<home>/shims/<digest>/`. The sandbox receives read-only access to that
    directory, and libkrun loads the firmware from beside the shim.
  - The network socket name derives from libkrun's `-krun.sock` suffix
    (`src/boxlite/src/net/socket_path.rs:51-59`).
  - The Linux seccomp filter is written for libkrun's threads
    (`src/boxlite/src/jailer/seccomp.rs:239-243`).

### Shared shim cache

```text
Installed shim + libkrunfw → content digest → <home>/shims/<digest>/
                                               ├─ read-only → Box A shim
                                               └─ read-only → Box B shim
```

The cache hashes filenames, lengths, and contents in filename order. The
runtime can reuse a digest in-process when source file metadata matches and the
timestamps were stable before hashing. A cold start copies into a staging
directory and renames it into place after writing the completion stamp. Boxes
using the same shim and firmware share one published directory; on Linux x86_64,
the embedded Native VMM kernel and initramfs live in `boxlite-shim`'s `.rodata`
and are therefore covered by the shim binary's digest without separate sidecar
files.

- **Inline hot path.** `ShimController::start` calls `stage_shim_async`,
  which first runs `try_stage_shim_cached` inline on the caller thread without
  waiting on the `LIFECYCLE_LOCK` write lock or entering `spawn_blocking`. It
  collects source metadata via `collect_sources` (the shim binary and adjacent
  `libkrunfw.*` firmware), reuses the `MEMO` digest, takes a non-blocking
  `LIFECYCLE_LOCK.try_read()`, and verifies `.complete` existence, cached file
  lengths (`complete_stamp`), and the 60s `STAMP_REFRESH_INTERVAL`.
- **Async singleflight on misses.** When the hot path misses (cold cache,
  shim or firmware change, active `LIFECYCLE_LOCK` writer, or expired 60s
  refresh), `stage_shim_async` coalesces callers in `ASYNC_STAGE_FLIGHTS`
  (`Weak<tokio::sync::OnceCell<...>>`) keyed by `AsyncFlightKey`:
  canonicalized `cache_dir` (including missing tail components), logical
  `source_key` (canonicalized parent directory plus logical filename), and
  source `fingerprints` so concurrent firmware changes do not return a stale
  generation. While the initializing task stays active, at most one task per
  wave enters `tokio::task::spawn_blocking(stage_shim)`. Waiters share the
  `Ok`/`Err` outcome, the initializing task removes the flight entry on
  completion to prevent cross-wave negative caching, and `Weak` references plus
  `retain` prevent leaks after cancellation or drop. `ShimController::start`
  falls back to `StagedShim::Fallback` only on storage errors and propagates
  `BoxliteError::Engine` (such as blocking task join or panic errors).
- **Synchronous path.** `stage_shim` remains for the synchronous fallback
  (`ShimSpawner` / `StagedShim::Unstaged`) and unit tests.

## Guest boot contract

The table compares what the guest gets from libkrun today with what it gets
from the new VMM.

| Item | libkrun today | New VMM | Milestone |
| --- | --- | --- | --- |
| Kernel | libkrunfw: Linux 6.12 with 32 patches, loaded as a shared library | a pinned LTS kernel file with BoxLite's config: `Image` on arm64; `bzImage` or ELF `vmlinux` on x86_64. On Linux x86_64, `boxlite-shim` embeds the pinned ELF64 kernel directly into `.rodata` via `include_bytes!` (no sidecar file in `runtime/` or `shim_cache`, not duplicated into `libboxlite`; `EngineCapabilities.builtin_kernel` is `true`), and `advanced.kernel` explicitly overrides it | M1 |
| PID 1 | `init.krun`, which starts the agent as its child | `boxlite-guest` | M2 |
| Root filesystem | a throwaway virtio-fs root; `init.krun` then mounts `/dev/vdb` | uncompressed `newc` cpio initramfs embedded directly into `boxlite-shim`'s `.rodata` via `include_bytes!` on Linux x86_64 (`InstanceSpec.guest_rootfs` is `None`, `EngineCapabilities.builtin_initramfs` is `true`, `disk_rootfs` is `false`, no sidecar file in `runtime/` or `shim_cache`, not duplicated into `libboxlite`, overridable via `kernel.initramfs`; promoted from initial rootfs and remounted read-only by `boxlite-guest`) | M2 |
| Command line | libkrun's defaults (`libkrun/src/vmm/src/vmm_config/kernel_cmdline.rs:7-11`), `init=/init.krun` and `KRUN_*` variables | `console=hvc0 panic=-1 reboot=k quiet no_timer_check 8250.nr_uarts=0 clocksource=kvm-clock page_reporting.page_reporting_order=6` (256 KiB balloon free-page reporting order so fragmented blocks freed by `free_initrd_mem()` are reclaimed; per Linux `mm/page_reporting.c`, `PAGE_REPORTING_CAPACITY (32) << order` puts the expected zone watermark at 8 MiB vs. 128 MiB at order 10) with `rdinit=/boxlite/bin/boxlite-guest` (omitted when a custom `kernel.initramfs` is supplied or custom cmdline sets `rdinit=`), then the agent's environment as quoted `"KEY=value"` parameters (entries with an empty key, `=` in the key, or `"` are skipped, and `rdinit` is filtered), then `-- --listen vsock://2695 --notify vsock://2696`; on x86_64, one `virtio_mmio.device=` per device at the front | M2 |
| Disks | `vda` is the container disk (qcow2, read-write) and `vdb` the guest root (raw, read-only); names follow attach order | `vda` container disk (qcow2, read-write); no guest root disk | M2 |
| virtio-fs | one device per share: `BoxLiteShared` (read-write) and one per volume | one device, with each share as an export under it | M2 (SHARED), M3 (volumes) |
| vsock | guest CID 3; host `box.sock` to guest port 2695 for gRPC, guest to host port 2696 as the ready signal (`src/shared/src/constants.rs:20-26`) | unchanged | M2 |
| Network | virtio-net to gvproxy in the shim (a stream socket with 4-byte length prefixes on Linux, datagrams with the `VFKT` handshake on macOS), with 192.168.127.2/24 set by the agent | unchanged; no TSI | M2 |
| Console | virtio-console `hvc0` into `console.log`, truncated at each boot | unchanged; M1 first boots on the PL011 or 8250 | M1–M2 |
| Other devices | virtio-rng, and virtio-balloon with free page reporting (`libkrun/src/devices/src/virtio/balloon/device.rs:28-30`) | unchanged | M2 |
| Wall clock | PL031 (arm64) or kvm-clock (x86_64) at boot; on macOS, resync over vsock datagram port 123 | the same at boot, with the CMOS RTC registered as `rtc0` on x86_64; M2 chooses the resync mechanism | M1–M2 |
| End of the VM | the agent writes `exit.json`, syncs and calls `reboot(RESTART)`; libkrun then exits the process | the same guest steps; `run()` returns `GuestReset` | M2 |
| Start failure | libkrun reports every error as `-EINVAL`, and the adapter probes the hypervisor for the cause | typed errors | M2 |

M1 boots only a test initramfs, so its command line names the serial console
(`console=ttyAMA0` for the arm64 PL011, `console=ttyS0` for the x86 8250) and no
root disk.

As PID 1, `boxlite-guest` takes on these duties in M2:

- **Take over `init.krun`'s setup** (`libkrun/init/init.c:504-570`, `:1290`,
  `:1364-1374`):
  - mount devtmpfs on `/dev`, proc, sysfs, cgroup2 on `/sys/fs/cgroup`, devpts,
    and `/dev/shm`;
  - make `/` a shared mount;
  - set `RLIMIT_NPROC` and `RLIMIT_NOFILE`;
  - set the hostname.
- **Bring `lo` up in every box.** Today the agent raises it only when
  networking is enabled (`src/guest/src/network.rs:178-192`), and boxes without
  networking still need 127.0.0.1.
- **Never exit.**
  - Today the panic hook calls `exit(1)` (`src/guest/src/main.rs:83-85`). As
    PID 1, that panics a stock kernel.
  - Fatal paths therefore sync and reset, and `panic=-1` turns a kernel panic
    into a reset.
- **Keep boot inputs small.**
  - The kernel caps the command line: 2 KiB on arm64
    (`src/boxlite/src/litebox/init/tasks/guest_entrypoint.rs:36-41`).
  - It also caps the number of boot environment entries: 32 under libkrunfw's
    `CONFIG_INIT_ENV_ARG_LIMIT`.
  - Non-ASCII or oversized boot environment entries are skipped from the kernel
    command line with character-boundary-safe redaction in warning logs
    (`src/boxlite/src/litebox/init/tasks/guest_entrypoint.rs`), while the full
    container environment still arrives over gRPC.
  - Everything else keeps arriving over gRPC.

These three boot/runtime integration patch groups come from BoxLite's pinned
[libkrunfw revision `e0647fa7`][libkrunfw-patches]. They are the patches this
boot contract replaces, rather than an inventory of every architecture or
device patch in libkrunfw:

- **Init death and reboot:** [0001, `Don't panic when init dies`][init-death]
  and [0002, `Ignore run_cmd on orderly reboot`][orderly-reboot]. An agent
  that never exits, plus `panic=-1`, replaces them.
- **vsock datagrams:** the [0003–0008 patch series][libkrunfw-patches], ending
  in `0008-virtio-vsock-support-dgrams.patch`. The macOS clock resync uses
  datagrams; M2 chooses its replacement.
- **TSI:** [0009, `Transparent Socket Impersonation implementation`][tsi]
  and [0010, `allow hijacking sockets`][tsi-hijack]. Unused: the network
  factory always returns gvproxy (`src/boxlite/src/net/mod.rs:481-484`).

[libkrunfw-patches]: https://github.com/boxlite-ai/libkrunfw/tree/e0647fa7a3932c4570fb2c0fd483b9f7a382ebdd/patches
[init-death]: https://github.com/boxlite-ai/libkrunfw/blob/e0647fa7a3932c4570fb2c0fd483b9f7a382ebdd/patches/0001-krunfw-Don-t-panic-when-init-dies.patch
[orderly-reboot]: https://github.com/boxlite-ai/libkrunfw/blob/e0647fa7a3932c4570fb2c0fd483b9f7a382ebdd/patches/0002-krunfw-Ignore-run_cmd-on-orderly-reboot.patch
[tsi]: https://github.com/boxlite-ai/libkrunfw/blob/e0647fa7a3932c4570fb2c0fd483b9f7a382ebdd/patches/0009-Transparent-Socket-Impersonation-implementation.patch
[tsi-hijack]: https://github.com/boxlite-ai/libkrunfw/blob/e0647fa7a3932c4570fb2c0fd483b9f7a382ebdd/patches/0010-tsi-allow-hijacking-sockets-tsi_hijack.patch

### Boot path

No firmware or boot loader runs in the guest. As in libkrun, Firecracker and
crosvm, the VMM is the boot loader: it writes the kernel and its boot data into
guest RAM and starts the boot vCPU at the kernel's entry point, as Linux's boot
protocols require (`Documentation/arch/arm64/booting.rst`,
`Documentation/arch/x86/boot.rst`).

| Step | arm64 (HVF, KVM) | x86_64 (KVM, WHP) |
| --- | --- | --- |
| Load the kernel | the `Image` at its text offset from a 2 MiB aligned base (`booting.rst:135-137`) | a `bzImage`'s protected-mode kernel at 1 MiB, or an ELF `vmlinux` at the addresses its program headers name, 16 MiB by default (`arch/x86/Kconfig:2096-2098`) |
| Describe the machine | a device tree in the last 2 MiB of RAM: memory, each CPU with the `psci` enable method, a `psci` node with the HVC conduit, the GIC, the timer, the `apb_pclk` clock the PL011 and PL031 name, the PL011, the PL031, each device as `virtio,mmio`, and the command line as `bootargs`; Firecracker writes the same nodes, with an `ns16550a` UART in place of the PL011 ([Firecracker `src/vmm/src/arch/aarch64/fdt.rs:351–397`](https://github.com/firecracker-microvm/firecracker/blob/68698adfee9b252df130b7a98e3ba04eb81f0f54/src/vmm/src/arch/aarch64/fdt.rs#L351-L397)) | `boot_params` at `0x7000`: the setup header, which a `bzImage` carries at offset `0x1f1` and the VMM fills in for a `vmlinux`, the e820 memory map, and `cmd_line_ptr` to the command line at `0x2_0000`, which names each `virtio_mmio.device=` (`boot.rst:1371-1376`); an MP table at `0x9_FC00` that lists each vCPU, the IOAPIC and its interrupt sources |
| CPU state at entry | MMU off, interrupts masked in `PSTATE.DAIF`, at EL1 (`booting.rst:169-176`) | 64-bit mode with paging on: identity-mapped page tables and a GDT with flat `__BOOT_CS` and `__BOOT_DS`, interrupts off (`boot.rst:1394-1402`) |
| Boot vCPU registers | PC at the `Image`'s first instruction, X0 at the device tree, X1 to X3 zero (`booting.rst:162-165`, `:423-424`) | RIP at the 64-bit entry, which for a `bzImage` is the load address plus `0x200`; RSI at `boot_params` (`boot.rst:1390-1392`, `:1401-1402`) |
| Other vCPUs | powered off until the kernel calls PSCI `CPU_ON` (`booting.rst:447-453`) | waiting for the boot vCPU's INIT and SIPI to each one the MP table lists; KVM's in-kernel local APIC holds them in `KVM_MP_STATE_UNINITIALIZED` (`KVM_GET_MP_STATE` in the KVM API), where `KVM_RUN` blocks and returns `EAGAIN` once INIT or SIPI arrives (`arch/x86/kvm/x86.c:11487-11518`) |

Firecracker sets the same state. On arm64 every vCPU gets PSTATE at EL1h with
DAIF masked, and only vCPU 0 gets PC and X0
([Firecracker `src/vmm/src/arch/aarch64/regs.rs:23`](https://github.com/firecracker-microvm/firecracker/blob/68698adfee9b252df130b7a98e3ba04eb81f0f54/src/vmm/src/arch/aarch64/regs.rs#L23),
[Firecracker `src/vmm/src/arch/aarch64/vcpu.rs:338–373`](https://github.com/firecracker-microvm/firecracker/blob/68698adfee9b252df130b7a98e3ba04eb81f0f54/src/vmm/src/arch/aarch64/vcpu.rs#L338-L373)).
On x86_64 the boot vCPU gets RIP, RSI pointing at the zero page, long mode, and
identity page tables from `0x9000` ([Firecracker `src/vmm/src/arch/x86_64/regs.rs:86–107`](https://github.com/firecracker-microvm/firecracker/blob/68698adfee9b252df130b7a98e3ba04eb81f0f54/src/vmm/src/arch/x86_64/regs.rs#L86-L107),
[Firecracker `src/vmm/src/arch/x86_64/regs.rs:247–282`](https://github.com/firecracker-microvm/firecracker/blob/68698adfee9b252df130b7a98e3ba04eb81f0f54/src/vmm/src/arch/x86_64/regs.rs#L247-L282)).

x86_64 needs the MP table because it boots without ACPI or a device tree:
without the table or an ACPI MADT, Linux turns off the IOAPIC and SMP
(`arch/x86/kernel/apic/apic.c:1270-1276`, `arch/x86/kernel/smpboot.c:1088-1090`).
Linux looks for it in low memory, including the last KiB below 640 KiB
(`arch/x86/kernel/mpparse.c:612-614`), where Firecracker and libkrun write it
([Firecracker `src/vmm/src/arch/x86_64/mod.rs:271–272`](https://github.com/firecracker-microvm/firecracker/blob/68698adfee9b252df130b7a98e3ba04eb81f0f54/src/vmm/src/arch/x86_64/mod.rs#L271-L272),
`libkrun/src/arch/src/x86_64/mod.rs:266-268`). Firecracker's table lists each
vCPU, an ISA bus, the IOAPIC and its interrupt sources
([Firecracker `src/vmm/src/arch/x86_64/mptable.rs:177–231`](https://github.com/firecracker-microvm/firecracker/blob/68698adfee9b252df130b7a98e3ba04eb81f0f54/src/vmm/src/arch/x86_64/mptable.rs#L177-L231)).

The kernel then boots itself (Linux v6.12):

1. **Entry.** On arm64 the `Image` header's first two instructions run:
   `efi_signature_nop`, a NOP that carries the PE/COFF `MZ` magic, then
   `b primary_entry`. The kernel keeps X0 as its device tree pointer, turns on
   its MMU and calls `start_kernel` (`arch/arm64/kernel/head.S:60-61`,
   `:169-170`, `:521-533`, `:243`). On x86_64 a `bzImage` decompresses itself
   from its entry at `0x200` (`arch/x86/boot/compressed/head_64.S:285-288`,
   `:477`), and the kernel's `startup_64` calls `x86_64_start_kernel`
   (`arch/x86/kernel/head_64.S:38`, `:474`).
2. **Machine.** `start_kernel` reads the device tree or `boot_params` and the
   command line in `setup_arch` (`init/main.c:903`, `:925`).
3. **CPUs and devices.** `kernel_init_freeable` starts the other vCPUs in
   `smp_init`, then probes drivers in `do_basic_setup` (`init/main.c:1572`,
   `:1580`). The virtio-mmio probe reads each device's magic value and ID
   (`drivers/virtio/virtio_mmio.c:640`, `:656`), and each read is an MMIO exit
   to the VMM's device.
4. **Root and init.** The native VMM boots from an initramfs root: the kernel
   unpacks the initramfs into rootfs and `kernel_init` executes the `rdinit=`
   program as PID 1 (`init/main.c:594-605`, `:1509`), which promotes `/` and
   remounts both the initial and promoted rootfs mounts read-only.
5. **Agent.** `boxlite-guest` applies its sysctl hardening and forks its zygote
   before any thread (`src/guest/src/main.rs:106-120`). It then serves gRPC on
   vsock port 2695, connects to port 2696 to report ready, and waits for
   `Guest.Init` (`src/guest/src/service/server.rs:107-163`).

## Room for later milestones

- **M6, hot-plug mounts.**
  - One virtio-fs device serves every export, so a mount added at runtime is a
    new entry in the fs device's export table, sent to it as a message.
  - No bus device, interrupt line or guest rescan is involved.
  - The jailed shim still needs access to the new host directory, for example
    as a descriptor passed from the runtime.
- **M7, dynamic resources.**
  - `max_vcpus` defines possible CPUs at boot. Once startup settles, the host
    keeps a thread for each granted vCPU ([#2885](https://github.com/boxlite-ai/boxlite/issues/2885)).
    The guest brings CPUs online and offline: PSCI `CPU_ON` and `CPU_OFF` on
    arm64, INIT and SIPI on x86_64.
  - A hotplug region directly above RAM is reserved at boot. virtio-mem adds
    and removes blocks in it with `map_memory` and `unmap_memory`.
- **M8, memory snapshots.**
  - The exit contract already requires pending I/O to finish before vCPU
    state is saved (`src/hypervisor/src/exit.rs`).
  - vCPU registers, interrupt-controller state (`hv_gic_state_*` on HVF, vgic
    attributes on KVM) and device state are plain data. They are serialised
    with serde, as in all four surveyed VMMs that take snapshots.
  - Device snapshots plan to map the memory file copy-on-write through
    `map_memory`.
- **M9, GPU.**
  - BoxLite's own devices stay on virtio-mmio.
  - A PCI transport serves only passed-through devices, in the ECAM and BAR
    windows the layout reserves. On arm64, 32-bit BARs come from the unused
    part of the device window.
  - M9 adds an MSI call to `Vm` for those devices.
- **M10, Windows hosts.** `boxlite-hypervisor` reserves a `whp` module for WHP
  on Windows x86_64, and the [backend table](#hypervisor-backend-interface)
  lists its calls. It differs from HVF and KVM in three ways:
  - WHP emulates only local APICs, so the IOAPIC, PIC and PIT run in userspace
    and a raised line ends in `WHvRequestInterrupt`. M10 decides which crate
    owns them. OpenVMM keeps them in its chipset crate, which programs MSI
    routes into the backend (`vmm_core/virt/src/irqcon.rs:24-29`). When the
    guest ends a level-triggered interrupt, `WHvRunVpExitReasonX64ApicEoi`
    returns its vector to the WHP backend. Inside `Vcpu::run`, that backend
    forwards EOI to the userspace IOAPIC through a shared controller or
    callback, then resumes WHP; it does not return EOI as a `VcpuExit` to the
    VMM loop. M10 wires that controller interaction, as QEMU does inside its
    WHP exit handling (`target/i386/whpx/whpx-all.c:2332-2335`).
  - A memory-access exit gives the instruction bytes and the guest address,
    not the access width or data. The backend's `emulator` decodes the
    instruction, as OpenVMM does with its `x86emu` crate, so `MmioRead` and
    `MmioWrite` keep their shape.
  - An unrecoverable guest exception
    (`WHvRunVpExitReasonUnrecoverableException`) is `Error::UnhandledExit`,
    and QEMU pauses the VM on it (`target/i386/whpx/whpx-all.c:2684-2694`).
    KVM instead reports an x86 triple fault as `KVM_EXIT_SHUTDOWN`, which the
    backend maps to `Reset`. M10 decides whether WHP matches KVM.

## VMM Checkpoint Contract and Shim RO Path Forwarding

To keep VMM-agnostic checkpoint plumbing independent of hypervisor-specific
capture/restore wiring, `boxlite` defines a shared capability and launch
contract in [`src/boxlite/src/vmm/mod.rs`](../../../../src/boxlite/src/vmm/mod.rs),
[`src/boxlite/src/vmm/checkpoint.rs`](../../../../src/boxlite/src/vmm/checkpoint.rs),
and the shim controller:

- **Stable engine IDs and fail-closed capability gate:** `VmmKind::as_checkpoint_engine_id()`
  maps each engine to a stable lowercase metadata identifier (`"libkrun"`,
  `"firecracker"`, `"native"`). `EngineCapabilities::{checkpoint_export, checkpoint_restore}`
  are `true` and `VmmKind::memory_checkpoint_platform()` returns
  `Some("linux-x86_64-kvm")` only for `VmmKind::Native` on Linux x86_64 builds
  with the `native` feature; all other engines and platforms stay `false`/`None`
  so requests fail closed with `BoxliteError::Unsupported`.
  `VmmKind::validate_memory_checkpoint()` and
  `InstanceSpec::validate_capabilities()` gate `nested_virtualization = true`
  against `EngineCapabilities::nested_virtualization`, allowing trusted Linux
  x86_64 Native export/restore and failing closed on other engines and
  platforms. `ArchiveImportPolicy::UntrustedRemote`, REST runtime, and
  `ExperimentalFeature::NestedVirtualization` gates remain enforced.
- **Per-box checkpoint staging layout and path derivation:** `BoxFilesystemLayout::checkpoint_dir()`
  and `checkpoint_dir_for()` (`src/boxlite/src/runtime/layout.rs`) define the
  per-box `checkpoint/` staging directory, while `BoxFilesystemLayout::prepare()`
  enforces `0o700` permissions on `box/tmp` via an `O_NOFOLLOW | O_DIRECTORY | O_CLOEXEC`
  descriptor. `vmm::checkpoint::resolve_vmm_paths()` derives the control socket
  and per-box tmp directory, `vmm::checkpoint::checkpoint_capture_dir()`
  resolves the fixed single-slot capture directory `{box_tmp_dir}/checkpoint`,
  and `vmm::checkpoint::checkpoint_capture_files()` resolves the dual-file pair
  (`{box_tmp_dir}/checkpoint/state` and `{box_tmp_dir}/checkpoint/memory`).
  The Runtime owns box-level lifecycle orchestration, the launch disk set, and
  the [archive transaction](../../../concepts/storage.md).
- **Dual-file contract and seccomp-safe atomic capture:** `CheckpointTarget`
  and `CheckpointFiles` both carry `{ state_path, memory_path }` pairs. Each
  Native backend owns its pause/save/resume state machine, concurrency
  exclusion, and terminal shutdown signaling.
  `vmm::checkpoint::capture_checkpoint()` provides a stateless atomic
  directory-slot capture helper that validates `box/tmp` via
  `O_NOFOLLOW | O_DIRECTORY | O_CLOEXEC` (owned by the current effective UID, no
  `0o022` write bits), rejects symlinked slot, temporary, or backup paths, sets
  `SIGXFSZ` to `SIG_IGN` so file-size limits surface as write errors, creates a
  private `0o700` `{box_tmp_dir}/.checkpoint.tmp/` directory, verifies both
  `state` and `memory` outputs are regular non-symlink files, and publishes
  `{box_tmp_dir}/checkpoint/` atomically (swapping through `.checkpoint.old` on
  directory replacement and preserving the existing slot on failure). On Linux
  it uses `SYS_renameat2`, `mkdirat`, and `unlinkat(..., AT_REMOVEDIR)` so it
  stays within the shim's seccomp allowlist.
- **Native save wiring and disconnect guards:**
  `NativeControl::save_checkpoint()` delegates to `boxlite_vmm::VmControl::export()`.
  `VmRun` threads `resolve_vmm_paths()?.box_tmp_dir` through `Controls::register()`
  and `serve_control()`, and `dispatch.rs` routes `VmCommand::Save` through
  `capture_checkpoint(&box_tmp_dir, ..., peer_closed)`.
  Before dispatching `ControlOp::Vm`, `vmm_socket.rs` checks `peer_closed()` and
  drops stale commands if the client has disconnected (including an expired
  compensating `Resume` queued past the client deadline, avoiding late state
  mutation behind the Runtime `Paused` fence); `capture_checkpoint()` checks
  `peer_closed()` again right before `publish_capture_dir()` so a disconnected
  client aborts publication and cleans up `.checkpoint.tmp/`. On Linux x86_64
  and macOS, `peer_closed()` uses non-blocking `poll(2)` checking
  `POLLHUP | POLLERR | POLLNVAL` (`events = POLLOUT` on macOS so XNU reports
  `POLLHUP` on full disconnects; `events = 0` on Linux; `ppoll(2)` is outside
  the VMM seccomp allowlist) so half-closed writers (`SHUT_WR`) still waiting
  for a reply are preserved; Linux aarch64 falls back to a zero-length
  `sendmsg(2)`.
- **Control error mapping and pause-timeout cancellation:**
  `boxlite_vmm::VmControl::pause(timeout)` cancels only an unconsumed
  `Command::Park(epoch)` on timeout, advancing `state.epoch` and marking
  concurrent `wait_paused` waiters for that epoch as cancelled (`InvalidState`)
  without disturbing an active `Pausing`/`Paused` transition; passive
  `wait_paused(timeout)` leaves the request queued. `ControlError` preserves
  `InvalidState` (HTTP `409 Conflict` -> `BoxliteError::InvalidState`) and
  `TimedOut` (HTTP `504 Gateway Timeout`). `VmHandle` maps `TimedOut` back to
  `io::ErrorKind::TimedOut`, while `litebox::checkpoint` maps `InvalidState` to
  `BoxliteError::InvalidState` and `TimedOut` to `BoxliteError::Engine`.
- **Runtime export guards and `Paused` fence:** Before sending `Pause`,
  `capture_full_checkpoint_with_platform()` checks `vm.list_mounts()`: non-empty
  active hot mounts are rejected with `BoxliteError::Unsupported`,
  `VmmError::Unsupported` and empty results proceed, and any other error fails
  closed. In `litebox::checkpoint::pause()`, only `Unsupported` and
  `InvalidInput` disarm `ResumeGuard`; `Failed`, `TimedOut`, and `InvalidState`
  keep it armed so ambiguous pauses attempt `Resume`. `ResumeGuard` tracks a
  three-state machine (`Pending` / `Failed` / `Done`) and verifies
  `VmReply::Resumed`: an explicit `Resume` transitions to `Failed` before
  sending so a failure or panic never triggers a duplicate `Resume` in `Drop`,
  while still cleaning `tmp/checkpoint` best-effort. When `Resume` fails
  (including after a `Save` timeout), `capture_full_checkpoint_with_platform()`
  leaves the VM alive without sending `Stop` and, while holding disk and
  lifecycle admission, fences both in-memory and DB state to `BoxStatus::Paused`
  (retaining the in-memory fence if DB persistence fails) until explicit
  `stop()` cleans up the box.
- **`InstanceSpec.checkpoint_restore` and shim RO forwarding:**
  `InstanceSpec.checkpoint_restore: Option<CheckpointFiles>` (`#[serde(default)]`)
  carries optional saved `state` and `memory` file paths from the host launcher
  into `boxlite-shim` via `build_serializable_config()`.
- **Restore delivery:** `VmHandle::start_restore()` accepts a synchronous
  `BeforeWrite` callback executed after child spawn and `shim.pid` creation but
  before the first config byte is written to stdin. `ShimController` always
  requires a supplied permit (`permit.is_none()` fails closed with
  `BoxliteError::Unsupported`). When `jailer_enabled` is true, restore calls
  `jailer::verify_jailed_restore_ready()` to require Linux cgroup v2 and an
  absent or empty per-box `cgroup.procs` (non-Linux / cgroup v1 return
  `Unsupported`, live PIDs return `InvalidState`, unreadable or non-directory
  cgroup paths return `Engine`), and `ShimSpawner::spawn_with_permit()` passes
  `require_cgroup = true` to `jail.prepare_async()` so an unavailable Linux
  sandbox, non-`bwrap_only` composite sandbox, or cgroup v2 setup failure fails
  closed instead of degrading without a cgroup. On `stop()` of a
  `Paused` jailed Linux box, `BoxImpl::stop_inner()` calls
  `jailer::reap_box_and_verify_empty()` and refuses to commit `Stopped` until
  `cgroup.procs` drains empty within the stop deadline. If the permit returns an
  error, `ChildGuard` kills and reaps the child before any config is delivered.
  `ShimController::start()`
  enforces `VmmKind::validate_memory_checkpoint("restore", config.nested_virtualization)`
  before spawning the shim so unsupported/unenabled engines fail closed with
  `BoxliteError::Unsupported`. Other engines without checkpoint restore continue
  to reject `checkpoint_restore.is_some()` in `unsupported_requests()`. When
  `checkpoint_restore` is enabled and set, `ShimController` collects both
  `state_path` and `memory_path` plus any read-only `BlockDevice` paths via
  `collect_extra_ro_paths()` and passes them to
  `ShimSpawner::with_extra_ro_paths()`, which grants deduplicated read-only
  `PathAccess` entries in the shim sandbox without widening cold-boot boxes.
- **Native restore wiring:** `NativeVmmInstance` (`src/boxlite/src/vmm/native/engine.rs`)
  distinguishes cold boot (`Boot(VmConfig)` -> `Vm::new`) from snapshot restore
  (`Restore { files, config }` -> `Vm::from_state`), sharing device mapping
  helpers (`build_disks`, `build_filesystem`, `build_vsock`, `build_network`),
  console sink setup, `mounts` registry creation, `NativeControl`
  registration, and `VmExit` translation. In restore mode,
  `unsupported_requests()` drops the `advanced.kernel` requirement while keeping
  the disk rootfs and non-datagram network checks. `build_restore_config()`
  forwards `nested_virtualization: spec.nested_virtualization` and sets
  `RestoreConfig::rebind_fs_roots = true` whenever `fs_shares` is non-empty (an
  empty share list keeps `rebind_fs_roots = false` so strict `(dev, ino)`
  verification remains active). When `rebind_root == true`,
  `AggregateFs::restore` accepts a superset of saved exports and appends
  additional `fs_shares` directories (such as `uservol0..N`) in ascending name
  order after restoring saved allocators, while still strictly validating
  presence and `read_only` consistency for every saved export; when
  `rebind_root == false`, exact export-count matching remains enforced. For
  app-snapshot restores carrying dynamic `options.volumes` or `options.env`,
  `VmmSpawnTask` invokes `Container.PostRestore` after `wait_for_guest_ready`
  to bind-mount directory and single-file volumes inside the container mount
  namespace (reusing `open_tree` + `mount_setattr(MOUNT_ATTR_RDONLY)` +
  `clone3`/`setns`/`move_mount`) and merge `options.env` into `Container.env`
  for subsequent `exec` calls (falling back to cold boot via
  `RestoreFailure::CanFallback` on failure when only read-only mounts or env
  overrides are present, or failing closed via
  `RestoreFailure::PostRestoreFailed` without cold-boot fallback when a writable
  host volume is attached).

## References

The survey behind the names and the layout, the exit contract, the boot path and
the M10 notes used these pinned sources:

| Project | Pin | Files |
| --- | --- | --- |
| [Firecracker](https://github.com/firecracker-microvm/firecracker/tree/68698adfee9b252df130b7a98e3ba04eb81f0f54) | `68698ad` | `src/vmm/src/vstate/`, `src/vmm/src/arch/*/layout.rs`, `src/vmm/src/arch/aarch64/regs.rs`, `src/vmm/src/arch/aarch64/vcpu.rs`, `src/vmm/src/arch/aarch64/fdt.rs`, `src/vmm/src/arch/x86_64/regs.rs`, `src/vmm/src/arch/x86_64/vcpu.rs`, `src/vmm/src/arch/x86_64/mod.rs`, `src/vmm/src/arch/x86_64/mptable.rs` |
| [VIRTIO](https://docs.oasis-open.org/virtio/virtio/v1.4/cs01/virtio-v1.4-cs01.html) | `1.4 CS01` | §2.1 (device status), §2.4 (reset), §2.7 (split queues), §4.2.2 (MMIO register layout) |
| [crosvm](https://github.com/google/crosvm/tree/4c88690f44c382e34bdff7ad18ca10f8f9de6aa2) | `4c88690` | `hypervisor/src/lib.rs`, `devices/src/bus.rs`, `aarch64/src/lib.rs` |
| [OpenVMM](https://github.com/microsoft/openvmm/tree/998904f2debee98416c5d007a17f05be1b7dad34) | `998904f` | `vmm_core/virt_whp/src/`, `vmm_core/virt/src/irqcon.rs`, `vm/x86/x86emu/` |
| [cloud-hypervisor](https://github.com/cloud-hypervisor/cloud-hypervisor/tree/c24527002473dec810ef98fe3befb558ff2d5ede) | `c245270` | `hypervisor/src/`, `vm-device/src/bus.rs`, `arch/src/*/layout.rs`, `README.md` |
| [libkrun](https://github.com/boxlite-ai/libkrun/tree/a66775ca9f93a2662031c366a6c5d7b9da0e3bc3) | `a66775c` | `src/hvf/src/lib.rs`, `src/vmm/src/builder.rs`, `init/init.c`, `src/devices/src/legacy/vcpu.rs`, `src/arch/src/x86_64/mod.rs`, `src/devices/src/fdt/aarch64.rs` |
| [alioth](https://github.com/google/alioth/tree/9d39a5d288fcd8630a24c5e762e4c31e97f1840f) | `9d39a5d` | `alioth/src/hv/hv.rs`, `alioth/src/arch/*/layout.rs` |
| [hyperlight](https://github.com/hyperlight-dev/hyperlight/tree/398e7957c194ef6227d79fa729fd8dd43e5dc117) | `398e795` | `src/hyperlight_host/src/hypervisor/virtual_machine/mod.rs` |
| [kvm-ioctls](https://github.com/rust-vmm/kvm-ioctls/tree/668b30b650c7032efcd1c3c82c065bd44036bea9) | `668b30b` | `kvm-ioctls/src/ioctls/vcpu.rs`, `kvm-ioctls/src/ioctls/vm.rs` |
| [applevisor](https://github.com/Impalabs/applevisor/tree/e39e718fdc8aef7c65efe091c54d6a50eb33537e) | `e39e718` | `src/vcpu.rs`, `src/gic.rs` |
| [dragonball (Kata Containers)](https://github.com/kata-containers/kata-containers/tree/68b56713d9fa37d4cf4613c775c78b14465eb7ab) | `68b5671` | `src/dragonball/src/vmm.rs`, `src/dragonball/crates/dbs_boot/` |
| [Linux](https://github.com/torvalds/linux/tree/v6.12) | `v6.12` | `Documentation/arch/arm64/booting.rst`, `Documentation/arch/x86/boot.rst`, `arch/arm64/kernel/head.S`, `arch/x86/boot/compressed/head_64.S`, `arch/x86/kernel/head_64.S`, `init/main.c`, `init/do_mounts.c`, `drivers/virtio/virtio_mmio.c`, `drivers/firmware/psci/psci.c`, `arch/arm64/kvm/psci.c`, `arch/arm64/kernel/cpuinfo.c`, `arch/x86/kernel/apic/apic.c`, `arch/x86/kernel/smpboot.c`, `arch/x86/kernel/mpparse.c`, `arch/x86/Kconfig` |
| [QEMU](https://github.com/qemu/qemu/tree/f8aef8a9aed7438083c400da10acabdec485dc9b) | `f8aef8a` | `accel/kvm/kvm-all.c`, `target/arm/hvf/hvf.c`, `target/i386/whpx/whpx-all.c` |

Host APIs:

- **HVF:** the Hypervisor.framework headers `hv_vcpu.h`, `hv_vcpu_types.h`, `hv_vm.h` and
  `hv_gic.h`, in the macOS SDK.
- **KVM:** the [KVM API](https://docs.kernel.org/virt/kvm/api.html).
- **WHP:** the
  [Windows Hypervisor Platform API](https://learn.microsoft.com/en-us/virtualization/api/hypervisor-platform/hypervisor-platform).
