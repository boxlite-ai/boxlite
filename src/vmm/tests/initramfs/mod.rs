// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! Initramfs placement, read back from guest RAM that starts out filled with
//! `0xff`, so every byte checked was written by `load_initramfs`.

use std::io;

use vm_memory::{Bytes, GuestAddress};

use super::load_initramfs;
use crate::memory::GuestMemoryMmap;

const RAM_SIZE: usize = 4 << 20;
const HIGH_RAM_SIZE: usize = 4096;
const RAM_RANGES: [(GuestAddress, usize); 2] = [
    (GuestAddress(0), RAM_SIZE),
    (GuestAddress(1 << 32), HIGH_RAM_SIZE),
];

fn ram() -> GuestMemoryMmap {
    let ram = GuestMemoryMmap::from_ranges(&RAM_RANGES).unwrap();
    ram.write_slice(&vec![0xff; RAM_SIZE], GuestAddress(0))
        .unwrap();
    ram.write_slice(&vec![0xff; HIGH_RAM_SIZE], GuestAddress(1 << 32))
        .unwrap();
    ram
}

/// An archive of `size` bytes with a repeating pattern.
fn archive(size: usize) -> Vec<u8> {
    (0..size).map(|index| index as u8).collect()
}

fn read(ram: &GuestMemoryMmap, address: u64, len: usize) -> Vec<u8> {
    let mut bytes = vec![0; len];
    ram.read_slice(&mut bytes, GuestAddress(address)).unwrap();
    bytes
}

#[test]
fn places_the_archive_in_the_top_page_aligned_slot() {
    let ram = ram();
    let archive = archive(5000);

    let start = load_initramfs(&ram, &RAM_RANGES, &mut &archive[..], archive.len()).unwrap();

    // 4 MiB minus 5000 bytes, rounded down to a page.
    assert_eq!(start, GuestAddress(0x3f_e000));
    assert_eq!(read(&ram, start.0, archive.len()), archive);
    assert_eq!(
        read(&ram, start.0 - 1, 1),
        [0xff],
        "nothing below the start"
    );
}

#[test]
fn fits_an_archive_that_fills_the_ram_region() {
    let ram = ram();

    let start = load_initramfs(&ram, &RAM_RANGES, &mut &archive(RAM_SIZE)[..], RAM_SIZE).unwrap();
    assert_eq!(start, GuestAddress(0));
}

#[test]
fn refuses_an_empty_or_oversized_archive_before_writing() {
    let ram = ram();
    // Empty, and one byte larger than the region.
    for size in [0, RAM_SIZE + 1] {
        let error = load_initramfs(&ram, &RAM_RANGES, &mut &archive(size)[..], size).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{size} bytes");
    }
    assert!(
        read(&ram, 0, RAM_SIZE).iter().all(|&byte| byte == 0xff),
        "RAM untouched"
    );
}

#[test]
fn checked_load_rejects_kernel_overlap_and_low_ram_before_writing() {
    let ram = ram();
    // 4 MiB RAM: a 5000-byte archive lands at [0x3f_e000, 0x3f_f388).
    let archive = archive(5000);
    let err = super::load_initramfs_checked(
        &ram,
        &RAM_RANGES,
        (0x10_0000, 0x3f_e001),
        &mut &archive[..],
        archive.len(),
    )
    .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    assert!(
        read(&ram, 0, RAM_SIZE).iter().all(|&byte| byte == 0xff),
        "RAM untouched on kernel overlap"
    );

    // An archive that reaches below HIGH_RAM_START (0x10_0000) is also rejected.
    let huge = archive_sized(RAM_SIZE - 0x8_0000);
    let err = super::load_initramfs_checked(&ram, &RAM_RANGES, (0, 0), &mut &huge[..], huge.len())
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    assert!(
        read(&ram, 0, RAM_SIZE).iter().all(|&byte| byte == 0xff),
        "RAM untouched on low-RAM overlap"
    );
}

fn archive_sized(size: usize) -> Vec<u8> {
    vec![0xab; size]
}
