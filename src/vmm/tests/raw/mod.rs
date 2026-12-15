// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! Unit tests for flat x86_64 raw kernel validation and loading.

use std::io::{self, Cursor};

use vm_memory::{Bytes, GuestAddress};

use super::load_raw;
use crate::memory::{GuestRam, X86_LAYOUT};

#[test]
fn loads_raw_binary_and_preserves_zero_bss_bounds() {
    let ranges = X86_LAYOUT.ranges(4 << 20).unwrap();
    let ram = GuestRam::new(&ranges).unwrap();
    let payload = b"RAWKERNEL_BYTES!";
    let load_address = 0x10_0000;
    let entry_address = 0x10_0004;
    let memory_size = 0x4000;

    let loaded = load_raw(
        ram.boot_memory().as_ref(),
        &mut Cursor::new(payload.as_slice()),
        &ranges,
        load_address,
        entry_address,
        memory_size,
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

    let ram = GuestRam::new(&ranges_4m).unwrap();
    let start = 0x10_0000;
    let high = u64::MAX - 0x100;
    for (len, load, entry, size, ranges) in [
        (0, start, start, 0x1000, &ranges_4m),
        (0x2000, start, start, 0x1000, &ranges_4m),
        (0x1000, high, high, 0x1000, &ranges_4m),
        (0x1000, start, start - 1, 0x2000, &ranges_4m),
        (0x1000, start, start + 0x1000, 0x2000, &ranges_4m),
        (0x1000, 0x9_f000, 0x9_f000, 0x1000, &ranges_4m),
        (0x1000, 0x3f_f800, 0x3f_f800, 0x2000, &ranges_4m),
        (0x1000, 0xbfff_f800, 0xbfff_f800, 0x2000, &ranges_6g),
    ] {
        let mut file = Cursor::new(vec![1; len]);
        let err = load_raw(
            ram.boot_memory().as_ref(),
            &mut file,
            ranges,
            load,
            entry,
            size,
        )
        .unwrap_err();
        assert_eq!(
            err.kind(),
            io::ErrorKind::InvalidInput,
            "{load:#x} {entry:#x}: {err}"
        );
    }
}
