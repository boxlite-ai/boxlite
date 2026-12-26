// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! Places the initramfs in a page-aligned slot at the top of the low RAM
//! range containing guest address 0, even when RAM exists above 4 GiB.
//! The 64-bit boot protocol's `ramdisk_image` and `ramdisk_size` fields in
//! `boot_params` are 32 bits wide.
//!
//! [`crate::x86_boot_layout::initramfs_slot`] validates the aligned slot before
//! any bytes are written to guest RAM, keeping it at or above
//! [`crate::x86_boot_layout::HIGH_RAM_START`], disjoint from the loaded kernel
//! interval, and within the 32-bit `boot_params` fields.

use std::io;

use vm_memory::{Bytes, GuestAddress, GuestMemoryBackend, ReadVolatile};

/// Reads `size` bytes of `image` into the top page-aligned slot of the RAM
/// region at 0 and returns its start.
///
/// Fails with `InvalidInput`, writing nothing, if that region is missing, if
/// `size` is zero or larger than the region, if the aligned slot would enter
/// reserved low memory or overlap the half-open `kernel` interval, or if the
/// slot exceeds the 32-bit `boot_params` ramdisk fields.
pub(crate) fn load_initramfs<M, R>(
    ram: &M,
    ranges: &[(GuestAddress, usize)],
    kernel: (u64, u64),
    image: &mut R,
    size: usize,
) -> io::Result<GuestAddress>
where
    M: GuestMemoryBackend,
    R: ReadVolatile,
{
    let start = crate::x86_boot_layout::initramfs_slot(ranges, kernel, size)?;
    ram.read_exact_volatile_from(start, image, size)
        .map_err(io::Error::other)?;
    Ok(start)
}

/// Copies `bytes` into the top page-aligned slot of the RAM region at 0 and
/// returns its start, preserving all [`load_initramfs`] validation checks.
pub(crate) fn load_initramfs_bytes<M>(
    ram: &M,
    ranges: &[(GuestAddress, usize)],
    kernel: (u64, u64),
    bytes: &[u8],
) -> io::Result<GuestAddress>
where
    M: GuestMemoryBackend,
{
    let mut slice = bytes;
    load_initramfs(ram, ranges, kernel, &mut slice, bytes.len())
}

#[cfg(test)]
#[path = "../../tests/initramfs/mod.rs"]
mod tests;
