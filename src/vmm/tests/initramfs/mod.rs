// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! Initramfs placement, read back from guest RAM that starts out filled with
//! `0xff`, so every byte checked was written by `load_initramfs`.

use std::io;

use vm_memory::{Bytes, GuestAddress};

use super::{load_initramfs, load_initramfs_bytes};
use crate::{memory::GuestMemoryMmap, x86_boot_layout::HIGH_RAM_START};

const RAM_SIZE: usize = 4 << 20;
const HIGH_RAM_SIZE: usize = 4096;
const KERNEL: (u64, u64) = (0x10_0000, 0x20_0000);
const RAM_RANGES: [(GuestAddress, usize); 2] = [
    (GuestAddress(0), RAM_SIZE),
    (GuestAddress(1 << 32), HIGH_RAM_SIZE),
];

fn make_ram() -> GuestMemoryMmap {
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
    let ram = make_ram();
    let archive = archive(5000);

    let start =
        load_initramfs(&ram, &RAM_RANGES, KERNEL, &mut &archive[..], archive.len()).unwrap();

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
fn places_the_archive_adjacent_to_kernel_end_and_high_ram_start() {
    let ram = make_ram();
    let beside_kernel = archive(0x20_0000);
    let start = load_initramfs(
        &ram,
        &RAM_RANGES,
        KERNEL,
        &mut &beside_kernel[..],
        beside_kernel.len(),
    )
    .unwrap();
    assert_eq!(start, GuestAddress(KERNEL.1));
    assert_eq!(read(&ram, start.0, beside_kernel.len()), beside_kernel);
    assert_eq!(read(&ram, start.0 - 1, 1), [0xff]);

    let ram = make_ram();
    let beside_low_mem = archive(RAM_SIZE - HIGH_RAM_START as usize);
    let start = load_initramfs(
        &ram,
        &RAM_RANGES,
        (0, 0),
        &mut &beside_low_mem[..],
        beside_low_mem.len(),
    )
    .unwrap();
    assert_eq!(start, GuestAddress(HIGH_RAM_START));
    assert_eq!(read(&ram, start.0, beside_low_mem.len()), beside_low_mem);
    assert_eq!(read(&ram, start.0 - 1, 1), [0xff]);
}

#[test]
fn refuses_an_empty_or_oversized_archive_before_writing() {
    let ram = make_ram();
    // Empty, and one byte larger than the region.
    for size in [0, RAM_SIZE + 1] {
        let error =
            load_initramfs(&ram, &RAM_RANGES, KERNEL, &mut &archive(size)[..], size).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{size} bytes");
    }
    assert!(
        read(&ram, 0, RAM_SIZE).iter().all(|&byte| byte == 0xff),
        "RAM untouched"
    );
}

#[test]
fn refuses_an_archive_overlapping_kernel_before_writing() {
    let ram = make_ram();
    // Direct overlap, and a 4 KiB downward page-alignment overlap (len - 5000 = 0x3f_ec78
    // is above kernel.end 0x3f_e800, but page alignment moves start to 0x3f_e000).
    for (kernel, size) in [(KERNEL, 0x20_0001), ((0x10_0000, 0x3f_e800), 5000)] {
        let error =
            load_initramfs(&ram, &RAM_RANGES, kernel, &mut &archive(size)[..], size).unwrap_err();
        assert_eq!(
            error.kind(),
            io::ErrorKind::InvalidInput,
            "kernel {kernel:#x?}, {size} bytes"
        );
    }
    assert!(
        read(&ram, 0, RAM_SIZE).iter().all(|&byte| byte == 0xff),
        "RAM untouched"
    );
}

#[test]
fn refuses_an_archive_overlapping_reserved_low_memory_before_writing() {
    let ram = make_ram();
    for size in [RAM_SIZE - HIGH_RAM_START as usize + 1, RAM_SIZE] {
        let error =
            load_initramfs(&ram, &RAM_RANGES, (0, 0), &mut &archive(size)[..], size).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{size:#x} bytes");
    }
    assert!(
        read(&ram, 0, RAM_SIZE).iter().all(|&byte| byte == 0xff),
        "RAM untouched"
    );
}

#[test]
fn places_the_archive_when_kernel_is_above_four_gib() {
    let ram = make_ram();
    let archive = archive(5000);
    let high_kernel = (1 << 32, (1 << 32) + HIGH_RAM_SIZE as u64);

    let start = load_initramfs(
        &ram,
        &RAM_RANGES,
        high_kernel,
        &mut &archive[..],
        archive.len(),
    )
    .unwrap();

    assert_eq!(start, GuestAddress(0x3f_e000));
    assert_eq!(read(&ram, start.0, archive.len()), archive);
}

#[test]
fn load_initramfs_bytes_places_archive_and_preserves_slot_checks() {
    let ram = make_ram();
    let archive = archive(5000);

    let start = load_initramfs_bytes(&ram, &RAM_RANGES, KERNEL, &archive).unwrap();
    assert_eq!(start, GuestAddress(0x3f_e000));
    assert_eq!(read(&ram, start.0, archive.len()), archive);
    assert_eq!(read(&ram, start.0 - 1, 1), [0xff]);

    let clean = make_ram();
    // Empty slice, kernel overlap, reserved low memory overlap, and >32-bit boot_params start.
    let over_u32 = [(GuestAddress(0), (1usize << 32) + 4096)];
    for (ranges, kernel, bytes) in [
        (&RAM_RANGES[..], KERNEL, &[][..]),
        (&RAM_RANGES[..], (0x10_0000, 0x3f_e800), &archive[..]),
        (
            &RAM_RANGES[..],
            (0, 0),
            &self::archive(RAM_SIZE - HIGH_RAM_START as usize + 1)[..],
        ),
        (&over_u32[..], (0, 0), &[1u8][..]),
    ] {
        let error = load_initramfs_bytes(&clean, ranges, kernel, bytes).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }
    assert!(
        read(&clean, 0, RAM_SIZE).iter().all(|&byte| byte == 0xff),
        "RAM untouched"
    );
}
