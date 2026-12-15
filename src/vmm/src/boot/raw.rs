// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! Loads flat x86_64 raw kernel binaries with explicit 64-bit boot layout.

use std::io::{self, Seek, SeekFrom};
use vm_memory::{Bytes, GuestAddress, GuestMemoryBackend, ReadVolatile};

use super::elf::LoadedKernel;
use crate::x86_boot_layout::validate_kernel_span;

pub(super) fn load_raw(
    ram: &impl GuestMemoryBackend,
    reader: &mut (impl ReadVolatile + Seek),
    ranges: &[(GuestAddress, usize)],
    start: u64,
    entry: u64,
    memory_size: u64,
) -> io::Result<LoadedKernel> {
    let file_len = reader.seek(SeekFrom::End(0))?;
    let invalid = |msg: &str| io::Error::new(io::ErrorKind::InvalidInput, msg);
    if file_len == 0 || file_len > memory_size {
        return Err(invalid(
            "raw kernel must be nonempty and fit in memory_size",
        ));
    }
    let end = start
        .checked_add(memory_size)
        .ok_or_else(|| invalid("raw kernel span overflows"))?;
    if entry < start || entry - start >= file_len {
        return Err(invalid("raw kernel entry_address outside file data"));
    }
    validate_kernel_span(ranges, start, end)?;
    reader.rewind()?;
    ram.read_exact_volatile_from(GuestAddress(start), reader, file_len as usize)
        .map_err(io::Error::other)?;
    Ok(LoadedKernel { start, entry, end })
}

#[cfg(test)]
#[path = "../../tests/raw/mod.rs"]
mod tests;
