// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! Host hypervisor backends. The [`Vm`] and [`Vcpu`] traits are the contract
//! every backend implements. KVM x86_64 and HVF on macOS arm64 provide VM
//! creation and memory registration, boot registers, vCPU execution and kicks;
//! WHP is reserved for M10.
//!
//! This crate owns host-specific mechanisms; `boxlite-vmm` owns the guest
//! machine configuration, memory backing, execution policy, and devices.
//!
//! Backends are selected at compile time rather than dispatched at run time,
//! since no host has more than one of HVF, KVM and WHP.

mod error;
mod exit;
mod memory;
mod vcpu;
mod vm;

#[cfg(target_arch = "aarch64")]
mod arm64;
#[cfg(target_arch = "aarch64")]
pub use arm64::{Arm64BootRegisters, Arm64Vcpu, CpuOnResult};

#[cfg(target_arch = "x86_64")]
mod x86;
#[cfg(all(target_arch = "x86_64", target_os = "linux"))]
pub use x86::{
    MAX_NESTED_STATE_BYTES, NESTED_STATE_FLAG_GUEST_MODE, NESTED_STATE_FLAG_RUN_PENDING,
    NESTED_STATE_FORMAT_SVM, NESTED_STATE_FORMAT_VMX, NESTED_STATE_HEADER_BYTES,
    NESTED_STATE_VMCS_BYTES, X86IrqchipState, X86NestedState, X86RestoreOptions, X86VcpuState,
    X86VmState, x86_vcpu_core_serde,
};
#[cfg(target_arch = "x86_64")]
pub use x86::{
    VcpuDetach, X86BootRegisters, X86CpuidEntry, X86DetachedVcpu, X86Msr, X86Segment, X86Vcpu,
    X86Vm,
};

pub use error::{Error, Result};
pub use exit::{IoCompletion, VcpuExit};
pub use memory::MemoryRegion;
pub use vcpu::{Vcpu, VcpuHandle};
pub use vm::Vm;

/// One captured CPUID entry; `X86VcpuState::cpuid` is a vector of these.
///
/// Re-exported so callers can name the entry type without depending on
/// `kvm-bindings` directly.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub use kvm_bindings::kvm_cpuid_entry2;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod hvf;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub use hvf::{HvfVcpu, HvfVcpuHandle, HvfVm};

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod kvm;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub use kvm::{DetachedKvmVcpu, KvmVcpu, KvmVcpuHandle, KvmVm, PreparedKvm};

#[cfg(all(target_os = "windows", target_arch = "x86_64"))]
mod whp;

// The exact complement of the three backend cfgs above: without this, a host with
// no backend builds green into a library that exposes no VM operations.
// `boxlite_no_vm_backend` is the one exception: build.rs sets it for an x86_64
// Mac that only runs unit tests which never create a VM.
#[cfg(not(any(
    boxlite_no_vm_backend,
    all(target_os = "macos", target_arch = "aarch64"),
    all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ),
    all(target_os = "windows", target_arch = "x86_64"),
)))]
compile_error!(
    "boxlite-hypervisor supports macOS arm64 (HVF), Linux x86_64/arm64 (KVM) and Windows x86_64 (WHP) only"
);
