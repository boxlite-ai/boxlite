//! Cross-language host CPU model and fingerprint helpers (`v1`).
//!
//! Pure formatting and hashing helpers are compiled on all architectures so
//! golden vector tests run identically on macOS arm64 and Linux x86_64.

use sha2::{Digest, Sha256};

const MAX_CPU_MODEL_BYTES: usize = 255;

/// Normalized CPU model string paired with its canonical `v1` fingerprint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HostCpuIdentity {
    pub(crate) model: String,
    pub(crate) fingerprint: String,
}

/// Raw x86_64 CPUID register values used to compute a `v1` CPU identity.
#[cfg_attr(not(any(target_arch = "x86_64", test)), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct X86RawCpuid {
    pub(crate) vendor_ebx: u32,
    pub(crate) vendor_edx: u32,
    pub(crate) vendor_ecx: u32,
    pub(crate) leaf1_eax: u32,
    pub(crate) leaf1_ecx: u32,
    pub(crate) leaf1_edx: u32,
    pub(crate) leaf7_0_ebx: u32,
    pub(crate) leaf7_0_ecx: u32,
    pub(crate) leaf7_0_edx: u32,
    pub(crate) leaf_ext1_ecx: u32,
    pub(crate) leaf_ext1_edx: u32,
    pub(crate) leaf_0d_0_eax: u32,
    pub(crate) leaf_0d_0_ecx: u32,
    pub(crate) leaf_0d_0_edx: u32,
    pub(crate) brand_raw: String,
}

/// Normalize a raw CPU model string by treating ASCII control characters
/// (including NUL) as spaces, collapsing ASCII whitespace to single `' '`,
/// returning `None` when empty, and truncating safely to at most 255 bytes.
#[cfg_attr(not(any(target_arch = "x86_64", test)), allow(dead_code))]
pub(crate) fn normalize_cpu_model(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .chars()
        .map(|c| if c.is_ascii_control() { ' ' } else { c })
        .collect();
    let joined = cleaned
        .split_ascii_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if joined.is_empty() {
        return None;
    }
    if joined.len() <= MAX_CPU_MODEL_BYTES {
        return Some(joined);
    }
    let mut end = MAX_CPU_MODEL_BYTES;
    while !joined.is_char_boundary(end) {
        end -= 1;
    }
    let truncated = joined[..end].trim_end_matches(' ');
    if truncated.is_empty() {
        None
    } else {
        Some(truncated.to_string())
    }
}

/// Build a canonical `v1` x86_64 [`HostCpuIdentity`] from raw CPUID leaves.
///
/// Masks volatile topology/hypervisor bits (leaf 1 ECX bit 31 `HYPERVISOR`
/// and EDX bit 28 `HTT`) and excludes dynamic XSAVE size (leaf `0x0D` EBX).
#[cfg_attr(not(any(target_arch = "x86_64", test)), allow(dead_code))]
pub(crate) fn build_x86_64_cpu_identity(raw: &X86RawCpuid) -> Option<HostCpuIdentity> {
    let mut vendor_bytes = [0u8; 12];
    vendor_bytes[0..4].copy_from_slice(&raw.vendor_ebx.to_le_bytes());
    vendor_bytes[4..8].copy_from_slice(&raw.vendor_edx.to_le_bytes());
    vendor_bytes[8..12].copy_from_slice(&raw.vendor_ecx.to_le_bytes());

    if !vendor_bytes.iter().all(|&b| (0x20..=0x7e).contains(&b)) {
        return None;
    }
    let vendor = std::str::from_utf8(&vendor_bytes).ok()?.trim();
    if vendor.is_empty() || !vendor.bytes().all(|b| (0x21..=0x7e).contains(&b)) {
        return None;
    }

    let model = normalize_cpu_model(&raw.brand_raw)?;

    let base_family = (raw.leaf1_eax >> 8) & 0xf;
    let base_model = (raw.leaf1_eax >> 4) & 0xf;
    let stepping = raw.leaf1_eax & 0xf;
    let ext_family = (raw.leaf1_eax >> 20) & 0xff;
    let ext_model = (raw.leaf1_eax >> 16) & 0xf;
    let family = if base_family == 0xf {
        base_family + ext_family
    } else {
        base_family
    };
    let model_id = if base_family == 0x6 || base_family == 0xf {
        (ext_model << 4) | base_model
    } else {
        base_model
    };

    // Strip HYPERVISOR (ECX[31]) and HTT (EDX[28]) so host/guest flags stay stable.
    let l1_ecx = raw.leaf1_ecx & !(1u32 << 31);
    let l1_edx = raw.leaf1_edx & !(1u32 << 28);

    // Leaf 0x0D subleaf 0 orders registers as eax:edx:ecx (dynamic ebx omitted).
    let canonical = format!(
        "v1|x86_64|{vendor}|f{family}m{model_id}s{stepping}|l1={l1_ecx:08x}:{l1_edx:08x}|l7={:08x}:{:08x}:{:08x}|le1={:08x}:{:08x}|l0d={:08x}:{:08x}:{:08x}",
        raw.leaf7_0_ebx,
        raw.leaf7_0_ecx,
        raw.leaf7_0_edx,
        raw.leaf_ext1_ecx,
        raw.leaf_ext1_edx,
        raw.leaf_0d_0_eax,
        raw.leaf_0d_0_edx,
        raw.leaf_0d_0_ecx,
    );
    let digest = Sha256::digest(canonical.as_bytes());
    let hash16 = hex::encode(&digest[..8]);
    let fingerprint = format!("v1:x86_64:{vendor}:f{family}m{model_id}s{stepping}:{hash16}");

    Some(HostCpuIdentity { model, fingerprint })
}

#[cfg(target_arch = "x86_64")]
#[inline]
fn cpuid_count(leaf: u32, sub_leaf: u32) -> core::arch::x86_64::CpuidResult {
    // `__cpuid_count` became safe in newer Rust toolchains; keep `unsafe`
    // compatibility for the workspace MSRV (1.88).
    #[allow(unused_unsafe)]
    unsafe {
        core::arch::x86_64::__cpuid_count(leaf, sub_leaf)
    }
}

#[cfg(all(target_arch = "x86_64", target_os = "linux"))]
fn read_linux_cpuinfo_model_name() -> Option<String> {
    let contents = std::fs::read_to_string("/proc/cpuinfo").ok()?;
    for line in contents.lines() {
        let Some(rest) = line.strip_prefix("model name") else {
            continue;
        };
        if let Some(value) = rest.trim_start_matches([' ', '\t']).strip_prefix(':') {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

/// Detect the current host CPU identity on x86_64.
///
/// Returns `None` on non-x86_64 architectures or when required CPUID fields
/// are unavailable or invalid.
#[cfg(target_arch = "x86_64")]
pub(crate) fn detect_host_cpu_identity() -> Option<HostCpuIdentity> {
    let leaf0 = cpuid_count(0, 0);
    let max_basic = leaf0.eax;
    if max_basic < 1 {
        return None;
    }

    let leaf1 = cpuid_count(1, 0);
    let (leaf7_0_ebx, leaf7_0_ecx, leaf7_0_edx) = if max_basic >= 7 {
        let l7 = cpuid_count(7, 0);
        (l7.ebx, l7.ecx, l7.edx)
    } else {
        (0, 0, 0)
    };
    let (leaf_0d_0_eax, leaf_0d_0_ecx, leaf_0d_0_edx) = if max_basic >= 0x0d {
        let l0d = cpuid_count(0x0d, 0);
        (l0d.eax, l0d.ecx, l0d.edx)
    } else {
        (0, 0, 0)
    };

    let max_ext = cpuid_count(0x8000_0000, 0).eax;
    let (leaf_ext1_ecx, leaf_ext1_edx) = if max_ext >= 0x8000_0001 {
        let le1 = cpuid_count(0x8000_0001, 0);
        (le1.ecx, le1.edx)
    } else {
        (0, 0)
    };

    let brand_raw = if max_ext >= 0x8000_0004 {
        let mut bytes = Vec::with_capacity(48);
        for leaf in 0x8000_0002..=0x8000_0004 {
            let res = cpuid_count(leaf, 0);
            bytes.extend_from_slice(&res.eax.to_le_bytes());
            bytes.extend_from_slice(&res.ebx.to_le_bytes());
            bytes.extend_from_slice(&res.ecx.to_le_bytes());
            bytes.extend_from_slice(&res.edx.to_le_bytes());
        }
        String::from_utf8_lossy(&bytes).into_owned()
    } else {
        String::new()
    };

    #[cfg(target_os = "linux")]
    let brand_raw = if normalize_cpu_model(&brand_raw).is_none() {
        read_linux_cpuinfo_model_name().unwrap_or(brand_raw)
    } else {
        brand_raw
    };

    build_x86_64_cpu_identity(&X86RawCpuid {
        vendor_ebx: leaf0.ebx,
        vendor_edx: leaf0.edx,
        vendor_ecx: leaf0.ecx,
        leaf1_eax: leaf1.eax,
        leaf1_ecx: leaf1.ecx,
        leaf1_edx: leaf1.edx,
        leaf7_0_ebx,
        leaf7_0_ecx,
        leaf7_0_edx,
        leaf_ext1_ecx,
        leaf_ext1_edx,
        leaf_0d_0_eax,
        leaf_0d_0_ecx,
        leaf_0d_0_edx,
        brand_raw,
    })
}

/// Detect the current host CPU identity (always `None` outside x86_64).
#[cfg(not(target_arch = "x86_64"))]
pub(crate) fn detect_host_cpu_identity() -> Option<HostCpuIdentity> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn intel_xeon_8375c_vector() -> X86RawCpuid {
        X86RawCpuid {
            // "GenuineIntel"
            vendor_ebx: 0x756e_6547,
            vendor_edx: 0x4965_6e69,
            vendor_ecx: 0x6c65_746e,
            // family=6, model=106 (0x6a), stepping=6
            leaf1_eax: 0x0006_06a6,
            leaf1_ecx: 0xfefa_3203, // HYPERVISOR bit 31 set
            leaf1_edx: 0x1f8b_fbff, // HTT bit 28 set
            leaf7_0_ebx: 0xd39f_6ffb,
            leaf7_0_ecx: 0x41a0_5f4e,
            leaf7_0_edx: 0xbc00_0410,
            leaf_ext1_ecx: 0x0000_0121,
            leaf_ext1_edx: 0x2c10_0800,
            leaf_0d_0_eax: 0x0000_00e7,
            leaf_0d_0_ecx: 0x0000_0a80,
            leaf_0d_0_edx: 0x0000_0000,
            brand_raw: "Intel(R) Xeon(R) Platinum 8375C CPU @ 2.90GHz\0\0\0".into(),
        }
    }

    fn amd_epyc_9654_vector() -> X86RawCpuid {
        X86RawCpuid {
            // "AuthenticAMD"
            vendor_ebx: 0x6874_7541,
            vendor_edx: 0x6974_6e65,
            vendor_ecx: 0x444d_4163,
            // family=25 (0xf+0xa), model=17 (0x11), stepping=1
            leaf1_eax: 0x00a1_0f11,
            leaf1_ecx: 0x7ed8_320b,
            leaf1_edx: 0x178b_fbff, // HTT bit 28 set
            leaf7_0_ebx: 0xf1bf_97a9,
            leaf7_0_ecx: 0x0040_5fce,
            leaf7_0_edx: 0x0000_0010,
            leaf_ext1_ecx: 0x75c2_37ff,
            leaf_ext1_edx: 0x2fd3_fbff,
            leaf_0d_0_eax: 0x0000_02e7,
            leaf_0d_0_ecx: 0x0000_0988,
            leaf_0d_0_edx: 0x0000_0001, // non-zero edx locks eax:edx:ecx order
            brand_raw: "AMD EPYC 9654 96-Core Processor".into(),
        }
    }

    #[test]
    fn golden_vectors_match_v1_spec() {
        let intel = build_x86_64_cpu_identity(&intel_xeon_8375c_vector()).unwrap();
        assert_eq!(intel.model, "Intel(R) Xeon(R) Platinum 8375C CPU @ 2.90GHz");
        assert_eq!(
            intel.fingerprint,
            "v1:x86_64:GenuineIntel:f6m106s6:3ab310024e7909bf"
        );

        let amd = build_x86_64_cpu_identity(&amd_epyc_9654_vector()).unwrap();
        assert_eq!(amd.model, "AMD EPYC 9654 96-Core Processor");
        assert_eq!(
            amd.fingerprint,
            "v1:x86_64:AuthenticAMD:f25m17s1:c8d39cce9ec4bff9"
        );
    }

    #[test]
    fn hypervisor_and_htt_bits_are_masked() {
        let base = intel_xeon_8375c_vector();
        let base_id = build_x86_64_cpu_identity(&base).unwrap();

        let mut toggled = base.clone();
        toggled.leaf1_ecx ^= 1u32 << 31;
        toggled.leaf1_edx ^= 1u32 << 28;
        let toggled_id = build_x86_64_cpu_identity(&toggled).unwrap();

        assert_eq!(base_id, toggled_id);
    }

    #[test]
    fn feature_and_xsave_changes_alter_fingerprint() {
        let base = amd_epyc_9654_vector();
        let base_fp = build_x86_64_cpu_identity(&base).unwrap().fingerprint;

        let mut changed_l7 = base.clone();
        changed_l7.leaf7_0_ebx ^= 1;
        assert_ne!(
            build_x86_64_cpu_identity(&changed_l7).unwrap().fingerprint,
            base_fp
        );

        let mut changed_l0d_ecx = base.clone();
        changed_l0d_ecx.leaf_0d_0_ecx ^= 1;
        assert_ne!(
            build_x86_64_cpu_identity(&changed_l0d_ecx)
                .unwrap()
                .fingerprint,
            base_fp
        );

        let mut changed_l0d_edx = base.clone();
        changed_l0d_edx.leaf_0d_0_edx ^= 1;
        assert_ne!(
            build_x86_64_cpu_identity(&changed_l0d_edx)
                .unwrap()
                .fingerprint,
            base_fp
        );

        let mut changed_le1 = base;
        changed_le1.leaf_ext1_ecx ^= 1;
        assert_ne!(
            build_x86_64_cpu_identity(&changed_le1).unwrap().fingerprint,
            base_fp
        );
    }

    #[test]
    fn normalize_cpu_model_collapses_control_and_truncates_utf8() {
        assert_eq!(
            normalize_cpu_model("  \0Intel(R)\t\nXeon\x7f\r  8375C\0 "),
            Some("Intel(R) Xeon 8375C".into())
        );
        assert_eq!(normalize_cpu_model(""), None);
        assert_eq!(normalize_cpu_model(" \0\t\n\x1f\x7f "), None);

        // 127 * 2-byte UTF-8 chars + 1 ASCII byte = 255 bytes (exact limit).
        let exact_255 = "é".repeat(127) + "a";
        assert_eq!(normalize_cpu_model(&exact_255).unwrap().len(), 255);

        // 128 * 2-byte UTF-8 chars = 256 bytes -> must truncate to 254 bytes on char boundary.
        let over_utf8 = "é".repeat(128);
        let truncated = normalize_cpu_model(&over_utf8).unwrap();
        assert_eq!(truncated.len(), 254);
        assert!(truncated.chars().all(|c| c == 'é'));

        // Trailing space exposed by truncation is stripped.
        let space_at_255 = format!("{} x", "a".repeat(254));
        let truncated_space = normalize_cpu_model(&space_at_255).unwrap();
        assert_eq!(truncated_space.len(), 254);
        assert!(!truncated_space.ends_with(' '));
    }

    #[test]
    fn invalid_inputs_return_none() {
        let mut empty_brand = intel_xeon_8375c_vector();
        empty_brand.brand_raw = " \0\t ".into();
        assert!(build_x86_64_cpu_identity(&empty_brand).is_none());

        let mut empty_vendor = intel_xeon_8375c_vector();
        empty_vendor.vendor_ebx = 0x2020_2020;
        empty_vendor.vendor_edx = 0x2020_2020;
        empty_vendor.vendor_ecx = 0x2020_2020;
        assert!(build_x86_64_cpu_identity(&empty_vendor).is_none());

        let mut nul_vendor = intel_xeon_8375c_vector();
        nul_vendor.vendor_ecx = 0x0065_746e;
        assert!(build_x86_64_cpu_identity(&nul_vendor).is_none());

        let mut internal_space_vendor = intel_xeon_8375c_vector();
        internal_space_vendor.vendor_edx = 0x4965_2069; // "i eI"
        assert!(build_x86_64_cpu_identity(&internal_space_vendor).is_none());

        let mut non_ascii_vendor = intel_xeon_8375c_vector();
        non_ascii_vendor.vendor_ebx = 0x806e_6547;
        assert!(build_x86_64_cpu_identity(&non_ascii_vendor).is_none());
    }
}
