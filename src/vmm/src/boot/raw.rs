// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! Loads flat x86_64 raw kernel binaries with explicit 64-bit boot layout.

use std::{
    fs::File,
    io::{self, ErrorKind, Read, Seek, SeekFrom},
};
use vm_memory::{Bytes, GuestAddress, GuestMemoryBackend, ReadVolatile};

use crate::{
    boot::elf::LoadedKernel,
    x86_boot_layout::{HIGH_RAM_START, validate_kernel_span},
};

pub(crate) struct PreflightedRaw {
    pub file: File,
    pub load_address: u64,
    pub entry_address: u64,
    pub memory_size: u64,
    pub file_size: usize,
}

pub(crate) fn validate_raw_layout(
    file_len: u64,
    ranges: &[(GuestAddress, usize)],
    load_address: u64,
    entry_address: u64,
    memory_size: u64,
) -> io::Result<usize> {
    let invalid = |msg: &str| io::Error::new(ErrorKind::InvalidInput, msg);
    if file_len == 0 {
        return Err(invalid("raw kernel image is empty"));
    }
    if memory_size < file_len {
        return Err(invalid("raw kernel memory_size is smaller than file size"));
    }
    if load_address < HIGH_RAM_START {
        return Err(invalid("raw kernel load_address must be at least 0x100000"));
    }
    let end = load_address
        .checked_add(memory_size)
        .ok_or_else(|| invalid("raw kernel span overflows u64"))?;
    let file_end = load_address
        .checked_add(file_len)
        .ok_or_else(|| invalid("raw kernel file end overflows u64"))?;
    if entry_address < load_address || entry_address >= file_end {
        return Err(invalid(
            "raw kernel entry_address outside [load_address, load_address + file_len)",
        ));
    }
    validate_kernel_span(ranges, load_address, end)?;
    usize::try_from(file_len).map_err(|_| invalid("raw kernel exceeds host address space"))
}

pub(crate) fn preflight_raw(
    file: File,
    ranges: &[(GuestAddress, usize)],
    load_address: u64,
    entry_address: u64,
    memory_size: u64,
) -> io::Result<PreflightedRaw> {
    let file_size = validate_raw_layout(
        file.metadata()?.len(),
        ranges,
        load_address,
        entry_address,
        memory_size,
    )?;
    Ok(PreflightedRaw {
        file,
        load_address,
        entry_address,
        memory_size,
        file_size,
    })
}

pub(crate) fn load_raw<M: GuestMemoryBackend, R: Read + ReadVolatile + Seek>(
    ram: &M,
    reader: &mut R,
    load_address: u64,
    entry_address: u64,
    memory_size: u64,
    file_size: usize,
) -> io::Result<LoadedKernel> {
    reader.seek(SeekFrom::Start(0))?;
    ram.read_exact_volatile_from(GuestAddress(load_address), reader, file_size)
        .map_err(io::Error::other)?;
    let mut extra = [0u8; 1];
    if reader.read(&mut extra)? != 0 {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "raw kernel grew while loading",
        ));
    }
    let end = load_address
        .checked_add(memory_size)
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "raw kernel span overflows u64"))?;
    Ok(LoadedKernel {
        entry: entry_address,
        start: load_address,
        end,
    })
}

#[cfg(test)]
#[path = "../../tests/raw/mod.rs"]
mod tests;
