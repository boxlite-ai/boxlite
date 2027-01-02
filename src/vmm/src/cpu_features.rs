// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! The CPU features each x86_64 vCPU sees. KVM reports supported guest CPUID
//! and leaves the APIC ID and topology to the VMM (`Documentation/virt/kvm/api.rst`,
//! `KVM_GET_SUPPORTED_CPUID`); Linux reads its APIC ID from leaf 1, then from
//! leaf 0x1F or 0xB, then from 0x8000_001E on AMD.

#[cfg(any(test, target_os = "linux"))]
use std::io;

use boxlite_hypervisor::{X86CpuidEntry, X86Msr};
#[cfg(any(test, target_os = "linux"))]
use vm_memory::GuestAddress;

use crate::config::MAX_VCPUS;
#[cfg(test)]
use crate::memory::ram_ranges;
#[cfg(any(test, target_os = "linux"))]
use crate::{
    error::{Error, Result},
    memory::check_ram_end,
    x86_boot_layout::{CheckedBootLeaf, IDENTITY_END, PageSize},
};

const LEAF_VENDOR: u32 = 0;
const LEAF_FEATURES: u32 = 1;
const LEAF_EXT_FEATURES: u32 = 0x8000_0001;
const LEAF_SVM: u32 = 0x8000_000a;
const VMX: u32 = 1 << 5;
const SVM: u32 = 1 << 2;
const LEAF_STRUCTURED_FEATURES: u32 = 7;
const LEAF_TOPOLOGY: u32 = 0xb;
#[cfg(any(test, target_os = "linux"))]
const LEAF_XSAVE: u32 = 0xd;
const LEAF_TOPOLOGY_V2: u32 = 0x1f;
const LEAF_AMD_ADDRESS_SIZES: u32 = 0x8000_0008;
const LEAF_AMD_TOPOLOGY: u32 = 0x8000_001e;
#[cfg(any(test, target_os = "linux"))]
const LEAF_AMD_EXT_FEATURES_2: u32 = 0x8000_0021;

/// Fixed size of Linux's legacy `struct kvm_xsave` buffer in bytes.
#[cfg(any(test, target_os = "linux"))]
const LEGACY_XSAVE_BYTES: u64 = 4096;
/// Matches Linux's `KVM_CPUID_FLAG_SIGNIFCANT_INDEX` bit in `kvm_cpuid_entry2.flags`.
#[cfg(target_os = "linux")]
const KVM_CPUID_FLAG_SIGNIFCANT_INDEX: u32 = 1 << 0;

/// Leaf 1 ECX: a hypervisor is present, which Linux checks before it looks
/// for KVM and kvmclock.
const HYPERVISOR: u32 = 1 << 31;
/// Leaf 1 ECX: the TSC-deadline timer, which the in-kernel local APIC
/// emulates and which spares Linux its APIC timer calibration.
const TSC_DEADLINE: u32 = 1 << 24;
/// Leaf 1 ECX: mirrors guest `CR4.OSXSAVE`; KVM reports it on live guest
/// vCPU CPUID but omits it from `KVM_GET_SUPPORTED_CPUID` (backing feature: XSAVE bit 26).
#[cfg(any(test, target_os = "linux"))]
const OSXSAVE: u32 = 1 << 27;
/// Leaf 7 subleaf 0 ECX: mirrors guest `CR4.PKE`; KVM reports it on live guest
/// vCPU CPUID but omits it from `KVM_GET_SUPPORTED_CPUID` (backing feature: PKU bit 3).
#[cfg(any(test, target_os = "linux"))]
const OSPKE: u32 = 1 << 4;
/// Leaf 7 subleaf 0 ECX: CET shadow stack (CET_SS or SHSTK).
const SHSTK: u32 = 1 << 7;
/// Leaf 1 EDX: more than one logical processor per package.
const HTT: u32 = 1 << 28;
/// Leaf 1 EBX[15:8]: the CLFLUSH line in 8-byte units, 64 bytes, the same on
/// every host.
const CLFLUSH_LINE: u32 = 8;
/// Topology level types in ECX[15:8] of leaves 0xB and 0x1F.
const LEVEL_SMT: u32 = 1;
const LEVEL_CORE: u32 = 2;
/// APIC ID bits below the package: every ID up to `MAX_VCPUS` is one package.
const CORE_SHIFT: u32 = MAX_VCPUS.next_power_of_two().trailing_zeros();

const MSR_MISC_ENABLE: u32 = 0x1a0;
const MISC_ENABLE_FAST_STRING: u64 = 1;
/// KVM's reset value: branch trace store and PEBS unavailable.
const MISC_ENABLE_KVM_RESET: u64 = (1 << 11) | (1 << 12);
const MSR_MTRR_DEF_TYPE: u32 = 0x2ff;
const MTRR_ENABLE: u64 = 1 << 11;
const MTRR_WRITE_BACK: u64 = 6;

/// MSRs every vCPU gets before its first entry. Without FAST_STRING an Intel
/// guest turns fast string operations off; MTRRs on with a write-back default
/// is the state firmware leaves. KVM already creates the other boot MSRs as
/// zero, with the TSC synchronized across vCPUs.
pub(crate) const BOOT_MSRS: [X86Msr; 2] = [
    X86Msr {
        index: MSR_MISC_ENABLE,
        value: MISC_ENABLE_KVM_RESET | MISC_ENABLE_FAST_STRING,
    },
    X86Msr {
        index: MSR_MTRR_DEF_TYPE,
        value: MTRR_ENABLE | MTRR_WRITE_BACK,
    },
];

/// Memory capabilities from the CPUID KVM supports for guests.
#[cfg(any(test, target_os = "linux"))]
#[derive(Debug)]
pub(crate) struct X86MemoryCaps {
    pub(crate) physical_end: u64,
    pub(crate) pdpe1gb: bool,
}

#[cfg(any(test, target_os = "linux"))]
impl X86MemoryCaps {
    pub(crate) fn from_cpuid(entries: &[X86CpuidEntry]) -> io::Result<Self> {
        let leaf = |leaf| {
            entries
                .iter()
                .find(|entry| entry.leaf == leaf && entry.subleaf == 0)
        };
        let unsupported = |message| io::Error::new(io::ErrorKind::Unsupported, message);
        let sizes = leaf(LEAF_AMD_ADDRESS_SIZES)
            .ok_or_else(|| unsupported("missing CPUID address sizes leaf 0x80000008"))?;
        let physical_bits = sizes.eax & 0xff;
        // EAX[15:8] is the virtual width; EAX[23:16] is an optional GPA limit.
        let guest_bits = (sizes.eax >> 16) & 0xff;
        if !(32..=52).contains(&physical_bits) {
            return Err(unsupported(
                "CPUID physical address width must be in 32..=52",
            ));
        }
        if guest_bits != 0 && !(32..=52).contains(&guest_bits) {
            return Err(unsupported(
                "CPUID guest physical address width must be in 32..=52",
            ));
        }
        let bits = if guest_bits == 0 {
            physical_bits
        } else {
            physical_bits.min(guest_bits)
        };
        // Extended features leaf EDX[26]: 1 GiB pages in long mode.
        let pdpe1gb = leaf(0x8000_0001).is_some_and(|entry| entry.edx & (1 << 26) != 0);
        Ok(Self {
            physical_end: 1u64 << bits,
            pdpe1gb,
        })
    }

    /// Checks backed GPAs and the requested boot leaf before allocating RAM.
    pub(crate) fn check_boot_leaf(
        &self,
        memory_mib: u32,
        ranges: &[(GuestAddress, usize)],
        requested_leaf: PageSize,
    ) -> Result<CheckedBootLeaf> {
        let mut limits = [
            (self.physical_end, "KVM GPA"),
            (IDENTITY_END, "four-level identity map"),
        ];
        // Report the tighter limit, keeping KVM first if the limits are equal.
        limits.sort_by_key(|&(end, _)| end);
        for (end, name) in limits {
            check_ram_end(memory_mib, ranges, end, name)?;
        }
        requested_leaf
            .checked(self.pdpe1gb)
            .map_err(Error::HostMemoryCapability)
    }
}

/// Checks the boot layout for tests that supply their own CPUID or page size.
#[cfg(test)]
pub(crate) fn preflight_x86(
    memory_mib: u32,
    entries: &[X86CpuidEntry],
    requested_leaf: PageSize,
) -> Result<CheckedBootLeaf> {
    let caps = X86MemoryCaps::from_cpuid(entries).map_err(Error::HostMemoryCapability)?;
    caps.check_boot_leaf(memory_mib, &ram_ranges(memory_mib), requested_leaf)
}

use crate::lifecycle::Nesting;

#[cfg(any(test, target_os = "linux"))]
pub(crate) fn check_nested_virtualization_with(
    entries: &[X86CpuidEntry],
    read_param: impl FnOnce(&str) -> io::Result<String>,
) -> io::Result<Nesting> {
    let nesting = supported_nesting(entries)?;
    let module = if nesting == Nesting::Svm {
        "kvm_amd"
    } else {
        "kvm_intel"
    };
    let path = format!("/sys/module/{module}/parameters/nested");
    let value = read_param(&path)
        .map_err(|e| io::Error::new(io::ErrorKind::Unsupported, format!("{path}: {e}")))?;
    if !matches!(value.trim(), "Y" | "1") {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "KVM nesting is disabled",
        ));
    }
    Ok(nesting)
}

#[cfg(target_os = "linux")]
pub(crate) fn check_nested_virtualization(entries: &[X86CpuidEntry]) -> io::Result<Nesting> {
    check_nested_virtualization_with(entries, |path| std::fs::read_to_string(path))
}

#[cfg(any(test, target_os = "linux"))]
fn supported_nesting(entries: &[X86CpuidEntry]) -> io::Result<Nesting> {
    let unsupported = || {
        io::Error::new(
            io::ErrorKind::Unsupported,
            "KVM lacks consistent guest VMX/SVM capabilities",
        )
    };
    let unique = |leaf| {
        let mut found = entries.iter().filter(|e| e.leaf == leaf);
        let e = found.next().ok_or_else(unsupported)?;
        if e.subleaf != 0 || found.next().is_some() {
            return Err(unsupported());
        }
        Ok(e)
    };
    let vendor = unique(LEAF_VENDOR)?;
    let name = [vendor.ebx, vendor.edx, vendor.ecx].map(u32::to_le_bytes);
    match name.as_flattened() {
        b"GenuineIntel" if unique(LEAF_FEATURES)?.ecx & VMX != 0 => Ok(Nesting::Vmx),
        b"AuthenticAMD"
            if unique(LEAF_EXT_FEATURES)?.ecx & SVM != 0 && unique(LEAF_SVM)?.ebx > 1 =>
        {
            Ok(Nesting::Svm)
        }
        _ => Err(unsupported()),
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn kvm_cpuid_nesting(
    entries: &[boxlite_hypervisor::kvm_cpuid_entry2],
) -> io::Result<Nesting> {
    let has_vmx = entries
        .iter()
        .any(|e| e.function == LEAF_FEATURES && e.ecx & VMX != 0);
    let has_svm = entries
        .iter()
        .any(|e| e.function == LEAF_EXT_FEATURES && e.ecx & SVM != 0);
    match (has_vmx, has_svm) {
        (true, true) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "vCPU CPUID advertises both VMX and SVM",
        )),
        (true, false) => Ok(Nesting::Vmx),
        (false, true) => Ok(Nesting::Svm),
        (false, false) => Ok(Nesting::Disabled),
    }
}

#[cfg(any(test, target_os = "linux"))]
fn cpuid_leaf_subleaf(
    entries: &[X86CpuidEntry],
    leaf: u32,
    subleaf: u32,
) -> io::Result<Option<&X86CpuidEntry>> {
    let mut matches = entries.iter().filter(|entry| {
        if subleaf == 0 {
            entry.leaf == leaf && (!entry.subleaf_required || entry.subleaf == 0)
        } else {
            entry.leaf == leaf && entry.subleaf_required && entry.subleaf == subleaf
        }
    });
    let Some(first) = matches.next() else {
        return Ok(None);
    };
    if matches.any(|other| {
        other.eax != first.eax
            || other.ebx != first.ebx
            || other.ecx != first.ecx
            || other.edx != first.edx
    }) {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!("host CPUID has conflicting entries for leaf {leaf:#x} subleaf {subleaf}"),
        ));
    }
    Ok(Some(first))
}

#[cfg(any(test, target_os = "linux"))]
fn vendor_bytes(entry: &X86CpuidEntry) -> [u8; 12] {
    let mut name = [0u8; 12];
    name[0..4].copy_from_slice(&entry.ebx.to_le_bytes());
    name[4..8].copy_from_slice(&entry.edx.to_le_bytes());
    name[8..12].copy_from_slice(&entry.ecx.to_le_bytes());
    name
}

#[cfg(any(test, target_os = "linux"))]
fn check_register_subset(
    vcpu_id: u8,
    leaf: u32,
    subleaf: u32,
    register: &str,
    snapshot_bits: u32,
    host_bits: u32,
) -> io::Result<()> {
    let missing = snapshot_bits & !host_bits;
    if missing != 0 {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!(
                "vCPU {vcpu_id} snapshot requires unsupported CPUID features in leaf {leaf:#x} subleaf {subleaf} {register}: missing {missing:#x} (snapshot {snapshot_bits:#x}, host {host_bits:#x})"
            ),
        ));
    }
    Ok(())
}

/// Validates a snapshot vCPU's CPUID vendor, feature bits, and XSAVE size
/// against the host's `KVM_GET_SUPPORTED_CPUID` table before RAM is loaded.
#[cfg(any(test, target_os = "linux"))]
pub(crate) fn check_snapshot_vcpu_compat(
    vcpu_id: u8,
    cpuid: &[X86CpuidEntry],
    xsave_words: usize,
    host_supported: &[X86CpuidEntry],
) -> io::Result<()> {
    let host_vendor = cpuid_leaf_subleaf(host_supported, LEAF_VENDOR, 0)?.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::Unsupported,
            "host CPUID missing vendor leaf 0x0",
        )
    })?;
    let host_vendor = vendor_bytes(host_vendor);

    let mut snap_vendors = cpuid
        .iter()
        .filter(|entry| {
            entry.leaf == LEAF_VENDOR && (!entry.subleaf_required || entry.subleaf == 0)
        })
        .peekable();
    if snap_vendors.peek().is_none() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("vCPU {vcpu_id} snapshot missing CPUID vendor leaf 0x0"),
        ));
    }
    for snap_vendor in snap_vendors {
        let snap_vendor = vendor_bytes(snap_vendor);
        if snap_vendor != host_vendor {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!(
                    "vCPU {vcpu_id} snapshot CPU vendor {:?} does not match host {:?}",
                    String::from_utf8_lossy(&snap_vendor),
                    String::from_utf8_lossy(&host_vendor),
                ),
            ));
        }
    }

    let host_leaf_1 = cpuid_leaf_subleaf(host_supported, LEAF_FEATURES, 0)?;
    let host_leaf_7 = cpuid_leaf_subleaf(host_supported, LEAF_STRUCTURED_FEATURES, 0)?;
    let host_leaf_7_1 = cpuid_leaf_subleaf(host_supported, LEAF_STRUCTURED_FEATURES, 1)?;
    let host_leaf_7_2 = cpuid_leaf_subleaf(host_supported, LEAF_STRUCTURED_FEATURES, 2)?;
    let host_leaf_ext = cpuid_leaf_subleaf(host_supported, LEAF_EXT_FEATURES, 0)?;
    let host_leaf_svm = cpuid_leaf_subleaf(host_supported, LEAF_SVM, 0)?;
    let host_leaf_amd_ext2 = cpuid_leaf_subleaf(host_supported, LEAF_AMD_EXT_FEATURES_2, 0)?;
    let host_leaf_xsave = cpuid_leaf_subleaf(host_supported, LEAF_XSAVE, 0)?;
    let host_leaf_xsave_1 = cpuid_leaf_subleaf(host_supported, LEAF_XSAVE, 1)?;

    for entry in cpuid {
        if !entry.subleaf_required || entry.subleaf == 0 {
            match entry.leaf {
                LEAF_FEATURES => {
                    // Ignore bits the VMM synthesizes per VM/vCPU count or KVM mirrors from guest CR4.
                    let snap_ecx = entry.ecx & !(HYPERVISOR | TSC_DEADLINE | OSXSAVE);
                    let snap_edx = entry.edx & !HTT;
                    let (host_ecx, host_edx) = host_leaf_1.map_or((0, 0), |h| (h.ecx, h.edx));
                    check_register_subset(vcpu_id, LEAF_FEATURES, 0, "ECX", snap_ecx, host_ecx)?;
                    check_register_subset(vcpu_id, LEAF_FEATURES, 0, "EDX", snap_edx, host_edx)?;
                }
                LEAF_STRUCTURED_FEATURES => {
                    let (host_ebx, host_ecx, host_edx) =
                        host_leaf_7.map_or((0, 0, 0), |h| (h.ebx, h.ecx, h.edx));
                    let snap_ecx = entry.ecx & !OSPKE;
                    check_register_subset(
                        vcpu_id,
                        LEAF_STRUCTURED_FEATURES,
                        0,
                        "EBX",
                        entry.ebx,
                        host_ebx,
                    )?;
                    check_register_subset(
                        vcpu_id,
                        LEAF_STRUCTURED_FEATURES,
                        0,
                        "ECX",
                        snap_ecx,
                        host_ecx,
                    )?;
                    check_register_subset(
                        vcpu_id,
                        LEAF_STRUCTURED_FEATURES,
                        0,
                        "EDX",
                        entry.edx,
                        host_edx,
                    )?;
                }
                LEAF_EXT_FEATURES => {
                    let (host_ecx, host_edx) = host_leaf_ext.map_or((0, 0), |h| (h.ecx, h.edx));
                    check_register_subset(
                        vcpu_id,
                        LEAF_EXT_FEATURES,
                        0,
                        "ECX",
                        entry.ecx,
                        host_ecx,
                    )?;
                    check_register_subset(
                        vcpu_id,
                        LEAF_EXT_FEATURES,
                        0,
                        "EDX",
                        entry.edx,
                        host_edx,
                    )?;
                }
                LEAF_SVM => {
                    let (host_ebx, host_edx) = host_leaf_svm.map_or((0, 0), |h| (h.ebx, h.edx));
                    check_register_subset(vcpu_id, LEAF_SVM, 0, "EDX", entry.edx, host_edx)?;
                    if entry.ebx > host_ebx {
                        return Err(io::Error::new(
                            io::ErrorKind::Unsupported,
                            format!(
                                "vCPU {vcpu_id} snapshot requires more SVM ASIDs than host supports in leaf {LEAF_SVM:#x} subleaf 0 EBX: snapshot {}, host {host_ebx}",
                                entry.ebx
                            ),
                        ));
                    }
                }
                LEAF_AMD_EXT_FEATURES_2 => {
                    let host_eax = host_leaf_amd_ext2.map_or(0, |h| h.eax);
                    check_register_subset(
                        vcpu_id,
                        LEAF_AMD_EXT_FEATURES_2,
                        0,
                        "EAX",
                        entry.eax,
                        host_eax,
                    )?;
                }
                LEAF_XSAVE => {
                    let (host_eax, host_edx) = host_leaf_xsave.map_or((0, 0), |h| (h.eax, h.edx));
                    check_register_subset(vcpu_id, LEAF_XSAVE, 0, "EAX", entry.eax, host_eax)?;
                    check_register_subset(vcpu_id, LEAF_XSAVE, 0, "EDX", entry.edx, host_edx)?;
                }
                _ => {}
            }
        } else {
            match (entry.leaf, entry.subleaf) {
                (LEAF_STRUCTURED_FEATURES, 1) => {
                    let (host_eax, host_ebx, host_ecx, host_edx) =
                        host_leaf_7_1.map_or((0, 0, 0, 0), |h| (h.eax, h.ebx, h.ecx, h.edx));
                    check_register_subset(
                        vcpu_id,
                        LEAF_STRUCTURED_FEATURES,
                        1,
                        "EAX",
                        entry.eax,
                        host_eax,
                    )?;
                    check_register_subset(
                        vcpu_id,
                        LEAF_STRUCTURED_FEATURES,
                        1,
                        "EBX",
                        entry.ebx,
                        host_ebx,
                    )?;
                    check_register_subset(
                        vcpu_id,
                        LEAF_STRUCTURED_FEATURES,
                        1,
                        "ECX",
                        entry.ecx,
                        host_ecx,
                    )?;
                    check_register_subset(
                        vcpu_id,
                        LEAF_STRUCTURED_FEATURES,
                        1,
                        "EDX",
                        entry.edx,
                        host_edx,
                    )?;
                }
                (LEAF_STRUCTURED_FEATURES, 2) => {
                    let host_edx = host_leaf_7_2.map_or(0, |h| h.edx);
                    check_register_subset(
                        vcpu_id,
                        LEAF_STRUCTURED_FEATURES,
                        2,
                        "EDX",
                        entry.edx,
                        host_edx,
                    )?;
                }
                (LEAF_XSAVE, 1) => {
                    // Skip EBX: it reports the dynamic size of enabled XSAVE areas.
                    let (host_eax, host_ecx, host_edx) =
                        host_leaf_xsave_1.map_or((0, 0, 0), |h| (h.eax, h.ecx, h.edx));
                    check_register_subset(vcpu_id, LEAF_XSAVE, 1, "EAX", entry.eax, host_eax)?;
                    check_register_subset(vcpu_id, LEAF_XSAVE, 1, "ECX", entry.ecx, host_ecx)?;
                    check_register_subset(vcpu_id, LEAF_XSAVE, 1, "EDX", entry.edx, host_edx)?;
                }
                (LEAF_FEATURES | LEAF_EXT_FEATURES | LEAF_SVM | LEAF_AMD_EXT_FEATURES_2, _) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!(
                            "vCPU {vcpu_id} snapshot has unexpected non-zero subleaf {} for CPUID leaf {:#x}",
                            entry.subleaf, entry.leaf
                        ),
                    ));
                }
                _ => {}
            }
        }
    }

    let xsave_bytes = u64::try_from(xsave_words)
        .ok()
        .and_then(|words| words.checked_mul(size_of::<u32>() as u64))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("vCPU {vcpu_id} snapshot XSAVE byte length overflows"),
            )
        })?;
    if xsave_bytes < LEGACY_XSAVE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "vCPU {vcpu_id} snapshot XSAVE size {xsave_bytes} bytes is smaller than legacy KVM minimum {LEGACY_XSAVE_BYTES} bytes"
            ),
        ));
    }
    let host_max_xsave_bytes = host_leaf_xsave.map_or(LEGACY_XSAVE_BYTES, |h| {
        LEGACY_XSAVE_BYTES.max(u64::from(h.ecx))
    });
    if xsave_bytes > host_max_xsave_bytes {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!(
                "vCPU {vcpu_id} snapshot XSAVE size {xsave_bytes} bytes exceeds host maximum {host_max_xsave_bytes} bytes"
            ),
        ));
    }

    Ok(())
}

#[cfg(target_os = "linux")]
pub(crate) fn cpuid_entry_from_kvm(entry: &boxlite_hypervisor::kvm_cpuid_entry2) -> X86CpuidEntry {
    X86CpuidEntry {
        leaf: entry.function,
        subleaf: entry.index,
        subleaf_required: entry.flags & KVM_CPUID_FLAG_SIGNIFCANT_INDEX != 0,
        eax: entry.eax,
        ebx: entry.ebx,
        ecx: entry.ecx,
        edx: entry.edx,
    }
}

/// Validates every snapshot vCPU against the host's supported CPUID before RAM is loaded.
#[cfg(target_os = "linux")]
pub(crate) fn check_snapshot_cpu_compat(
    vcpus: &[crate::snapshot::state::VcpuRecord],
    host_supported: &[X86CpuidEntry],
) -> io::Result<()> {
    for vcpu in vcpus {
        let cpuid: Vec<X86CpuidEntry> = vcpu.state.cpuid.iter().map(cpuid_entry_from_kvm).collect();
        check_snapshot_vcpu_compat(vcpu.id, &cpuid, vcpu.state.xsave.len(), host_supported)?;
    }
    Ok(())
}

/// The CPUID of vCPU `index` of `count`: `supported` with APIC ID `index`, one
/// package of `count` single-thread cores, a 64-byte CLFLUSH line, and the
/// hypervisor and TSC-deadline bits.
///
/// The VMM masks SHSTK unless `shstk_snapshot` is true, meaning KVM can read
/// and write the shadow stack pointer (SSP) so snapshots preserve SHSTK state.
pub(crate) fn vcpu_cpuid(
    supported: &[X86CpuidEntry],
    index: u8,
    count: u8,
    nesting: Nesting,
    shstk_snapshot: bool,
) -> Vec<X86CpuidEntry> {
    debug_assert!(index < count && count <= MAX_VCPUS);
    let apic_id = u32::from(index);
    let amd = is_amd(supported);
    let lists_v2_topology = supported.iter().any(|entry| entry.leaf == LEAF_TOPOLOGY_V2);
    let mut cpuid: Vec<X86CpuidEntry> = supported
        .iter()
        .filter(|entry| !matches!(entry.leaf, LEAF_TOPOLOGY | LEAF_TOPOLOGY_V2))
        .copied()
        .collect();
    for entry in &mut cpuid {
        match entry.leaf {
            LEAF_FEATURES => {
                // Keep the brand index in EBX[7:0].
                let logical = u32::from(count.next_power_of_two());
                entry.ebx =
                    (entry.ebx & 0xff) | (CLFLUSH_LINE << 8) | (logical << 16) | (apic_id << 24);
                entry.ecx |= HYPERVISOR | TSC_DEADLINE;
                if nesting != Nesting::Vmx {
                    entry.ecx &= !VMX;
                }
                entry.edx = if count > 1 {
                    entry.edx | HTT
                } else {
                    entry.edx & !HTT
                };
            }
            LEAF_SVM if nesting != Nesting::Svm => {
                (entry.eax, entry.ebx, entry.ecx, entry.edx) = (0, 0, 0, 0);
            }
            LEAF_EXT_FEATURES if nesting != Nesting::Svm => entry.ecx &= !SVM,
            LEAF_STRUCTURED_FEATURES
                if !shstk_snapshot && (!entry.subleaf_required || entry.subleaf == 0) =>
            {
                entry.ecx &= !SHSTK;
            }
            // ApicIdSize in ECX[15:12] and the core count minus one in ECX[7:0].
            LEAF_AMD_ADDRESS_SIZES if amd => {
                entry.ecx = (entry.ecx & !0xf0ff) | (CORE_SHIFT << 12) | (u32::from(count) - 1);
            }
            // Extended APIC ID, core ID and node 0 of one node.
            LEAF_AMD_TOPOLOGY if amd => {
                (entry.eax, entry.ebx, entry.ecx, entry.edx) = (apic_id, apic_id, 0, 0);
            }
            _ => {}
        }
    }
    cpuid.extend(topology(LEAF_TOPOLOGY, apic_id, count));
    if lists_v2_topology {
        cpuid.extend(topology(LEAF_TOPOLOGY_V2, apic_id, count));
    }
    cpuid
}

/// An SMT level with one thread per core, then a core level with `count`
/// cores. Without the core level, Linux would take the SMT shift as the
/// package shift and give every vCPU its own package.
fn topology(leaf: u32, apic_id: u32, count: u8) -> [X86CpuidEntry; 2] {
    let level = |subleaf: u32, shift: u32, processors: u32, kind: u32| X86CpuidEntry {
        leaf,
        subleaf,
        subleaf_required: true,
        eax: shift,
        ebx: processors,
        ecx: (kind << 8) | subleaf,
        edx: apic_id,
    };
    [
        level(0, 0, 1, LEVEL_SMT),
        level(1, CORE_SHIFT, u32::from(count), LEVEL_CORE),
    ]
}

/// AMD and Hygon CPUs, whose topology Linux reads from leaves 0x8000_0008 and
/// 0x8000_001E.
fn is_amd(supported: &[X86CpuidEntry]) -> bool {
    supported
        .iter()
        .find(|entry| entry.leaf == LEAF_VENDOR)
        .is_some_and(|vendor| {
            let name = [vendor.ebx, vendor.edx, vendor.ecx].map(u32::to_le_bytes);
            matches!(name.as_flattened(), b"AuthenticAMD" | b"HygonGenuine")
        })
}

// Unit tests live under `tests/`, like the crate's other test modules.
#[cfg(test)]
#[path = "../tests/cpu_features/mod.rs"]
mod tests;
