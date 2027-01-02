// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! Guest CPUID from synthetic supported tables that carry the gaps KVM leaves:
//! the host APIC ID and CPU count in leaf 1, a zeroed 0xB and 0x1F subleaf 0,
//! a zero 0x8000_001E and host core counts in 0x8000_0008.

use std::{error::Error as _, io};

use boxlite_hypervisor::X86CpuidEntry;

use super::{X86MemoryCaps, check_snapshot_vcpu_compat, preflight_x86, vcpu_cpuid};
use crate::{error::Error, x86_boot_layout::PageSize};

fn entry(leaf: u32, [eax, ebx, ecx, edx]: [u32; 4]) -> X86CpuidEntry {
    X86CpuidEntry {
        leaf,
        subleaf: 0,
        subleaf_required: matches!(leaf, 0xb | 0x1f),
        eax,
        ebx,
        ecx,
        edx,
    }
}

fn vendor(name: &[u8; 12]) -> X86CpuidEntry {
    let word = |at: usize| u32::from_le_bytes(name[at..at + 4].try_into().unwrap());
    entry(0, [0x20, word(0), word(8), word(4)])
}

/// Host APIC ID 0x2a, 128 logical CPUs, a 128-byte CLFLUSH line, brand index
/// 5, no hypervisor bit.
const HOST_LEAF_1: [u32; 4] = [0x000a_06a4, 0x2a80_1005, 0x76da_3203, 0x078b_fbff];

fn intel() -> Vec<X86CpuidEntry> {
    vec![
        vendor(b"GenuineIntel"),
        entry(1, HOST_LEAF_1),
        entry(7, [0, 0x1234, 0, 0]),
        entry(0xb, [0, 0, 0, 0x2a]),
        entry(0x1f, [0, 0, 0, 0x2a]),
        entry(0x4000_0001, [0x0100_7afb, 0, 0, 0]),
        entry(0x8000_0008, [0x3030, 0, 0x707f, 0]),
    ]
}

fn amd() -> Vec<X86CpuidEntry> {
    vec![
        vendor(b"AuthenticAMD"),
        entry(1, HOST_LEAF_1),
        entry(0xb, [0, 0, 0, 0x2a]),
        entry(0x8000_0001, [0, 0, 1 << 22, 0]),
        entry(0x8000_0008, [0x3030, 0, 0x1_707f, 0]),
        entry(0x8000_001e, [0, 0, 0, 0]),
    ]
}

fn subleaves(cpuid: &[X86CpuidEntry], leaf: u32) -> Vec<X86CpuidEntry> {
    let mut entries: Vec<_> = cpuid
        .iter()
        .filter(|entry| entry.leaf == leaf)
        .copied()
        .collect();
    entries.sort_by_key(|entry| entry.subleaf);
    entries
}

/// SMT level (shift 0, one thread), then core level (shift 6, `count` cores).
fn topology(leaf: u32, apic_id: u32, count: u32) -> Vec<X86CpuidEntry> {
    [(0, 0, 1, 0x100), (1, 6, count, 0x201)]
        .map(|(subleaf, eax, ebx, ecx)| X86CpuidEntry {
            leaf,
            subleaf,
            subleaf_required: true,
            eax,
            ebx,
            ecx,
            edx: apic_id,
        })
        .to_vec()
}

#[test]
fn places_each_vcpu_by_apic_id_in_one_package_of_cores() {
    let supported = intel();
    let cpuid = vcpu_cpuid(&supported, 3, 5, Default::default(), false);

    let [leaf_1] = subleaves(&cpuid, 1)[..] else {
        panic!("one leaf 1")
    };
    // APIC ID 3, five CPUs rounded up to 8, a 64-byte CLFLUSH line, brand
    // index kept.
    assert_eq!(leaf_1.ebx, 0x0308_0805);
    assert_eq!(leaf_1.ecx, HOST_LEAF_1[2] | (1 << 31) | (1 << 24));
    assert_eq!(leaf_1.edx, HOST_LEAF_1[3] | (1 << 28));
    assert_eq!(subleaves(&cpuid, 0xb), topology(0xb, 3, 5));
    assert_eq!(subleaves(&cpuid, 0x1f), topology(0x1f, 3, 5));
    let others = |table: &[X86CpuidEntry]| -> Vec<X86CpuidEntry> {
        let mut kept: Vec<_> = table
            .iter()
            .filter(|entry| !matches!(entry.leaf, 1 | 0xb | 0x1f))
            .copied()
            .collect();
        kept.sort_by_key(|entry| entry.leaf);
        kept
    };
    // Including 0x8000_0008, which only AMD uses for topology.
    assert_eq!(others(&cpuid), others(&supported));
}

#[test]
fn shadow_stack_is_kept_only_when_snapshots_support_it_on_leaf_7_subleaf_0() {
    let indexed_subleaf_1 = X86CpuidEntry {
        subleaf: 1,
        subleaf_required: true,
        ..entry(7, [0x11, 0x22, 0x180, 0x44])
    };
    for shstk_snapshot in [false, true] {
        for (subleaf_required, subleaf) in [(true, 0), (false, 1)] {
            let subleaf_0 = X86CpuidEntry {
                subleaf,
                subleaf_required,
                ..entry(7, [0x11, 0x22, 0x1c0, 0x44])
            };
            let cpuid = vcpu_cpuid(
                &[subleaf_0, indexed_subleaf_1],
                0,
                1,
                Default::default(),
                shstk_snapshot,
            );
            let ecx = if shstk_snapshot { 0x1c0 } else { 0x140 };
            assert_eq!(
                subleaves(&cpuid, 7),
                [X86CpuidEntry { ecx, ..subleaf_0 }, indexed_subleaf_1]
            );
        }
    }
}

#[test]
fn amd_reports_the_apic_id_in_its_extended_topology_leaves() {
    let mut supported = amd();
    let features = supported
        .iter_mut()
        .find(|entry| entry.leaf == 0x8000_0001)
        .unwrap();
    features.edx |= 1 << 26;
    let cpuid = vcpu_cpuid(&supported, 3, 5, Default::default(), false);

    let [sizes] = subleaves(&cpuid, 0x8000_0008)[..] else {
        panic!("one 0x8000_0008")
    };
    // ApicIdSize 6 and four more cores; PerfTscSize in bit 16 kept.
    assert_eq!(sizes.ecx, 0x1_6004);
    assert_eq!(
        sizes.eax, 0x3030,
        "keep address sizes when setting AMD topology"
    );
    assert_eq!(
        subleaves(&cpuid, 0x8000_0001),
        subleaves(&supported, 0x8000_0001)
    );
    let [extended] = subleaves(&cpuid, 0x8000_001e)[..] else {
        panic!("one 0x8000_001e")
    };
    assert_eq!(
        (extended.eax, extended.ebx, extended.ecx, extended.edx),
        (3, 3, 0, 0)
    );
    assert_eq!(subleaves(&cpuid, 0xb), topology(0xb, 3, 5));
    assert!(subleaves(&cpuid, 0x1f).is_empty(), "0x1F is not listed");
}

#[test]
fn a_single_vcpu_is_one_core_without_htt() {
    let mut supported = intel();
    supported[1].edx |= 1 << 28;

    let cpuid = vcpu_cpuid(&supported, 0, 1, Default::default(), false);

    let [leaf_1] = subleaves(&cpuid, 1)[..] else {
        panic!("one leaf 1")
    };
    assert_eq!(leaf_1.ebx, 0x0001_0805);
    assert_eq!(leaf_1.edx & (1 << 28), 0);
    assert_eq!(subleaves(&cpuid, 0xb), topology(0xb, 0, 1));
}

fn address_sizes(physical: u32, virtual_bits: u32, guest: u32) -> X86CpuidEntry {
    entry(
        0x8000_0008,
        [physical | (virtual_bits << 8) | (guest << 16), 0, 0, 0],
    )
}

#[test]
fn decodes_kvm_address_widths() {
    for (physical_bits, guest_bits) in [(48, 36), (36, 0), (36, 48)] {
        let entries = [
            X86CpuidEntry {
                subleaf: 1,
                ..address_sizes(32, 48, 32)
            },
            entry(0x8000_0009, [52, 0, 0, 0]),
            address_sizes(physical_bits, 57, guest_bits),
            entry(1, [31, 0, 0, 0]),
        ];
        let caps = X86MemoryCaps::from_cpuid(&entries).unwrap();
        assert_eq!(caps.physical_end, 1 << 36);
        assert!(!caps.pdpe1gb);
        assert!(preflight_x86(64512, &entries, PageSize::Mib).is_ok());
        let error = preflight_x86(64513, &entries, PageSize::Mib).unwrap_err();
        assert!(matches!(
            error,
            Error::GuestMemoryAddressLimit {
                memory_mib: 64513,
                end: 0x10_0010_0000,
                limit_end: 0x10_0000_0000,
                limit: "KVM GPA",
            }
        ));
        assert_eq!(
            error.to_string(),
            "guest RAM request of 64513 MiB ends at GPA 0x1000100000, beyond KVM GPA exclusive limit 0x1000000000"
        );
    }
}

fn assert_unsupported(error: Error, reason: &str) {
    assert!(matches!(error, Error::HostMemoryCapability(_)), "{error:?}");
    let cause = error.source().unwrap().downcast_ref::<io::Error>().unwrap();
    assert_eq!(cause.kind(), io::ErrorKind::Unsupported);
    assert_eq!(cause.to_string(), reason);
    assert_eq!(
        error.to_string(),
        format!("guest memory capability check failed: {reason}")
    );
}

#[test]
fn rejects_missing_or_invalid_width() {
    let missing = "missing CPUID address sizes leaf 0x80000008";
    let bad_physical = "CPUID physical address width must be in 32..=52";
    let bad_guest = "CPUID guest physical address width must be in 32..=52";
    for (entries, reason) in [
        (vec![entry(0x8000_0001, [0; 4])], missing),
        (
            vec![X86CpuidEntry {
                subleaf: 1,
                ..address_sizes(48, 57, 36)
            }],
            missing,
        ),
        (vec![address_sizes(0, 57, 36)], bad_physical),
        (vec![address_sizes(31, 57, 0)], bad_physical),
        (vec![address_sizes(53, 57, 36)], bad_physical),
        (vec![address_sizes(48, 57, 31)], bad_guest),
        (vec![address_sizes(48, 57, 53)], bad_guest),
    ] {
        assert_unsupported(
            preflight_x86(1, &entries, PageSize::Mib).unwrap_err(),
            reason,
        );
    }
}

#[test]
fn gib_request_requires_extended_edx_bit_26() {
    let sizes = address_sizes(48, 57, 0);
    let gib_edx = entry(0x8000_0001, [0, 0, 0, 1 << 26]);
    for unsupported in [
        vec![sizes],
        vec![entry(1, [0, 0, 0, 1 << 26]), sizes],
        vec![
            X86CpuidEntry {
                subleaf: 1,
                ..gib_edx
            },
            sizes,
        ],
        vec![entry(0x8000_0001, [0, 0, 1 << 26, 0]), sizes],
        vec![entry(0x8000_0001, [0, 0, 0, 1 << 25 | 1 << 27]), sizes],
    ] {
        assert_unsupported(
            preflight_x86(1, &unsupported, PageSize::Gib).unwrap_err(),
            "1 GiB boot pages require CPUID pdpe1gb",
        );
        for leaf in [PageSize::Mib, PageSize::Kib] {
            assert_eq!(
                preflight_x86(1, &unsupported, leaf).unwrap().page_size(),
                leaf
            );
        }
    }
    assert_eq!(
        preflight_x86(1, &[gib_edx, sizes], PageSize::Gib)
            .unwrap()
            .page_size(),
        PageSize::Gib
    );
}

#[test]
fn preflight_checks_identity_end_before_allocation() {
    let entries = [address_sizes(52, 57, 0)];
    assert!(preflight_x86(134216704, &entries, PageSize::Mib).is_ok());
    for (entries, expected) in [
        (entries, "four-level identity map"),
        ([address_sizes(47, 57, 0)], "KVM GPA"),
    ] {
        let error = preflight_x86(134216705, &entries, PageSize::Mib).unwrap_err();
        assert!(
            matches!(error, Error::GuestMemoryAddressLimit {
            memory_mib: 134216705, end: 0x8000_0010_0000, limit_end: 0x8000_0000_0000, limit,
        } if limit == expected),
            "{error:?}"
        );
    }
}

#[test]
fn nested_virtualization_masks_features_by_default() {
    for mut host in [intel(), amd()] {
        host[1].ecx |= 32;
        host.extend([
            entry(0x8000_0001, [0, 0, 4, 0]),
            entry(0x8000_000a, [1, 8, 0, 1]),
            host[1],
        ]);
        for id in 0..2 {
            for e in vcpu_cpuid(&host, id, 2, Default::default(), false) {
                match e.leaf {
                    1 => assert_eq!(e.ecx & 32, 0),
                    0x8000_0001 => assert_eq!(e.ecx & 4, 0),
                    0x8000_000a => assert_eq!([e.eax, e.ebx, e.ecx, e.edx], [0; 4]),
                    _ => {}
                }
            }
        }
    }
}

#[test]
fn nested_virtualization_requires_vendor_features() {
    use super::{Nesting, supported_nesting};
    let mut i = intel();
    assert!(supported_nesting(&i).is_err());
    i[1].ecx |= 32;
    assert_eq!(supported_nesting(&i).unwrap(), Nesting::Vmx);
    i.push(entry(1, [0; 4]));
    assert!(supported_nesting(&i).is_err());
    let mut a = amd();
    a[3].ecx |= 4;
    assert!(supported_nesting(&a).is_err());
    a.push(entry(0x8000_000a, [1, 1, 0, 0]));
    assert!(supported_nesting(&a).is_err());
    a.last_mut().unwrap().ebx = 2;
    let policy = supported_nesting(&a).unwrap();
    assert_eq!(policy, Nesting::Svm);
    a[1].ecx |= 32;
    let cpu = vcpu_cpuid(&a, 1, 2, policy, false);
    assert_eq!(subleaves(&cpu, 1)[0].ecx & 32, 0);
    assert_eq!(subleaves(&cpu, 0x8000_0001)[0].ecx & 4, 4);
    assert_eq!(subleaves(&cpu, 0x8000_000a)[0].ebx, 2);
}

fn subleaf_entry(leaf: u32, subleaf: u32, [eax, ebx, ecx, edx]: [u32; 4]) -> X86CpuidEntry {
    X86CpuidEntry {
        leaf,
        subleaf,
        subleaf_required: true,
        eax,
        ebx,
        ecx,
        edx,
    }
}

fn host_compat_intel() -> Vec<X86CpuidEntry> {
    vec![
        vendor(b"GenuineIntel"),
        entry(1, [0x000a_06a4, 0, 0x76da_3203, 0x078b_fbff]),
        subleaf_entry(7, 0, [0, 0x0000_1234, 0x0000_0020, 0x0000_0008]),
        subleaf_entry(7, 1, [0, 0x0000_0000, 0x0000_0000, 0x0000_0000]),
        entry(0x8000_0001, [0, 0, 0x0000_0121, 0x2c10_0800]),
        subleaf_entry(0xd, 0, [0x0000_00e7, 0x0000_0a88, 0x0000_1200, 0x0000_0000]),
        subleaf_entry(0xd, 1, [0x0000_000f, 0x0000_0a80, 0x0000_0000, 0x0000_0000]),
    ]
}

fn host_compat_amd() -> Vec<X86CpuidEntry> {
    vec![
        vendor(b"AuthenticAMD"),
        entry(1, [0x00a1_0f11, 0, 0x7efa_3203, 0x178b_fbff]),
        subleaf_entry(7, 0, [0, 0x219c_97a9, 0x0040_0004, 0x0000_0000]),
        entry(0x8000_0001, [0, 0, 0x0040_0005, 0x2fd3_fbff]),
        subleaf_entry(0xd, 0, [0x0000_0007, 0x0000_0340, 0x0000_0340, 0x0000_0000]),
    ]
}

#[test]
fn snapshot_cpu_compat_accepts_matching_intel_and_amd_with_synthesized_bits_and_subleaves() {
    for (host, xsave_words) in [(host_compat_intel(), 1152), (host_compat_amd(), 1024)] {
        let mut snap = vcpu_cpuid(&host, 1, 2, Default::default(), false);
        // Host leaf 1 does not advertise HYPERVISOR, TSC_DEADLINE, or HTT,
        // but vcpu_cpuid synthesizes them for multi-vCPU guests.
        let leaf_1 = snap.iter_mut().find(|e| e.leaf == 1).unwrap();
        leaf_1.ecx |= (1 << 31) | (1 << 24);
        leaf_1.edx |= 1 << 28;
        // All-zero non-zero subleaves and dynamic 0xD:1 EBX are accepted;
        // unvalidated subleaves must not be mistaken for subleaf 0.
        snap.push(subleaf_entry(7, 1, [0, 0, 0, 0]));
        snap.push(subleaf_entry(7, 3, [1 << 31, 1 << 31, 1 << 31, 1 << 31]));
        snap.push(subleaf_entry(0xd, 1, [0, 1 << 31, 0, 0]));

        check_snapshot_vcpu_compat(0, &snap, xsave_words, &host).unwrap();
    }
}

#[test]
fn snapshot_cpu_compat_rejects_vendor_mismatch_and_missing_vendor() {
    let intel_host = host_compat_intel();
    let amd_host = host_compat_amd();

    let err = check_snapshot_vcpu_compat(1, &amd_host, 1024, &intel_host).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::Unsupported);
    assert!(err.to_string().contains("vCPU 1"), "{err}");
    assert!(err.to_string().contains("AuthenticAMD"), "{err}");
    assert!(err.to_string().contains("GenuineIntel"), "{err}");

    let missing_snap = &intel_host[1..];
    let err = check_snapshot_vcpu_compat(0, missing_snap, 1024, &intel_host).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    assert!(err.to_string().contains("missing CPUID vendor"), "{err}");

    let missing_host = &intel_host[1..];
    let err = check_snapshot_vcpu_compat(0, &intel_host, 1024, missing_host).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::Unsupported);
    assert!(
        err.to_string().contains("host CPUID missing vendor"),
        "{err}"
    );
}

#[test]
fn snapshot_cpu_compat_rejects_missing_feature_bits_by_leaf_and_register() {
    let host = host_compat_intel();
    let cases = [
        (1, 0, [0, 0, 1 << 2, 0], "leaf 0x1", "ECX", "0x4"),
        (1, 0, [0, 0, 0, 1 << 30], "leaf 0x1", "EDX", "0x40000000"),
        (7, 0, [0, 1 << 16, 0, 0], "leaf 0x7", "EBX", "0x10000"),
        (7, 0, [0, 0, 1 << 7, 0], "leaf 0x7", "ECX", "0x80"),
        (7, 0, [0, 0, 0, 1 << 20], "leaf 0x7", "EDX", "0x100000"),
        (
            0x8000_0001,
            0,
            [0, 0, 1 << 6, 0],
            "leaf 0x80000001",
            "ECX",
            "0x40",
        ),
        (
            0x8000_0001,
            0,
            [0, 0, 0, 1 << 30],
            "leaf 0x80000001",
            "EDX",
            "0x40000000",
        ),
        (0xd, 0, [1 << 9, 0, 0, 0], "leaf 0xd", "EAX", "0x200"),
        (0xd, 0, [0, 0, 0, 1 << 3], "leaf 0xd", "EDX", "0x8"),
    ];

    for (leaf, subleaf, [eax, ebx, ecx, edx], leaf_str, reg_str, mask_str) in cases {
        let mut snap = host.clone();
        let target = snap
            .iter_mut()
            .find(|e| e.leaf == leaf && e.subleaf == subleaf)
            .unwrap();
        target.eax |= eax;
        target.ebx |= ebx;
        target.ecx |= ecx;
        target.edx |= edx;

        let err = check_snapshot_vcpu_compat(2, &snap, 1024, &host).unwrap_err();
        let msg = err.to_string();
        assert_eq!(err.kind(), io::ErrorKind::Unsupported, "{msg}");
        assert!(msg.contains("vCPU 2"), "{msg}");
        assert!(msg.contains(leaf_str), "{msg}");
        assert!(msg.contains(reg_str), "{msg}");
        assert!(msg.contains(mask_str), "{msg}");
    }

    // Duplicate subleaf 0 entry cannot bypass the check.
    let mut dup = host.clone();
    dup.push(subleaf_entry(7, 0, [0, 1 << 16, 0, 0]));
    let err = check_snapshot_vcpu_compat(0, &dup, 1024, &host).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::Unsupported);
    assert!(err.to_string().contains("0x10000"), "{err}");

    // Snapshot omitting leaf 0xD:0 is accepted; host omitting 0xD:0 rejects nonzero XCR0 bits.
    let snap_without_0xd: Vec<_> = host.iter().copied().filter(|e| e.leaf != 0xd).collect();
    let host_without_0xd = snap_without_0xd.clone();
    check_snapshot_vcpu_compat(0, &snap_without_0xd, 1024, &host_without_0xd).unwrap();
    let err = check_snapshot_vcpu_compat(0, &host, 1024, &host_without_0xd).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::Unsupported);
    assert!(err.to_string().contains("leaf 0xd"), "{err}");
    assert!(err.to_string().contains("EAX"), "{err}");
}

#[test]
fn snapshot_cpu_compat_checks_xsave_bounds() {
    let host_intel = host_compat_intel(); // 0xD:0 ECX = 0x1200 (4608 bytes = 1152 words)
    let host_amd = host_compat_amd(); // 0xD:0 ECX = 0x340 (832 bytes < 4096 -> floor 4096)
    let host_no_0xd: Vec<_> = host_intel
        .iter()
        .copied()
        .filter(|e| e.leaf != 0xd)
        .collect();
    let snap_no_0xd = host_no_0xd.clone();

    // Undersized (including empty) XSAVE is rejected.
    for words in [0, 1, 1023] {
        let err = check_snapshot_vcpu_compat(0, &host_intel, words, &host_intel).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains(&(words * 4).to_string()), "{err}");
        assert!(err.to_string().contains("4096"), "{err}");
    }

    // Intel max = 4608 bytes.
    check_snapshot_vcpu_compat(0, &host_intel, 1024, &host_intel).unwrap();
    check_snapshot_vcpu_compat(0, &host_intel, 1152, &host_intel).unwrap();
    let err = check_snapshot_vcpu_compat(0, &host_intel, 1153, &host_intel).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::Unsupported);
    assert!(err.to_string().contains("4612"), "{err}");
    assert!(err.to_string().contains("4608"), "{err}");

    // AMD ECX < 4096 still permits legacy 4096 bytes and rejects > 4096.
    check_snapshot_vcpu_compat(0, &host_amd, 1024, &host_amd).unwrap();
    let err = check_snapshot_vcpu_compat(0, &host_amd, 1025, &host_amd).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::Unsupported);
    assert!(err.to_string().contains("4100"), "{err}");
    assert!(err.to_string().contains("4096"), "{err}");

    // Missing host leaf 0xD:0 falls back to 4096 bytes.
    check_snapshot_vcpu_compat(0, &snap_no_0xd, 1024, &host_no_0xd).unwrap();
    let err = check_snapshot_vcpu_compat(0, &snap_no_0xd, 1025, &host_no_0xd).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::Unsupported);
    assert!(err.to_string().contains("4100"), "{err}");
    assert!(err.to_string().contains("4096"), "{err}");
}

#[test]
fn snapshot_cpu_compat_ignores_cr4_mirrored_bits_but_checks_backing_features() {
    const XSAVE: u32 = 1 << 26;
    const OSXSAVE: u32 = 1 << 27;
    const PKU: u32 = 1 << 3;
    const OSPKE: u32 = 1 << 4;

    let mut host = host_compat_intel();
    host.iter_mut().find(|e| e.leaf == 1).unwrap().ecx |= XSAVE;
    host.iter_mut()
        .find(|e| e.leaf == 7 && e.subleaf == 0)
        .unwrap()
        .ecx |= PKU;

    // KVM omits CR4-mirrored OSXSAVE and OSPKE from KVM_GET_SUPPORTED_CPUID.
    let mut snap = host.clone();
    snap.iter_mut().find(|e| e.leaf == 1).unwrap().ecx |= OSXSAVE;
    snap.iter_mut()
        .find(|e| e.leaf == 7 && e.subleaf == 0)
        .unwrap()
        .ecx |= OSPKE;
    check_snapshot_vcpu_compat(0, &snap, 1024, &host).unwrap();

    // Missing backing XSAVE bit (leaf 1 ECX bit 26) is still rejected.
    let mut host_no_xsave = host.clone();
    host_no_xsave.iter_mut().find(|e| e.leaf == 1).unwrap().ecx &= !XSAVE;
    let err = check_snapshot_vcpu_compat(0, &snap, 1024, &host_no_xsave).unwrap_err();
    let msg = err.to_string();
    assert_eq!(err.kind(), io::ErrorKind::Unsupported, "{msg}");
    assert!(msg.contains("leaf 0x1"), "{msg}");
    assert!(msg.contains("ECX"), "{msg}");
    assert!(msg.contains("0x4000000"), "{msg}");

    // Missing backing PKU bit (leaf 7:0 ECX bit 3) is still rejected.
    let mut host_no_pku = host;
    host_no_pku
        .iter_mut()
        .find(|e| e.leaf == 7 && e.subleaf == 0)
        .unwrap()
        .ecx &= !PKU;
    let err = check_snapshot_vcpu_compat(0, &snap, 1024, &host_no_pku).unwrap_err();
    let msg = err.to_string();
    assert_eq!(err.kind(), io::ErrorKind::Unsupported, "{msg}");
    assert!(msg.contains("leaf 0x7"), "{msg}");
    assert!(msg.contains("ECX"), "{msg}");
    assert!(msg.contains("0x8"), "{msg}");
}

#[test]
fn snapshot_cpu_compat_checks_nonzero_subleaves() {
    let mut host_with_all = host_compat_intel();
    host_with_all
        .iter_mut()
        .find(|e| e.leaf == 7 && e.subleaf == 1)
        .unwrap()
        .eax = 1 << 4; // AVX_VNNI
    host_with_all.push(subleaf_entry(7, 2, [0, 0, 0, 0x0000_0005]));
    host_with_all
        .iter_mut()
        .find(|e| e.leaf == 0xd && e.subleaf == 1)
        .unwrap()
        .ecx = 0x0000_0001;

    // Matching 0x7:1, 0x7:2, and 0xD:1 pass even when dynamic 0xD:1 EBX differs.
    let mut matching_snap = host_with_all.clone();
    matching_snap
        .iter_mut()
        .find(|e| e.leaf == 0xd && e.subleaf == 1)
        .unwrap()
        .ebx = 0x0000_0d00;
    check_snapshot_vcpu_compat(0, &matching_snap, 1024, &host_with_all).unwrap();

    // Host without 0x7:1 / 0x7:2 / 0xD:1 accepts all-zero feature registers
    // (and ignores dynamic 0xD:1 EBX).
    let host_without_subleaves: Vec<_> = host_with_all
        .iter()
        .copied()
        .filter(|e| {
            !matches!(
                (e.leaf, e.subleaf, e.subleaf_required),
                (7, 1, true) | (7, 2, true) | (0xd, 1, true)
            )
        })
        .collect();
    let mut zero_subleaf_snap = host_without_subleaves.clone();
    zero_subleaf_snap.push(subleaf_entry(7, 1, [0, 0, 0, 0]));
    zero_subleaf_snap.push(subleaf_entry(7, 2, [0, 0, 0, 0]));
    zero_subleaf_snap.push(subleaf_entry(0xd, 1, [0, 0x0000_0d00, 0, 0]));
    check_snapshot_vcpu_compat(0, &zero_subleaf_snap, 1024, &host_without_subleaves).unwrap();

    // Host has the subleaf, but snapshot requests unsupported feature bits.
    let present_cases = [
        (7, 1, [1 << 5, 0, 0, 0], "leaf 0x7 subleaf 1", "EAX", "0x20"),
        (7, 1, [0, 1 << 0, 0, 0], "leaf 0x7 subleaf 1", "EBX", "0x1"),
        (7, 1, [0, 0, 1 << 1, 0], "leaf 0x7 subleaf 1", "ECX", "0x2"),
        (7, 1, [0, 0, 0, 1 << 4], "leaf 0x7 subleaf 1", "EDX", "0x10"),
        (7, 2, [0, 0, 0, 1 << 3], "leaf 0x7 subleaf 2", "EDX", "0x8"),
        (
            0xd,
            1,
            [1 << 4, 0, 0, 0],
            "leaf 0xd subleaf 1",
            "EAX",
            "0x10",
        ),
        (
            0xd,
            1,
            [0, 0, 1 << 8, 0],
            "leaf 0xd subleaf 1",
            "ECX",
            "0x100",
        ),
        (
            0xd,
            1,
            [0, 0, 0, 1 << 3],
            "leaf 0xd subleaf 1",
            "EDX",
            "0x8",
        ),
    ];
    for (leaf, subleaf, bits, leaf_str, reg_str, mask_str) in present_cases {
        let host_entry = host_with_all
            .iter()
            .find(|e| e.leaf == leaf && e.subleaf_required && e.subleaf == subleaf)
            .unwrap();
        assert_eq!(bits[0] & host_entry.eax, 0);
        assert_eq!(bits[1] & host_entry.ebx, 0);
        assert_eq!(bits[2] & host_entry.ecx, 0);
        assert_eq!(bits[3] & host_entry.edx, 0);

        let mut snap = host_with_all.clone();
        let target = snap
            .iter_mut()
            .find(|e| e.leaf == leaf && e.subleaf_required && e.subleaf == subleaf)
            .unwrap();
        target.eax |= bits[0];
        target.ebx |= bits[1];
        target.ecx |= bits[2];
        target.edx |= bits[3];

        let err = check_snapshot_vcpu_compat(2, &snap, 1024, &host_with_all).unwrap_err();
        let msg = err.to_string();
        assert_eq!(err.kind(), io::ErrorKind::Unsupported, "{msg}");
        assert!(msg.contains("vCPU 2"), "{msg}");
        assert!(msg.contains(leaf_str), "{msg}");
        assert!(msg.contains(reg_str), "{msg}");
        assert!(msg.contains(mask_str), "{msg}");
    }

    // Host omits the subleaf completely; any non-zero validated bit fails against 0.
    let missing_cases = [
        (7, 1, [1 << 4, 0, 0, 0], "leaf 0x7 subleaf 1", "EAX", "0x10"),
        (7, 1, [0, 1 << 0, 0, 0], "leaf 0x7 subleaf 1", "EBX", "0x1"),
        (7, 1, [0, 0, 1 << 1, 0], "leaf 0x7 subleaf 1", "ECX", "0x2"),
        (7, 1, [0, 0, 0, 1 << 4], "leaf 0x7 subleaf 1", "EDX", "0x10"),
        (7, 2, [0, 0, 0, 1 << 0], "leaf 0x7 subleaf 2", "EDX", "0x1"),
        (
            0xd,
            1,
            [1 << 0, 0, 0, 0],
            "leaf 0xd subleaf 1",
            "EAX",
            "0x1",
        ),
        (
            0xd,
            1,
            [0, 0, 1 << 8, 0],
            "leaf 0xd subleaf 1",
            "ECX",
            "0x100",
        ),
        (
            0xd,
            1,
            [0, 0, 0, 1 << 3],
            "leaf 0xd subleaf 1",
            "EDX",
            "0x8",
        ),
    ];
    for (leaf, subleaf, bits, leaf_str, reg_str, mask_str) in missing_cases {
        let mut snap = host_without_subleaves.clone();
        snap.push(subleaf_entry(leaf, subleaf, bits));

        let err = check_snapshot_vcpu_compat(3, &snap, 1024, &host_without_subleaves).unwrap_err();
        let msg = err.to_string();
        assert_eq!(err.kind(), io::ErrorKind::Unsupported, "{msg}");
        assert!(msg.contains("vCPU 3"), "{msg}");
        assert!(msg.contains(leaf_str), "{msg}");
        assert!(msg.contains(reg_str), "{msg}");
        assert!(msg.contains(mask_str), "{msg}");
    }

    // Conflicting duplicate host entries for a non-zero subleaf are rejected.
    let mut conflicting_host = host_with_all.clone();
    conflicting_host.push(subleaf_entry(7, 1, [1 << 5, 0, 0, 0]));
    let err = check_snapshot_vcpu_compat(0, &matching_snap, 1024, &conflicting_host).unwrap_err();
    let msg = err.to_string();
    assert_eq!(err.kind(), io::ErrorKind::Unsupported, "{msg}");
    assert!(msg.contains("conflicting"), "{msg}");
    assert!(msg.contains("leaf 0x7 subleaf 1"), "{msg}");
}

#[test]
fn snapshot_cpu_compat_checks_amd_ext_features_2_eax() {
    const LEAF_AMD_EXT2: u32 = 0x8000_0021;
    const HOST_BITS: u32 = (1 << 0) | (1 << 2);
    const NULL_SEL_CLR_BASE: u32 = 1 << 6; // EAX bit 6 (bit 8 is AUTOIBRS)
    assert_eq!(NULL_SEL_CLR_BASE & HOST_BITS, 0);

    let mut host_with_ext2 = host_compat_amd();
    host_with_ext2.push(entry(LEAF_AMD_EXT2, [HOST_BITS, 0, 0, 0]));

    // 1. Matching 0x8000_0021 EAX and a strict subset pass.
    let snap_matching = host_with_ext2.clone();
    check_snapshot_vcpu_compat(0, &snap_matching, 1024, &host_with_ext2).unwrap();

    let mut snap_subset = host_with_ext2.clone();
    snap_subset
        .iter_mut()
        .find(|e| e.leaf == LEAF_AMD_EXT2)
        .unwrap()
        .eax = 1 << 0;
    check_snapshot_vcpu_compat(0, &snap_subset, 1024, &host_with_ext2).unwrap();

    // 2. Host has 0x8000_0021 but lacks a requested bit.
    let mut snap_missing_bit = host_with_ext2.clone();
    snap_missing_bit
        .iter_mut()
        .find(|e| e.leaf == LEAF_AMD_EXT2)
        .unwrap()
        .eax |= NULL_SEL_CLR_BASE;
    let err = check_snapshot_vcpu_compat(1, &snap_missing_bit, 1024, &host_with_ext2).unwrap_err();
    let msg = err.to_string();
    assert_eq!(err.kind(), io::ErrorKind::Unsupported, "{msg}");
    assert!(msg.contains("vCPU 1"), "{msg}");
    assert!(msg.contains("leaf 0x80000021 subleaf 0 EAX"), "{msg}");
    assert!(msg.contains("missing 0x40"), "{msg}");

    // 3. Host omits 0x8000_0021: snapshot eax == 0 passes, eax != 0 fails closed.
    let host_without_ext2 = host_compat_amd();
    let mut snap_zero = host_without_ext2.clone();
    snap_zero.push(entry(LEAF_AMD_EXT2, [0, 0, 0, 0]));
    check_snapshot_vcpu_compat(0, &snap_zero, 1024, &host_without_ext2).unwrap();

    let mut snap_nonzero = host_without_ext2.clone();
    snap_nonzero.push(entry(LEAF_AMD_EXT2, [NULL_SEL_CLR_BASE, 0, 0, 0]));
    let err = check_snapshot_vcpu_compat(2, &snap_nonzero, 1024, &host_without_ext2).unwrap_err();
    let msg = err.to_string();
    assert_eq!(err.kind(), io::ErrorKind::Unsupported, "{msg}");
    assert!(msg.contains("vCPU 2"), "{msg}");
    assert!(msg.contains("leaf 0x80000021 subleaf 0 EAX"), "{msg}");
    assert!(msg.contains("missing 0x40"), "{msg}");

    // 4. Conflicting duplicate host 0x8000_0021 entries are rejected.
    let mut conflicting_host = host_with_ext2.clone();
    conflicting_host.push(entry(
        LEAF_AMD_EXT2,
        [HOST_BITS | NULL_SEL_CLR_BASE, 0, 0, 0],
    ));
    let err = check_snapshot_vcpu_compat(0, &snap_matching, 1024, &conflicting_host).unwrap_err();
    let msg = err.to_string();
    assert_eq!(err.kind(), io::ErrorKind::Unsupported, "{msg}");
    assert!(msg.contains("conflicting"), "{msg}");
    assert!(msg.contains("leaf 0x80000021 subleaf 0"), "{msg}");

    // 5. Non-zero significant subleaves are rejected on non-indexed leaves
    // regardless of whether the host advertises the leaf or EAX is zero.
    for (host, leaf, leaf_str, bits) in [
        (
            &host_with_ext2,
            LEAF_AMD_EXT2,
            "0x80000021",
            NULL_SEL_CLR_BASE,
        ),
        (
            &host_without_ext2,
            LEAF_AMD_EXT2,
            "0x80000021",
            NULL_SEL_CLR_BASE,
        ),
        (&host_without_ext2, LEAF_AMD_EXT2, "0x80000021", 0),
        (&host_with_ext2, 1, "0x1", 0),
        (&host_with_ext2, 0x8000_0001, "0x80000001", 0),
    ] {
        let mut snap = host.clone();
        snap.push(subleaf_entry(leaf, 1, [bits, 0, 0, 0]));
        let err = check_snapshot_vcpu_compat(3, &snap, 1024, host).unwrap_err();
        let msg = err.to_string();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{msg}");
        assert!(msg.contains("vCPU 3"), "{msg}");
        assert!(
            msg.contains(&format!(
                "unexpected non-zero subleaf 1 for CPUID leaf {leaf_str}"
            )),
            "{msg}"
        );
    }
}

#[test]
fn check_nested_virtualization_with_probes_vendor_sysfs() {
    use super::{Nesting, check_nested_virtualization_with};

    let mut intel_vmx = intel();
    intel_vmx[1].ecx |= 1 << 5;
    let mut amd_svm = amd();
    amd_svm[3].ecx |= 1 << 2;
    amd_svm.push(entry(0x8000_000a, [1, 8, 0, 1]));

    for val in ["Y\n", "1\n", "1"] {
        let seen = std::cell::RefCell::new(String::new());
        let res = check_nested_virtualization_with(&intel_vmx, |path| {
            *seen.borrow_mut() = path.to_owned();
            Ok(val.to_owned())
        });
        assert_eq!(res.unwrap(), Nesting::Vmx);
        assert_eq!(
            seen.borrow().as_str(),
            "/sys/module/kvm_intel/parameters/nested"
        );
    }

    let seen = std::cell::RefCell::new(String::new());
    let res = check_nested_virtualization_with(&amd_svm, |path| {
        *seen.borrow_mut() = path.to_owned();
        Ok("1\n".to_owned())
    });
    assert_eq!(res.unwrap(), Nesting::Svm);
    assert_eq!(
        seen.borrow().as_str(),
        "/sys/module/kvm_amd/parameters/nested"
    );

    for bad in [
        Ok("N\n".to_owned()),
        Ok("0\n".to_owned()),
        Err(io::Error::from(io::ErrorKind::NotFound)),
    ] {
        let err = check_nested_virtualization_with(&intel_vmx, |_| bad).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Unsupported);
    }
}

#[test]
fn snapshot_cpu_compat_checks_amd_leaf_svm() {
    const LEAF_SVM: u32 = 0x8000_000a;
    let mut host = host_compat_amd();
    host.push(entry(LEAF_SVM, [1, 8, 0, 0b101]));

    // Matching and stricter subset/fewer ASIDs pass.
    check_snapshot_vcpu_compat(0, &host, 1024, &host).unwrap();
    let mut subset = host.clone();
    let svm = subset.iter_mut().find(|e| e.leaf == LEAF_SVM).unwrap();
    svm.ebx = 4;
    svm.edx = 0b001;
    check_snapshot_vcpu_compat(0, &subset, 1024, &host).unwrap();

    // Missing EDX feature bit fails with Unsupported.
    let mut bad_edx = host.clone();
    bad_edx.iter_mut().find(|e| e.leaf == LEAF_SVM).unwrap().edx |= 0b10;
    let err = check_snapshot_vcpu_compat(1, &bad_edx, 1024, &host).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::Unsupported);
    assert!(err.to_string().contains("leaf 0x8000000a"));
    assert!(err.to_string().contains("EDX"));

    // Snapshot EBX (ASIDs) exceeding host EBX fails with Unsupported.
    let mut bad_ebx = host.clone();
    bad_ebx.iter_mut().find(|e| e.leaf == LEAF_SVM).unwrap().ebx = 9;
    let err = check_snapshot_vcpu_compat(2, &bad_ebx, 1024, &host).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::Unsupported);
    assert!(err.to_string().contains("leaf 0x8000000a"));
    assert!(err.to_string().contains("EBX"));

    // Host omits LEAF_SVM: zero passes, non-zero EBX or EDX fails.
    let host_no_svm = host_compat_amd();
    let mut snap_zero = host_no_svm.clone();
    snap_zero.push(entry(LEAF_SVM, [0, 0, 0, 0]));
    check_snapshot_vcpu_compat(0, &snap_zero, 1024, &host_no_svm).unwrap();

    for [ebx, edx] in [[2, 0], [0, 1]] {
        let mut snap = host_no_svm.clone();
        snap.push(entry(LEAF_SVM, [1, ebx, 0, edx]));
        let err = check_snapshot_vcpu_compat(0, &snap, 1024, &host_no_svm).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Unsupported);
        assert!(err.to_string().contains("leaf 0x8000000a"));
    }

    // Non-zero significant subleaf for LEAF_SVM fails with InvalidData.
    let mut bad_sub = host.clone();
    bad_sub.push(subleaf_entry(LEAF_SVM, 1, [0, 0, 0, 0]));
    let err = check_snapshot_vcpu_compat(0, &bad_sub, 1024, &host).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    assert!(err.to_string().contains("0x8000000a"));
}
