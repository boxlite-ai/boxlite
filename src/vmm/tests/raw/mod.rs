// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! Unit tests for flat x86_64 raw kernel validation and loading.

use std::io::{self, Cursor};

use vm_memory::{Bytes, GuestAddress};

use super::{load_raw, validate_raw_layout};
use crate::memory::{GuestRam, X86_LAYOUT};

#[test]
fn loads_raw_binary_and_preserves_zero_bss_bounds() {
    let ranges = X86_LAYOUT.ranges(4 << 20).unwrap();
    let ram = GuestRam::new(&ranges).unwrap();
    let payload = b"RAWKERNEL_BYTES!";
    let load_address = 0x10_0000;
    let entry_address = 0x10_0004;
    let memory_size = 0x4000;

    let file_size = validate_raw_layout(
        payload.len() as u64,
        &ranges,
        load_address,
        entry_address,
        memory_size,
    )
    .unwrap();
    assert_eq!(file_size, payload.len());

    let loaded = load_raw(
        ram.boot_memory().as_ref(),
        &mut Cursor::new(payload.as_slice()),
        load_address,
        entry_address,
        memory_size,
        file_size,
    )
    .unwrap();
    assert_eq!(loaded.entry, entry_address);
    assert_eq!(loaded.start, load_address);
    assert_eq!(loaded.end, load_address + memory_size);

    let mut read_back = vec![0u8; payload.len()];
    ram.boot_memory()
        .read_slice(&mut read_back, GuestAddress(load_address))
        .unwrap();
    assert_eq!(read_back, payload);

    let mut bss = vec![0xffu8; 64];
    ram.boot_memory()
        .read_slice(&mut bss, GuestAddress(load_address + payload.len() as u64))
        .unwrap();
    assert!(bss.iter().all(|&b| b == 0), "BSS tail must remain zero");
}

#[test]
fn rejects_invalid_raw_layouts_with_invalid_input() {
    let ranges_4m = X86_LAYOUT.ranges(4 << 20).unwrap();
    let ranges_6g = X86_LAYOUT.ranges(6144 << 20).unwrap();

    struct RawCase<'a> {
        label: &'a str,
        file_len: u64,
        ranges: &'a [(GuestAddress, usize)],
        load: u64,
        entry: u64,
        mem: u64,
    }

    let cases = [
        RawCase {
            label: "empty file",
            file_len: 0,
            ranges: &ranges_4m,
            load: 0x10_0000,
            entry: 0x10_0000,
            mem: 0x1000,
        },
        RawCase {
            label: "memory_size < file_len",
            file_len: 0x2000,
            ranges: &ranges_4m,
            load: 0x10_0000,
            entry: 0x10_0000,
            mem: 0x1000,
        },
        RawCase {
            label: "load_address + memory_size u64 overflow",
            file_len: 0x1000,
            ranges: &ranges_4m,
            load: u64::MAX - 0x100,
            entry: u64::MAX - 0x100,
            mem: 0x1000,
        },
        RawCase {
            label: "entry_address < load_address",
            file_len: 0x1000,
            ranges: &ranges_4m,
            load: 0x20_0000,
            entry: 0x10_0000,
            mem: 0x2000,
        },
        RawCase {
            label: "entry_address == load_address + file_len (in BSS)",
            file_len: 0x1000,
            ranges: &ranges_4m,
            load: 0x10_0000,
            entry: 0x10_1000,
            mem: 0x2000,
        },
        RawCase {
            label: "load_address < HIGH_RAM_START (0x10_0000)",
            file_len: 0x1000,
            ranges: &ranges_4m,
            load: 0x9_f000,
            entry: 0x9_f000,
            mem: 0x1000,
        },
        RawCase {
            label: "exceeds memory_mib",
            file_len: 0x1000,
            ranges: &ranges_4m,
            load: 0x3f_f800,
            entry: 0x3f_f800,
            mem: 0x2000,
        },
        RawCase {
            label: "straddles 32-bit MMIO hole [0xC000_0000, 0x1_0000_0000)",
            file_len: 0x1000,
            ranges: &ranges_6g,
            load: 0xbfff_f800,
            entry: 0xbfff_f800,
            mem: 0x2000,
        },
    ];

    for c in cases {
        let err = validate_raw_layout(c.file_len, c.ranges, c.load, c.entry, c.mem).unwrap_err();
        assert_eq!(
            err.kind(),
            io::ErrorKind::InvalidInput,
            "{}: {err}",
            c.label
        );
    }
}
