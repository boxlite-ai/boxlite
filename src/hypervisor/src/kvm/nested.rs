// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! Linux KVM nested virtualization state (`KVM_GET/SET_NESTED_STATE`).
//!
//! Bypasses `kvm_ioctls::KvmNestedStateBuffer` and `VcpuFd::nested_state()`
//! because `kvm-ioctls` 0.25 discards 128-byte header-only states (such as L1
//! `VMXON` without `vmcs12` and SVM with `GIF=0`) and hard-codes an 8320-byte
//! buffer capacity.

use std::{io, os::fd::AsRawFd};

use kvm_bindings::{KVM_STATE_NESTED_FORMAT_SVM, KVM_STATE_NESTED_FORMAT_VMX, kvm_nested_state};
use kvm_ioctls::{Cap, Kvm, VcpuFd};

use super::features::CpuidNesting;
use crate::{
    MAX_NESTED_STATE_BYTES, NESTED_STATE_FORMAT_SVM, NESTED_STATE_FORMAT_VMX,
    NESTED_STATE_HEADER_BYTES, X86NestedState,
};

// Linux x86_64 _IOWR(KVMIO, 0xbe, struct kvm_nested_state).
const KVM_GET_NESTED_STATE: libc::c_ulong = 0xc080_aebe;
// Linux x86_64 _IOW(KVMIO, 0xbf, struct kvm_nested_state).
const KVM_SET_NESTED_STATE: libc::c_ulong = 0x4080_aebf;
const NESTED_STATE_SIZE_OFFSET: usize = 4;

const _: () = {
    assert!(size_of::<kvm_nested_state>() == NESTED_STATE_HEADER_BYTES);
    assert!(align_of::<kvm_nested_state>() <= align_of::<u64>());
    assert!(std::mem::offset_of!(kvm_nested_state, size) == NESTED_STATE_SIZE_OFFSET);
    assert!(KVM_STATE_NESTED_FORMAT_VMX == NESTED_STATE_FORMAT_VMX as u32);
    assert!(KVM_STATE_NESTED_FORMAT_SVM == NESTED_STATE_FORMAT_SVM as u32);
};

pub(crate) fn parse_nested_state_cap(ret: i32, last_err: io::Error) -> io::Result<usize> {
    if ret < 0 {
        return Err(match last_err.raw_os_error() {
            Some(errno) if errno != 0 => last_err,
            _ => io::Error::other(format!(
                "KVM_CHECK_EXTENSION(KVM_CAP_NESTED_STATE) failed with {ret}"
            )),
        });
    }
    let size = ret as usize;
    if size != 0 && size < NESTED_STATE_HEADER_BYTES {
        return Err(io::Error::other(format!(
            "KVM_CAP_NESTED_STATE returned {size} bytes, below the {NESTED_STATE_HEADER_BYTES}-byte header size"
        )));
    }
    Ok(size)
}

pub(super) fn nested_state_size(kvm: &Kvm) -> io::Result<usize> {
    let ret = kvm.check_extension_int(Cap::NestedState);
    parse_nested_state_cap(ret, io::Error::last_os_error())
}

pub(super) fn validate_host_nested_state_size(cap: usize) -> io::Result<usize> {
    if cap == 0 {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "host KVM does not support KVM_CAP_NESTED_STATE",
        ));
    }
    if cap < NESTED_STATE_HEADER_BYTES {
        return Err(io::Error::other(format!(
            "KVM_CAP_NESTED_STATE returned {cap} bytes, below the {NESTED_STATE_HEADER_BYTES}-byte header size"
        )));
    }
    if cap > MAX_NESTED_STATE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!("host KVM nested state size {cap} exceeds {MAX_NESTED_STATE_BYTES}-byte limit"),
        ));
    }
    Ok(cap)
}

pub(super) fn validate_nested_state_format(
    state: &X86NestedState,
    nesting: CpuidNesting,
) -> io::Result<()> {
    let expected = match nesting {
        CpuidNesting::Vmx => NESTED_STATE_FORMAT_VMX,
        CpuidNesting::Svm => NESTED_STATE_FORMAT_SVM,
        CpuidNesting::None => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "nested state is incompatible with non-nested CPUID",
            ));
        }
    };
    if state.format() != expected {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "nested state format {} does not match CPUID nesting {nesting:?}",
                state.format()
            ),
        ));
    }
    Ok(())
}

fn aligned_nested_buffer(bytes_len: usize) -> Vec<u64> {
    vec![0u64; bytes_len.div_ceil(size_of::<u64>())]
}

fn buffer_bytes(words: &[u64]) -> &[u8] {
    // SAFETY: u64 has no padding bytes and aligns more strictly than u8;
    // the returned slice borrows `words` for its entire lifetime.
    unsafe { std::slice::from_raw_parts(words.as_ptr().cast::<u8>(), size_of_val(words)) }
}

fn buffer_bytes_mut(words: &mut [u64]) -> &mut [u8] {
    // SAFETY: u64 has no padding bytes and aligns more strictly than u8;
    // the returned slice exclusively borrows `words` for its lifetime.
    unsafe { std::slice::from_raw_parts_mut(words.as_mut_ptr().cast::<u8>(), size_of_val(words)) }
}

fn write_header_size(words: &mut [u64], size: u32) {
    buffer_bytes_mut(words)[NESTED_STATE_SIZE_OFFSET..NESTED_STATE_SIZE_OFFSET + 4]
        .copy_from_slice(&size.to_le_bytes());
}

fn read_header_size(words: &[u64]) -> u32 {
    let bytes = buffer_bytes(words);
    u32::from_le_bytes([
        bytes[NESTED_STATE_SIZE_OFFSET],
        bytes[NESTED_STATE_SIZE_OFFSET + 1],
        bytes[NESTED_STATE_SIZE_OFFSET + 2],
        bytes[NESTED_STATE_SIZE_OFFSET + 3],
    ])
}

fn get_nested_state_with(
    initial_cap: usize,
    mut ioctl: impl FnMut(&mut [u64]) -> io::Result<()>,
) -> io::Result<X86NestedState> {
    let mut cap = validate_host_nested_state_size(initial_cap)?;
    let mut retried = false;
    loop {
        let mut words = aligned_nested_buffer(cap);
        write_header_size(&mut words, cap as u32);
        match ioctl(&mut words) {
            Ok(()) => {
                let actual = read_header_size(&words) as usize;
                if !(NESTED_STATE_HEADER_BYTES..=cap).contains(&actual) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!(
                            "KVM_GET_NESTED_STATE returned invalid size {actual} for {cap}-byte buffer"
                        ),
                    ));
                }
                return X86NestedState::from_bytes(buffer_bytes(&words)[..actual].to_vec());
            }
            Err(error) => {
                let needed = read_header_size(&words) as usize;
                if error.raw_os_error() != Some(libc::E2BIG)
                    || retried
                    || needed <= cap
                    || needed > MAX_NESTED_STATE_BYTES
                {
                    return Err(error);
                }
                retried = true;
                cap = needed;
            }
        }
    }
}

pub(super) fn get_nested_state(fd: &VcpuFd, initial_cap: usize) -> io::Result<X86NestedState> {
    get_nested_state_with(initial_cap, |words| {
        // SAFETY: `words` is 8-byte aligned, zero-initialized, and covers the
        // byte count written into `hdr.size` for this synchronous ioctl.
        if unsafe {
            libc::ioctl(
                fd.as_raw_fd(),
                KVM_GET_NESTED_STATE as _,
                words.as_mut_ptr(),
            )
        } == 0
        {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    })
}

pub(super) fn prepare_nested_state_buffer(state: &X86NestedState) -> Vec<u64> {
    let bytes = state.as_bytes();
    let mut words = aligned_nested_buffer(bytes.len());
    buffer_bytes_mut(&mut words)[..bytes.len()].copy_from_slice(bytes);
    words
}

pub(super) fn set_nested_state(fd: &VcpuFd, words: &[u64]) -> io::Result<()> {
    // SAFETY: `words` is 8-byte aligned, initialized from a validated
    // `X86NestedState`, and covers `hdr.size` for this synchronous ioctl.
    if unsafe { libc::ioctl(fd.as_raw_fd(), KVM_SET_NESTED_STATE as _, words.as_ptr()) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::NESTED_STATE_VMCS_BYTES;

    #[test]
    fn nested_state_ioctl_numbers_match_kvm_abi() {
        let size = size_of::<kvm_nested_state>() as libc::c_ulong;
        let iowr = (3 << 30) | (size << 16) | (0xae << 8) | 0xbe;
        let iow = (1 << 30) | (size << 16) | (0xae << 8) | 0xbf;
        assert_eq!(KVM_GET_NESTED_STATE, iowr);
        assert_eq!(KVM_SET_NESTED_STATE, iow);
    }

    #[test]
    fn parse_nested_state_cap_handles_errors_zero_and_bounds() {
        let err =
            parse_nested_state_cap(-1, io::Error::from_raw_os_error(libc::ENOTTY)).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::ENOTTY));
        let err = parse_nested_state_cap(-2, io::Error::from_raw_os_error(0)).unwrap_err();
        assert!(err.to_string().contains("failed with -2"));

        assert_eq!(
            parse_nested_state_cap(0, io::Error::from_raw_os_error(libc::ENOTTY)).unwrap(),
            0
        );
        for size in [128, 4224, 8320, MAX_NESTED_STATE_BYTES as i32, 131_072] {
            assert_eq!(
                parse_nested_state_cap(size, io::Error::from_raw_os_error(0)).unwrap(),
                size as usize
            );
        }
        for size in [1, 127] {
            let err = parse_nested_state_cap(size, io::Error::from_raw_os_error(0)).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::Other);
            assert!(err.to_string().contains("below the 128-byte header size"));
        }
    }

    #[test]
    fn validate_host_nested_state_size_enforces_range() {
        assert_eq!(
            validate_host_nested_state_size(0).unwrap_err().kind(),
            io::ErrorKind::Unsupported
        );
        assert_eq!(
            validate_host_nested_state_size(127).unwrap_err().kind(),
            io::ErrorKind::Other
        );
        assert_eq!(validate_host_nested_state_size(128).unwrap(), 128);
        assert_eq!(
            validate_host_nested_state_size(MAX_NESTED_STATE_BYTES).unwrap(),
            MAX_NESTED_STATE_BYTES
        );
        assert_eq!(
            validate_host_nested_state_size(MAX_NESTED_STATE_BYTES + 1)
                .unwrap_err()
                .kind(),
            io::ErrorKind::Unsupported
        );
    }

    #[test]
    fn get_nested_state_preserves_128_byte_header_only_states() {
        for format in [NESTED_STATE_FORMAT_VMX, NESTED_STATE_FORMAT_SVM] {
            let state = get_nested_state_with(8320, |words| {
                assert_eq!(read_header_size(words), 8320);
                let bytes = buffer_bytes_mut(words);
                bytes[2..4].copy_from_slice(&format.to_le_bytes());
                bytes[4..8].copy_from_slice(&(NESTED_STATE_HEADER_BYTES as u32).to_le_bytes());
                bytes[8..16].copy_from_slice(&0x1000u64.to_le_bytes());
                Ok(())
            })
            .unwrap();
            assert_eq!(state.as_bytes().len(), NESTED_STATE_HEADER_BYTES);
            assert_eq!(state.format(), format);
            assert_eq!(state.size(), NESTED_STATE_HEADER_BYTES as u32);
            assert_eq!(&state.as_bytes()[8..16], &0x1000u64.to_le_bytes());
        }
    }

    #[test]
    fn get_nested_state_retries_once_on_e2big_within_limit() {
        let needed = NESTED_STATE_HEADER_BYTES + NESTED_STATE_VMCS_BYTES;
        let mut caps = Vec::new();
        let state = get_nested_state_with(NESTED_STATE_HEADER_BYTES, |words| {
            let cap = read_header_size(words) as usize;
            caps.push(cap);
            if caps.len() == 1 {
                write_header_size(words, needed as u32);
                return Err(io::Error::from_raw_os_error(libc::E2BIG));
            }
            let bytes = buffer_bytes_mut(words);
            bytes[0..2].copy_from_slice(&1u16.to_le_bytes());
            bytes[2..4].copy_from_slice(&NESTED_STATE_FORMAT_VMX.to_le_bytes());
            bytes[4..8].copy_from_slice(&(needed as u32).to_le_bytes());
            Ok(())
        })
        .unwrap();
        assert_eq!(caps, [NESTED_STATE_HEADER_BYTES, needed]);
        assert_eq!(state.as_bytes().len(), needed);
    }

    #[test]
    fn get_nested_state_stops_on_unbounded_or_repeated_e2big() {
        let mut calls = 0;
        let err = get_nested_state_with(128, |words| {
            calls += 1;
            write_header_size(words, (MAX_NESTED_STATE_BYTES + 8) as u32);
            Err(io::Error::from_raw_os_error(libc::E2BIG))
        })
        .unwrap_err();
        assert_eq!(calls, 1);
        assert_eq!(err.raw_os_error(), Some(libc::E2BIG));

        let mut calls = 0;
        let err = get_nested_state_with(128, |words| {
            calls += 1;
            write_header_size(words, 256 * calls as u32);
            Err(io::Error::from_raw_os_error(libc::E2BIG))
        })
        .unwrap_err();
        assert_eq!(calls, 2);
        assert_eq!(err.raw_os_error(), Some(libc::E2BIG));
    }

    #[test]
    fn get_nested_state_rejects_invalid_returned_sizes() {
        for bad_size in [0u32, 127, 130] {
            let err = get_nested_state_with(129, |words| {
                write_header_size(words, bad_size);
                Ok(())
            })
            .unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        }
    }

    #[test]
    fn prepare_nested_state_buffer_pads_and_aligns() {
        let mut bytes = vec![0u8; 129];
        bytes[2..4].copy_from_slice(&NESTED_STATE_FORMAT_SVM.to_le_bytes());
        bytes[4..8].copy_from_slice(&129u32.to_le_bytes());
        bytes[128] = 0x5a;
        let state = X86NestedState::from_bytes(bytes.clone()).unwrap();
        let words = prepare_nested_state_buffer(&state);
        assert_eq!(words.len(), 129usize.div_ceil(8));
        let raw = buffer_bytes(&words);
        assert_eq!(&raw[..129], bytes.as_slice());
        assert!(raw[129..].iter().all(|&b| b == 0));
    }

    #[test]
    fn validate_nested_state_format_checks_cpuid_match() {
        let make = |format: u16| {
            let mut bytes = vec![0u8; NESTED_STATE_HEADER_BYTES];
            bytes[2..4].copy_from_slice(&format.to_le_bytes());
            bytes[4..8].copy_from_slice(&(NESTED_STATE_HEADER_BYTES as u32).to_le_bytes());
            X86NestedState::from_bytes(bytes).unwrap()
        };
        let vmx = make(NESTED_STATE_FORMAT_VMX);
        let svm = make(NESTED_STATE_FORMAT_SVM);
        assert!(validate_nested_state_format(&vmx, CpuidNesting::Vmx).is_ok());
        assert!(validate_nested_state_format(&svm, CpuidNesting::Svm).is_ok());
        for (state, nesting) in [
            (&vmx, CpuidNesting::Svm),
            (&svm, CpuidNesting::Vmx),
            (&vmx, CpuidNesting::None),
            (&svm, CpuidNesting::None),
        ] {
            assert_eq!(
                validate_nested_state_format(state, nesting)
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidInput
            );
        }
    }
}
