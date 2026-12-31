// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! Architectural values supplied by the machine's boot loader, and the x86
//! backend operations that install them.

use crate::{Result, Vcpu, Vm};

/// One CPUID response; the VMM selects guest features and topology.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct X86CpuidEntry {
    pub leaf: u32,
    pub subleaf: u32,
    pub subleaf_required: bool,
    pub eax: u32,
    pub ebx: u32,
    pub ecx: u32,
    pub edx: u32,
}

/// One model-specific register write selected by the VMM.
#[derive(Clone, Copy, Debug)]
pub struct X86Msr {
    pub index: u32,
    pub value: u64,
}

/// A decoded x86 segment descriptor, independent of the host API.
#[derive(Clone, Copy, Debug, Default)]
pub struct X86Segment {
    pub base: u64,
    pub limit: u32,
    pub selector: u16,
    /// Access byte followed by the flags nibble in bits 12..15, as in a GDT.
    pub attributes: u16,
}

/// The registers needed to enter an x86 kernel directly.
///
/// The machine owns these values, including mode bits and all guest addresses.
/// Other general-purpose registers start at zero; x87/SSE start in reset state.
/// Secondary CPUs should retain their architectural reset state until INIT/SIPI.
#[derive(Clone, Copy, Debug, Default)]
pub struct X86BootRegisters {
    pub rip: u64,
    pub rsp: u64,
    pub rsi: u64,
    pub rflags: u64,
    pub cr0: u64,
    pub cr3: u64,
    pub cr4: u64,
    pub efer: u64,
    pub code: X86Segment,
    pub data: X86Segment,
    pub gdt_base: u64,
    pub gdt_limit: u16,
    pub idt_base: u64,
    pub idt_limit: u16,
}

/// Adjusts how a paused x86 VM snapshot is restored.
#[cfg(target_os = "linux")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct X86RestoreOptions {
    /// Pass `KVM_CLOCK_REALTIME` to `KVM_SET_CLOCK`, advancing the restored
    /// guest clock by the host wall-clock time elapsed since the snapshot.
    ///
    /// Defaults to `false`, which restores the saved clock unchanged and keeps
    /// the guest monotonic clock from jumping after an offline pause. Enabling
    /// this requires the snapshot to record `KVM_CLOCK_REALTIME` and the host
    /// to advertise it through `KVM_CAP_ADJUST_CLOCK`.
    pub clock_realtime: bool,
}

/// Boot configuration and paused platform-state transfer for an x86 VM.
pub trait X86Vm: Vm<Vcpu: X86Vcpu> {
    /// Captures VM-global state and starts a snapshot round with all vCPUs and
    /// IRQ producers stopped. Complete pending userspace I/O first, then save
    /// the VM and call [`X86Vcpu::save_state`] or [`X86DetachedVcpu::save_state`]
    /// once per vCPU in the round.
    /// Non-snapshot backends report Unsupported.
    #[cfg(target_os = "linux")]
    fn save_state(&self) -> Result<X86VmState> {
        Err(crate::Error::vm_state(
            "save",
            std::io::Error::new(std::io::ErrorKind::Unsupported, "unsupported backend"),
        ))
    }

    /// Restores the VM clock offset after RAM is mapped and before any
    /// [`X86Vcpu::restore_state`] call on the identically configured destination.
    /// Uses the default [`X86RestoreOptions`], which excludes snapshot downtime.
    /// Discard the destination after any ioctl error: writes are not transactional.
    #[cfg(target_os = "linux")]
    fn restore_before_vcpus(&self, _state: &X86VmState) -> Result<()> {
        Err(crate::Error::vm_state(
            "restore",
            std::io::Error::new(std::io::ErrorKind::Unsupported, "unsupported backend"),
        ))
    }

    /// Restores the VM clock offset with explicit [`X86RestoreOptions`].
    ///
    /// Backends that cannot honor [`X86RestoreOptions::clock_realtime`] report
    /// Unsupported instead of silently restoring the default clock.
    #[cfg(target_os = "linux")]
    fn restore_before_vcpus_with_options(
        &self,
        state: &X86VmState,
        options: X86RestoreOptions,
    ) -> Result<()> {
        if options.clock_realtime {
            return Err(crate::Error::vm_state(
                "restore",
                std::io::Error::new(
                    std::io::ErrorKind::Unsupported,
                    "backend cannot restore with clock_realtime",
                ),
            ));
        }
        self.restore_before_vcpus(state)
    }

    /// Restores PIC0, PIC1, IOAPIC and PIT2 after every vCPU has completed
    /// [`X86Vcpu::restore_state`] and before any [`Vcpu::run`] call.
    /// Discard the destination after any ioctl error: writes are not transactional.
    #[cfg(target_os = "linux")]
    fn restore_after_vcpus(&self, _state: &X86VmState) -> Result<()> {
        Err(crate::Error::vm_state(
            "restore",
            std::io::Error::new(std::io::ErrorKind::Unsupported, "unsupported backend"),
        ))
    }

    /// Host-supported CPUID values, before the VMM applies guest topology and
    /// policy. They are a ceiling: a guest must not see features beyond them.
    fn supported_cpuid(&self) -> &[X86CpuidEntry];

    /// Whether the guest may advertise CET shadow stack (SHSTK): the host
    /// supports reading and writing the guest's shadow stack pointer and
    /// snapshots include it. Backends without snapshot support return false,
    /// so the VMM keeps SHSTK masked.
    fn supports_shstk_snapshot(&self) -> bool {
        false
    }
}

/// Boot configuration and paused-state transfer for an x86 vCPU.
pub trait X86Vcpu: Vcpu {
    /// Releases the worker binding after the caller completes pending device I/O.
    /// Every x86 backend must allow the detached vCPU to bind to another thread.
    /// A rejection returns the still-bound vCPU to the caller.
    fn detach(self) -> VcpuDetach<Self>
    where
        Self: Sized;

    /// Captures a stopped CPU without entering the guest. Complete I/O first.
    /// Start each snapshot round with [`X86Vm::save_state`]. KVM rejects saves
    /// before that call and permits one successful save per vCPU in the round.
    /// A failed capture can be retried in the same round.
    /// The image is architecture- and host-version-specific. The default reports
    /// Unsupported (with placeholder CPU id 0) for non-snapshot backends/mocks.
    #[cfg(target_os = "linux")]
    fn save_state(&mut self) -> Result<X86VcpuState> {
        Err(crate::Error::ConfigureVcpu {
            id: 0,
            operation: "save CPU state (unsupported backend)",
            source: std::io::Error::from(std::io::ErrorKind::Unsupported),
        })
    }

    /// Overwrites a fresh CPU after [`X86Vm::restore_before_vcpus`] without
    /// entering the guest. Discard the destination VM on any error once the
    /// first restore write is attempted. The default reports Unsupported
    /// (with placeholder CPU id 0) for non-snapshot backends/mocks.
    /// After this Linux-only restore installs the pvclock MSRs, call the
    /// cross-platform [`Vcpu::notify_guest_stopped`] on each vCPU's owning
    /// thread before its first [`Vcpu::run`].
    #[cfg(target_os = "linux")]
    fn restore_state(&mut self, _state: &X86VcpuState) -> Result<()> {
        Err(crate::Error::ConfigureVcpu {
            id: 0,
            operation: "restore CPU state (unsupported backend)",
            source: std::io::Error::from(std::io::ErrorKind::Unsupported),
        })
    }

    /// Installs the machine's CPUID and MSR policy. Call it before
    /// [`set_boot_registers`](Self::set_boot_registers).
    fn set_cpu_features(&mut self, cpuid: &[X86CpuidEntry], msrs: &[X86Msr]) -> Result<()>;

    /// Installs the entry registers. Only the boot vCPU needs them; the others
    /// keep their reset state until INIT/SIPI.
    fn set_boot_registers(&mut self, state: &X86BootRegisters) -> Result<()>;
}

/// VM-global KVM x86 platform state; not a portable or stable wire format.
///
/// Only supported on the same host and KVM environment, with the same enabled
/// VM capabilities (including in-kernel IRQ chips and PIT creation flags). All vCPUs,
/// userspace I/O and external IRQ producers must be quiescent during transfer.
/// RAM, per-vCPU state, IRQ routing and device/irqfd configuration are separate.
/// KVM's running timers make capture non-atomic even with stopped vCPUs.
/// KVM_SET_PIT2 rebases the host `count_load_time` for channels 1 and 2 and
/// restarts channel 0 with its initial `count`. This loses sub-tick phase
/// and can re-arm one-shot modes 0, 1 and 4.
///
/// A created PIT is captured even if the guest never programmed it: its reset
/// channels/flags must overwrite the destination, not be confused with no PIT.
#[cfg(target_os = "linux")]
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct X86VmState {
    /// PIC master (0), PIC slave (1), IOAPIC (2), in that order.
    pub irqchips: [X86IrqchipState; 3],
    /// None only when the source never created an in-kernel PIT.
    #[serde(with = "exact_abi_option_serde")]
    pub pit: Option<kvm_bindings::kvm_pit_state2>,
    /// Full GET_CLOCK image: guest nanoseconds (from which SET_CLOCK rebuilds
    /// the offset), flags, realtime and host TSC correlation. The default
    /// restore passes zero flags to SET_CLOCK and excludes snapshot downtime;
    /// [`X86RestoreOptions::clock_realtime`] opts into adding it.
    #[serde(with = "exact_abi_serde")]
    pub clock: kvm_bindings::kvm_clock_data,
}

/// An owned IRQ-chip image with fully initialized backing storage.
///
/// Unlike a public raw union, the private image cannot be replaced with a
/// partially initialized member. Constructors zero it before writing a payload;
/// deserialization requires a full ABI image. Exposes only shared access.
#[cfg(target_os = "linux")]
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub struct X86IrqchipState(#[serde(with = "exact_abi_serde")] kvm_bindings::kvm_irqchip);

#[cfg(target_os = "linux")]
impl X86IrqchipState {
    /// Builds a PIC image (chip ID 0 or 1).
    pub fn pic(chip_id: u32, pic: kvm_bindings::kvm_pic_state) -> Self {
        let mut image = kvm_bindings::kvm_irqchip {
            chip_id,
            ..Default::default()
        };
        image.chip.pic = pic;
        Self(image)
    }

    /// Builds the IOAPIC image (chip ID 2).
    pub fn ioapic(ioapic: kvm_bindings::kvm_ioapic_state) -> Self {
        let mut image = kvm_bindings::kvm_irqchip {
            chip_id: 2,
            ..Default::default()
        };
        image.chip.ioapic = ioapic;
        Self(image)
    }

    /// Immutable ioctl image; mutable access would break initialization guarantees.
    pub fn as_kvm(&self) -> &kvm_bindings::kvm_irqchip {
        &self.0
    }
}

#[cfg(target_os = "linux")]
impl PartialEq for X86IrqchipState {
    fn eq(&self, other: &Self) -> bool {
        let (a, b) = (&self.0, &other.0);
        if a.chip_id != b.chip_id || a.pad != b.pad {
            return false;
        }
        // Compare the active payload, not the inactive union tail. The private
        // image's constructors/decoder initialize every backing byte,
        // even if a caller supplies a mismatched tag via pic() or decoding.
        // SAFETY: that enforced invariant makes every union view initialized.
        unsafe {
            match a.chip_id {
                0 | 1 => a.chip.pic == b.chip.pic,
                2 => {
                    let (a, b) = (&a.chip.ioapic, &b.chip.ioapic);
                    a.base_address == b.base_address
                        && a.ioregsel == b.ioregsel
                        && a.id == b.id
                        && a.irr == b.irr
                        && a.pad == b.pad
                        && a.redirtbl
                            .iter()
                            .zip(&b.redirtbl)
                            .all(|(a, b)| a.bits == b.bits)
                }
                // Unknown IDs compare deterministically. Restore validates the
                // expected IRQ chip IDs before issuing ioctls.
                _ => a.chip.dummy == b.chip.dummy,
            }
        }
    }
}

/// A paused KVM x86 CPU image, specific to this architecture, host CPU and
/// KVM/kernel version; not a portable or stable wire format.
///
/// KVM_SET_XSAVE restores x87, SSE and enabled extended state from `xsave`.
/// The image also carries the dedicated FPU capture and owned CPUID/MSR arrays.
/// Capture probes KVM's advertised MSRs plus the 28 writable MTRRs, IA32_XSS,
/// and IA32_DEBUGCTLMSR. Capture and restore gate SGX launch key hashes on
/// SGX_LC and IA32_PERF_CAPABILITIES on PDCM and a nonzero PMU version in CPUID.
/// It excludes MTRRcap, Hyper-V's
/// `0x4000_0000..=0x4000_01ff` window and the x2APIC range carried by `lapic`.
/// MCE bank configuration via KVM_X86_SETUP_MCE is outside this interface.
///
/// When KVM exposes KVM_VCPU_TSC_OFFSET, vCPUs share a host TSC reference per
/// frequency at the VM clock capture and restore points. The resulting offsets
/// preserve their relative TSC skew. Legacy kernels use direct TSC MSR access.
/// Restore writes TSC_ADJUST and TSC first. The async page-fault interrupt
/// vector and IA32_PERF_CAPABILITIES precede ordinary MSRs, followed by
/// IA32_FEATURE_CONTROL, TSC_DEADLINE, then RTIT_CTL. APICv requires the host
/// kernel fix `9cfec6d097c6` or its backport for LAPIC transfer.
///
/// Requires completed userspace I/O and a stopped vCPU. `nested_state` carries
/// KVM nested state when CPUID advertises VMX or SVM. Hyper-V SynIC,
/// guest-debug configuration, VM clock/irqchip/PIT state and RAM are
/// intentionally outside this image; restore those separately if used.
/// Restore requires a fresh, never-entered vCPU so omitted optional facilities
/// retain reset state, never arbitrary destination state. Do not enable dynamic
/// host XSTATE permissions after creating either the source or destination vCPU.
/// Capture and restore reject paged 32-bit PAE because SREGS omits cached PDPTRs.
/// When guest CPUID advertises CET shadow stack (SHSTK), the image also stores
/// the guest shadow stack pointer (SSP), read and written through
/// `KVM_GET_ONE_REG` and `KVM_SET_ONE_REG`. A host without that capability
/// cannot snapshot SHSTK, so capture fails and the VMM keeps SHSTK masked.
/// Capture and restore both require a nonempty CPUID.
#[cfg(target_os = "linux")]
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct X86VcpuState {
    #[serde(with = "exact_abi_serde")]
    pub regs: kvm_bindings::kvm_regs,
    #[serde(with = "exact_abi_serde")]
    pub sregs: kvm_bindings::kvm_sregs,
    #[serde(with = "fpu_serde")]
    pub fpu: kvm_bindings::kvm_fpu,
    /// Complete XSAVE buffer, including the kernel-sized flexible tail.
    /// Decoding permits at most 65536 u32 words (256 KiB), a policy ceiling
    /// with room for host XSTATE components beyond the fixed KVM region.
    #[serde(deserialize_with = "vcpu_state_serde::words::<_, _, 65536>")]
    pub xsave: Vec<u32>,
    /// Captured CPUID leaves; decoding uses KVM's maximum entry count,
    /// matching the buffer accepted by the restore path.
    #[serde(
        deserialize_with = "vcpu_state_serde::entries::<_, _, { kvm_bindings::KVM_MAX_CPUID_ENTRIES }>"
    )]
    pub cpuid: Vec<kvm_bindings::kvm_cpuid_entry2>,
    /// Readable MSRs from the filtered KVM-advertised and supplemental list.
    /// Decoding permits at most 4096 entries.
    /// This is a decoding policy, not KVM's per-ioctl MSR batch limit.
    #[serde(deserialize_with = "vcpu_state_serde::entries::<_, _, MAX_SNAPSHOT_MSR_ENTRIES>")]
    pub msrs: Vec<kvm_bindings::kvm_msr_entry>,
    #[serde(with = "exact_abi_serde")]
    pub xcrs: kvm_bindings::kvm_xcrs,
    #[serde(with = "exact_abi_serde")]
    pub debug_regs: kvm_bindings::kvm_debugregs,
    #[serde(with = "exact_abi_serde")]
    pub events: kvm_bindings::kvm_vcpu_events,
    #[serde(with = "exact_abi_serde")]
    pub mp_state: kvm_bindings::kvm_mp_state,
    #[serde(with = "exact_abi_serde")]
    pub lapic: kvm_bindings::kvm_lapic_state,
    pub tsc_khz: u32,
    /// Raw KVM nested virtualization state (`struct kvm_nested_state` header
    /// plus variable tail) when CPUID advertises VMX or SVM.
    pub nested_state: Option<X86NestedState>,
    /// Guest CET shadow stack pointer (SSP), present only when `cpuid`
    /// advertises SHSTK. Restore writes it after CPUID, MSRs and XSAVE.
    pub ssp: Option<u64>,
}

/// Fixed header size of Linux's `struct kvm_nested_state` ABI.
#[cfg(target_os = "linux")]
pub const NESTED_STATE_HEADER_BYTES: usize = 128;
/// Maximum serialized `X86NestedState` size permitted by BoxLite (64 KiB).
#[cfg(target_os = "linux")]
pub const MAX_NESTED_STATE_BYTES: usize = 65_536;
/// `KVM_STATE_NESTED_FORMAT_VMX`.
#[cfg(target_os = "linux")]
pub const NESTED_STATE_FORMAT_VMX: u16 = 0;
/// `KVM_STATE_NESTED_FORMAT_SVM`.
#[cfg(target_os = "linux")]
pub const NESTED_STATE_FORMAT_SVM: u16 = 1;
/// `KVM_STATE_NESTED_GUEST_MODE`.
#[cfg(target_os = "linux")]
pub const NESTED_STATE_FLAG_GUEST_MODE: u16 = 0x1;
/// `KVM_STATE_NESTED_RUN_PENDING`.
#[cfg(target_os = "linux")]
pub const NESTED_STATE_FLAG_RUN_PENDING: u16 = 0x2;
/// Size of `vmcs12` / `vmcb12` payload in `kvm_nested_state.data`.
#[cfg(target_os = "linux")]
pub const NESTED_STATE_VMCS_BYTES: usize = 4096;

/// Raw Linux KVM `struct kvm_nested_state` image (header plus variable tail).
///
/// Preserves the exact kernel byte layout, including 128-byte header-only forms
/// (L1 `VMXON` without `vmcs12`, and SVM with `GIF=0`) as well as newer kernel
/// header fields stored in `hdr.pad`.
#[cfg(target_os = "linux")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct X86NestedState(Vec<u8>);

#[cfg(target_os = "linux")]
impl X86NestedState {
    /// Validates and wraps a raw `kvm_nested_state` byte image.
    pub fn from_bytes(bytes: Vec<u8>) -> std::io::Result<Self> {
        let state = Self(bytes);
        state.validate_static()?;
        Ok(state)
    }

    /// Raw ABI bytes (`hdr` followed by any variable-length `data` tail).
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    /// `hdr.flags` (little-endian `u16` at offset 0).
    pub fn flags(&self) -> u16 {
        u16::from_le_bytes([self.0[0], self.0[1]])
    }

    /// `hdr.format` (little-endian `u16` at offset 2).
    pub fn format(&self) -> u16 {
        u16::from_le_bytes([self.0[2], self.0[3]])
    }

    /// `hdr.size` (little-endian `u32` at offset 4).
    pub fn size(&self) -> u32 {
        u32::from_le_bytes([self.0[4], self.0[5], self.0[6], self.0[7]])
    }

    /// Checks core `kvm_nested_state` ABI invariants without rejecting unknown
    /// future kernel flag bits or private `hdr.vmx`/`hdr.svm` subfields.
    pub fn validate_static(&self) -> std::io::Result<()> {
        fn invalid(msg: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> std::io::Error {
            std::io::Error::new(std::io::ErrorKind::InvalidData, msg)
        }
        let len = self.0.len();
        if !(NESTED_STATE_HEADER_BYTES..=MAX_NESTED_STATE_BYTES).contains(&len) {
            return Err(invalid(format!(
                "nested state length {len} outside {NESTED_STATE_HEADER_BYTES}..={MAX_NESTED_STATE_BYTES}"
            )));
        }
        let header_size = self.size() as usize;
        if header_size != len {
            return Err(invalid(format!(
                "nested state header size {header_size} does not match byte length {len}"
            )));
        }
        let format = self.format();
        if !matches!(format, NESTED_STATE_FORMAT_VMX | NESTED_STATE_FORMAT_SVM) {
            return Err(invalid(format!("unsupported nested state format {format}")));
        }
        let flags = self.flags();
        let guest_mode = flags & NESTED_STATE_FLAG_GUEST_MODE != 0;
        let run_pending = flags & NESTED_STATE_FLAG_RUN_PENDING != 0;
        if run_pending && !guest_mode {
            return Err(invalid("nested state sets RUN_PENDING without GUEST_MODE"));
        }
        let min_guest_bytes = NESTED_STATE_HEADER_BYTES + NESTED_STATE_VMCS_BYTES;
        if guest_mode && len < min_guest_bytes {
            return Err(invalid(format!(
                "GUEST_MODE nested state length {len} below minimum {min_guest_bytes}"
            )));
        }
        Ok(())
    }
}

#[cfg(target_os = "linux")]
impl serde::Serialize for X86NestedState {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        s.serialize_bytes(&self.0)
    }
}

#[cfg(target_os = "linux")]
impl<'de> serde::Deserialize<'de> for X86NestedState {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        // Borrow first: reject oversized payloads before allocating.
        let bytes = <&[u8] as serde::Deserialize>::deserialize(d)?;
        if bytes.len() > MAX_NESTED_STATE_BYTES {
            return Err(serde::de::Error::custom(format!(
                "nested state size {} exceeds {MAX_NESTED_STATE_BYTES}-byte limit",
                bytes.len()
            )));
        }
        Self::from_bytes(bytes.to_vec()).map_err(serde::de::Error::custom)
    }
}

/// Serde adapter for the 12 core [`X86VcpuState`] fields (excluding
/// `nested_state` and `ssp`), matching the pre-V5 snapshot wire prefix.
///
/// Deserializing produces `nested_state: None` and `ssp: None`.
#[cfg(target_os = "linux")]
pub mod x86_vcpu_core_serde {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    use super::{
        MAX_SNAPSHOT_MSR_ENTRIES, X86VcpuState, exact_abi_serde, fpu_serde, vcpu_state_serde,
    };

    struct FpuRef<'a>(&'a kvm_bindings::kvm_fpu);

    impl Serialize for FpuRef<'_> {
        fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
            fpu_serde::serialize(self.0, s)
        }
    }

    #[derive(Serialize)]
    struct CoreRef<'a> {
        regs: &'a kvm_bindings::kvm_regs,
        sregs: &'a kvm_bindings::kvm_sregs,
        fpu: FpuRef<'a>,
        xsave: &'a [u32],
        cpuid: &'a [kvm_bindings::kvm_cpuid_entry2],
        msrs: &'a [kvm_bindings::kvm_msr_entry],
        xcrs: &'a kvm_bindings::kvm_xcrs,
        debug_regs: &'a kvm_bindings::kvm_debugregs,
        events: &'a kvm_bindings::kvm_vcpu_events,
        mp_state: &'a kvm_bindings::kvm_mp_state,
        lapic: &'a kvm_bindings::kvm_lapic_state,
        tsc_khz: u32,
    }

    #[derive(Deserialize)]
    struct CoreOwned {
        #[serde(deserialize_with = "exact_abi_serde::deserialize")]
        regs: kvm_bindings::kvm_regs,
        #[serde(deserialize_with = "exact_abi_serde::deserialize")]
        sregs: kvm_bindings::kvm_sregs,
        #[serde(deserialize_with = "fpu_serde::deserialize")]
        fpu: kvm_bindings::kvm_fpu,
        #[serde(deserialize_with = "vcpu_state_serde::words::<_, _, 65536>")]
        xsave: Vec<u32>,
        #[serde(
            deserialize_with = "vcpu_state_serde::entries::<_, _, { kvm_bindings::KVM_MAX_CPUID_ENTRIES }>"
        )]
        cpuid: Vec<kvm_bindings::kvm_cpuid_entry2>,
        #[serde(deserialize_with = "vcpu_state_serde::entries::<_, _, MAX_SNAPSHOT_MSR_ENTRIES>")]
        msrs: Vec<kvm_bindings::kvm_msr_entry>,
        #[serde(deserialize_with = "exact_abi_serde::deserialize")]
        xcrs: kvm_bindings::kvm_xcrs,
        #[serde(deserialize_with = "exact_abi_serde::deserialize")]
        debug_regs: kvm_bindings::kvm_debugregs,
        #[serde(deserialize_with = "exact_abi_serde::deserialize")]
        events: kvm_bindings::kvm_vcpu_events,
        #[serde(deserialize_with = "exact_abi_serde::deserialize")]
        mp_state: kvm_bindings::kvm_mp_state,
        #[serde(deserialize_with = "exact_abi_serde::deserialize")]
        lapic: kvm_bindings::kvm_lapic_state,
        tsc_khz: u32,
    }

    pub fn serialize<S: Serializer>(
        state: &X86VcpuState,
        s: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        CoreRef {
            regs: &state.regs,
            sregs: &state.sregs,
            fpu: FpuRef(&state.fpu),
            xsave: &state.xsave,
            cpuid: &state.cpuid,
            msrs: &state.msrs,
            xcrs: &state.xcrs,
            debug_regs: &state.debug_regs,
            events: &state.events,
            mp_state: &state.mp_state,
            lapic: &state.lapic,
            tsc_khz: state.tsc_khz,
        }
        .serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        d: D,
    ) -> std::result::Result<X86VcpuState, D::Error> {
        let core = CoreOwned::deserialize(d)?;
        Ok(X86VcpuState {
            regs: core.regs,
            sregs: core.sregs,
            fpu: core.fpu,
            xsave: core.xsave,
            cpuid: core.cpuid,
            msrs: core.msrs,
            xcrs: core.xcrs,
            debug_regs: core.debug_regs,
            events: core.events,
            mp_state: core.mp_state,
            lapic: core.lapic,
            tsc_khz: core.tsc_khz,
            nested_state: None,
            ssp: None,
        })
    }
}

#[cfg(target_os = "linux")]
pub(crate) const MAX_SNAPSHOT_MSR_ENTRIES: usize = 4096;

#[cfg(target_os = "linux")]
mod exact_abi_serde {
    use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
    use std::{fmt, marker::PhantomData};

    pub(super) fn serialize<S: Serializer, T: Serialize>(
        value: &T,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        value.serialize(s)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>, T: de::DeserializeOwned>(
        d: D,
    ) -> Result<T, D::Error> {
        struct AbiBytes<T>(PhantomData<T>);

        impl<'de, T: de::DeserializeOwned> de::Visitor<'de> for AbiBytes<T> {
            type Value = T;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "exactly {} ABI bytes", size_of::<T>())
            }

            fn visit_bytes<E: de::Error>(self, bytes: &[u8]) -> Result<T, E> {
                if bytes.len() != size_of::<T>() {
                    return Err(E::invalid_length(bytes.len(), &self));
                }
                T::deserialize(de::value::BorrowedBytesDeserializer::new(bytes))
            }

            fn visit_seq<A: de::SeqAccess<'de>>(self, mut seq: A) -> Result<T, A::Error> {
                let expected = size_of::<T>();
                if let Some(len) = seq.size_hint().filter(|&len| len != expected) {
                    return Err(de::Error::invalid_length(len, &self));
                }
                let mut bytes = Vec::with_capacity(expected);
                for i in 0..expected {
                    bytes.push(
                        seq.next_element::<u8>()?
                            .ok_or_else(|| de::Error::invalid_length(i, &self))?,
                    );
                }
                if seq.next_element::<u8>()?.is_some() {
                    return Err(de::Error::invalid_length(expected + 1, &self));
                }
                self.visit_bytes(&bytes)
            }
        }

        d.deserialize_bytes(AbiBytes(PhantomData))
    }

    pub(super) struct ExactAbi<T>(pub(super) T);

    impl<'de, T: de::DeserializeOwned> Deserialize<'de> for ExactAbi<T> {
        fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            deserialize(d).map(Self)
        }
    }
}

#[cfg(target_os = "linux")]
mod exact_abi_option_serde {
    use super::exact_abi_serde::ExactAbi;
    use serde::{Deserialize, Deserializer, Serialize, Serializer, de::DeserializeOwned};

    pub(super) fn serialize<S: Serializer, T: Serialize>(
        value: &Option<T>,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        value.serialize(s)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>, T: DeserializeOwned>(
        d: D,
    ) -> Result<Option<T>, D::Error> {
        Option::<ExactAbi<T>>::deserialize(d).map(|value| value.map(|entry| entry.0))
    }
}

// Bounds are checked before reading elements; never reserve from an untrusted
// length. These guards also protect callers that decode X86VcpuState directly.
#[cfg(target_os = "linux")]
mod vcpu_state_serde {
    use super::exact_abi_serde::ExactAbi;
    use serde::{
        Deserialize, Deserializer,
        de::{self, SeqAccess, Visitor},
    };
    use std::{fmt, marker::PhantomData};

    fn bounded<'de, D, T, const N: usize>(d: D) -> Result<Vec<T>, D::Error>
    where
        D: Deserializer<'de>,
        T: Deserialize<'de>,
    {
        struct Bounded<T, const N: usize>(PhantomData<T>);
        impl<'de, T: Deserialize<'de>, const N: usize> Visitor<'de> for Bounded<T, N> {
            type Value = Vec<T>;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "at most {N} CPU entries with an exact declared length")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let len = seq
                    .size_hint()
                    .filter(|&len| len <= N)
                    .ok_or_else(|| de::Error::custom("CPU sequence too long"))?;
                let mut values = Vec::new();
                for i in 0..len {
                    values.push(
                        seq.next_element()?
                            .ok_or_else(|| de::Error::invalid_length(i, &self))?,
                    );
                }
                if seq.next_element::<de::IgnoredAny>()?.is_some() {
                    return Err(de::Error::invalid_length(len + 1, &self));
                }
                Ok(values)
            }
        }
        d.deserialize_seq(Bounded::<T, N>(PhantomData))
    }

    pub(super) fn words<'de, D, T, const N: usize>(d: D) -> Result<Vec<T>, D::Error>
    where
        D: Deserializer<'de>,
        T: Deserialize<'de>,
    {
        bounded::<D, T, N>(d)
    }

    pub(super) fn entries<'de, D, T, const N: usize>(d: D) -> Result<Vec<T>, D::Error>
    where
        D: Deserializer<'de>,
        T: de::DeserializeOwned,
    {
        bounded::<D, ExactAbi<T>, N>(d)
            .map(|entries| entries.into_iter().map(|entry| entry.0).collect())
    }
}

// kvm-bindings omits kvm_fpu serde. Encode explicit fields into an exact ABI-
// sized byte buffer rather than reading C padding or using variable-width ints.
#[cfg(target_os = "linux")]
mod fpu_serde {
    use kvm_bindings::kvm_fpu;
    use serde::{Deserialize, Deserializer, Serializer, de};

    pub(super) fn serialize<S: Serializer>(f: &kvm_fpu, s: S) -> Result<S::Ok, S::Error> {
        let mut bytes = [0u8; size_of::<kvm_fpu>()];
        let mut offset = 0;
        macro_rules! put {
            ($value:expr) => {{
                let value = $value;
                bytes[offset..offset + value.len()].copy_from_slice(&value);
                offset += value.len();
            }};
        }
        for v in f.fpr {
            put!(v);
        }
        put!(f.fcw.to_le_bytes());
        put!(f.fsw.to_le_bytes());
        put!([f.ftwx, f.pad1]);
        put!(f.last_opcode.to_le_bytes());
        put!(f.last_ip.to_le_bytes());
        put!(f.last_dp.to_le_bytes());
        for v in f.xmm {
            put!(v);
        }
        put!(f.mxcsr.to_le_bytes());
        put!(f.pad2.to_le_bytes());
        debug_assert_eq!(offset, bytes.len());
        s.serialize_bytes(&bytes)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<kvm_fpu, D::Error> {
        // Borrow first: no declared length causes allocation, even usize::MAX.
        let bytes = <&[u8]>::deserialize(d)?;
        if bytes.len() != size_of::<kvm_fpu>() {
            return Err(de::Error::custom("incorrect FPU ABI size"));
        }
        let mut offset = 0;
        macro_rules! get {
            ($n:expr) => {{
                let mut value = [0u8; $n];
                value.copy_from_slice(&bytes[offset..offset + $n]);
                offset += $n;
                value
            }};
        }
        let mut f = kvm_fpu::default();
        for v in &mut f.fpr {
            *v = get!(16);
        }
        f.fcw = u16::from_le_bytes(get!(2));
        f.fsw = u16::from_le_bytes(get!(2));
        f.ftwx = get!(1)[0];
        f.pad1 = get!(1)[0];
        f.last_opcode = u16::from_le_bytes(get!(2));
        f.last_ip = u64::from_le_bytes(get!(8));
        f.last_dp = u64::from_le_bytes(get!(8));
        for v in &mut f.xmm {
            *v = get!(16);
        }
        f.mxcsr = u32::from_le_bytes(get!(4));
        f.pad2 = u32::from_le_bytes(get!(4));
        debug_assert_eq!(offset, bytes.len());
        Ok(f)
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::MAX_SNAPSHOT_MSR_ENTRIES;
    use kvm_bindings::KVM_MAX_CPUID_ENTRIES;
    use serde::{
        Deserializer,
        de::{
            DeserializeSeed, SeqAccess, Visitor,
            value::{Error, U8Deserializer},
        },
    };
    struct Sequence {
        declared: Option<usize>,
        actual: usize,
        reads: usize,
    }
    impl<'de> SeqAccess<'de> for &mut Sequence {
        type Error = Error;
        fn size_hint(&self) -> Option<usize> {
            self.declared
        }
        fn next_element_seed<T: DeserializeSeed<'de>>(
            &mut self,
            seed: T,
        ) -> Result<Option<T::Value>, Error> {
            self.reads += 1;
            if self.actual == 0 {
                return Ok(None);
            }
            self.actual -= 1;
            seed.deserialize(U8Deserializer::new(42)).map(Some)
        }
    }
    impl<'de> Deserializer<'de> for &mut Sequence {
        type Error = Error;
        fn deserialize_any<V: Visitor<'de>>(self, v: V) -> Result<V::Value, Error> {
            v.visit_seq(self)
        }
        serde::forward_to_deserialize_any! {
            bool i8 i16 i32 i64 u8 u16 u32 u64 f32 f64 char str string
            bytes byte_buf option unit unit_struct newtype_struct seq tuple
            tuple_struct map struct enum identifier ignored_any
        }
    }

    #[test]
    fn exact_abi_sequence_checks_hints_and_actual_length() {
        type Image = kvm_bindings::kvm_mp_state;
        let width = size_of::<Image>();
        for declared in [Some(0), Some(width - 1), Some(width + 1), Some(usize::MAX)] {
            let mut seq = Sequence {
                declared,
                actual: width,
                reads: 0,
            };
            assert!(super::exact_abi_serde::deserialize::<_, Image>(&mut seq).is_err());
            assert_eq!(seq.reads, 0);
        }
        for declared in [None, Some(width)] {
            for actual in [0, width - 1, width, width + 1] {
                let mut seq = Sequence {
                    declared,
                    actual,
                    reads: 0,
                };
                let result = super::exact_abi_serde::deserialize::<_, Image>(&mut seq);
                if actual == width {
                    assert_eq!(result.unwrap().mp_state, u32::from_ne_bytes([42; 4]));
                } else {
                    assert!(result.is_err(), "{declared:?}, {actual}");
                }
            }
        }
    }

    #[test]
    fn cpu_sequences_enforce_declared_count_and_bound_before_elements() {
        for bound in [65536, KVM_MAX_CPUID_ENTRIES, MAX_SNAPSHOT_MSR_ENTRIES] {
            // No element can be read, hence no element storage can be allocated.
            let mut seq = Sequence {
                declared: Some(bound + 1),
                actual: 1,
                reads: 0,
            };
            let error = match bound {
                65536 => super::vcpu_state_serde::words::<_, u32, 65536>(&mut seq).unwrap_err(),
                KVM_MAX_CPUID_ENTRIES => super::vcpu_state_serde::entries::<
                    _,
                    kvm_bindings::kvm_cpuid_entry2,
                    KVM_MAX_CPUID_ENTRIES,
                >(&mut seq)
                .unwrap_err(),
                _ => super::vcpu_state_serde::entries::<
                    _,
                    kvm_bindings::kvm_msr_entry,
                    MAX_SNAPSHOT_MSR_ENTRIES,
                >(&mut seq)
                .unwrap_err(),
            };
            assert!(error.to_string().contains("too long"));
            assert_eq!(seq.reads, 0);
        }
        for (declared, actual) in [(0, 1), (1, 0), (1, 2), (1, 1)] {
            let mut seq = Sequence {
                declared: Some(declared),
                actual,
                reads: 0,
            };
            let result = super::vcpu_state_serde::words::<_, u8, 2>(&mut seq);
            assert_eq!(result.is_ok(), declared == actual);
        }
    }

    #[test]
    fn snapshot_state_supports_serde_and_equality() {
        fn assert_traits<T: serde::Serialize + for<'de> serde::Deserialize<'de> + PartialEq>() {}
        assert_traits::<super::X86VcpuState>();
    }
    #[test]
    fn vm_snapshot_state_supports_serde_and_equality() {
        fn assert_traits<T: serde::Serialize + for<'de> serde::Deserialize<'de> + PartialEq>() {}
        assert_traits::<super::X86VmState>();
    }

    #[test]
    fn vm_snapshot_pic_only_input_compares_active_payload() {
        use super::{X86IrqchipState, X86VmState};
        use kvm_bindings::{kvm_ioapic_state, kvm_pic_state};
        let mut state = X86VmState {
            // Only PIC payloads are supplied, never a full raw union image.
            irqchips: [
                X86IrqchipState::pic(
                    0,
                    kvm_pic_state {
                        imr: 0xa5,
                        ..Default::default()
                    },
                ),
                X86IrqchipState::pic(1, kvm_pic_state::default()),
                X86IrqchipState::ioapic(kvm_ioapic_state::default()),
            ],
            pit: None,
            clock: Default::default(),
        };
        let same = state.clone();
        assert_eq!(state, same);
        state.irqchips[0] = X86IrqchipState::pic(
            0,
            kvm_pic_state {
                imr: 0x5a,
                ..Default::default()
            },
        );
        assert_ne!(state, same);
        // A mismatched constructor tag is also initialized: equality must not
        // read uninitialized bytes even when the tag selects another payload.
        state.irqchips[0] = X86IrqchipState::pic(2, kvm_pic_state::default());
        assert_eq!(state, state.clone());
        // Inactive PIC-tail bytes do not affect equality after decoding.
        use serde::{
            Deserialize,
            de::value::{BorrowedBytesDeserializer, Error},
        };
        let mut bytes = vec![0u8; size_of::<kvm_bindings::kvm_irqchip>()];
        let zero =
            X86IrqchipState::deserialize(BorrowedBytesDeserializer::<Error>::new(&bytes)).unwrap();
        *bytes.last_mut().unwrap() = 0x7f;
        let tail =
            X86IrqchipState::deserialize(BorrowedBytesDeserializer::<Error>::new(&bytes)).unwrap();
        assert_eq!(zero, tail);
        let mut ioapic = kvm_ioapic_state::default();
        ioapic.redirtbl[7].bits = 0x71 | (1 << 16) | (3 << 56);
        let mut different_ioapic = same.clone();
        different_ioapic.irqchips[2] = X86IrqchipState::ioapic(ioapic);
        assert_ne!(different_ioapic, same);
    }
}

#[cfg(all(test, target_os = "linux"))]
#[path = "../tests/snapshot/mod.rs"]
mod codec_tests;

/// A detach result returning the worker-bound vCPU on rejection.
pub type VcpuDetach<V> =
    std::result::Result<Box<dyn X86DetachedVcpu<Vcpu = V>>, (Box<V>, crate::Error)>;

/// An x86 vCPU with no worker binding. The guest can still send it INIT and SIPI.
pub trait X86DetachedVcpu: Send {
    /// The thread-bound vCPU that [`bind`](Self::bind) returns.
    type Vcpu;

    /// Whether the backend reports a halt or a state waiting for startup.
    /// Use the guest CPU operation to confirm the CPU's online state.
    fn is_quiescent(&self) -> Result<bool>;

    /// Capture this parked CPU in the same [`X86Vm::save_state`] round as
    /// the bound CPUs. Keep it detached and never enter the guest.
    #[cfg(target_os = "linux")]
    fn save_state(&mut self) -> Result<X86VcpuState> {
        Err(crate::Error::ConfigureVcpu {
            id: 0,
            operation: "save CPU state (unsupported backend)",
            source: std::io::Error::from(std::io::ErrorKind::Unsupported),
        })
    }

    /// Binds the vCPU to the calling thread, preserving pending startup events.
    fn bind(self: Box<Self>) -> Result<Self::Vcpu>;
}
