// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! V2 pairs framed machine state with packed boot RAM. V3 appends plugged
//! virtio-mem blocks in ascending `(slot, block)` order. V4 records a partial
//! vCPU grant and uses the corresponding RAM layout with or without virtio-mem.
//! V5 appends per-vCPU KVM nested virtualization state (`X86NestedState`).
//! V6 extends V5 with each x86 vCPU's optional guest shadow stack pointer
//! (SSP), present exactly when its CPUID advertises CET SHSTK.

use std::{
    fs::{File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    os::unix::fs::OpenOptionsExt,
    path::Path,
};

use vm_memory::{Bytes, GuestAddress, GuestAddressSpace};

use super::state::MachineState;
use crate::{
    Error, Result,
    config::MAX_VCPUS,
    hotplug::{BLOCK_SIZE, HotplugSnapshot, SLOT_SIZE},
    memory::GuestRam,
};

pub(super) const MAGIC: &[u8; 8] = b"BXLVMST1";
pub(crate) const VERSION_V2: u32 = 2;
pub(crate) const VERSION_V3: u32 = 3;
pub(crate) const VERSION_V4: u32 = 4;
pub(crate) const VERSION_V5: u32 = 5;
pub(crate) const VERSION_V6: u32 = 6;
pub(super) const HEADER_LEN: usize = 32;
pub(super) const CHUNK: usize = 1 << 20;
const SPARSE_WRITE_BLOCK: usize = 4 << 10;
// Bound allocation before decoding, with room for 64 vCPUs at the decoder's
// XSAVE, MSR and CPUID limits, including Postcard's varint overhead.
pub(super) const MAX_MACHINE_STATE_LEN: u64 = 32 << 20;

pub(super) struct Header {
    pub(super) version: u32,
    pub(super) vcpus: u32,
    pub(super) ram_len: u64,
    machine_len: u64,
}

impl Header {
    pub(super) fn read(reader: &mut impl Read) -> Result<Self> {
        let mut bytes = [0; HEADER_LEN];
        reader.read_exact(&mut bytes).map_err(Error::Snapshot)?;
        let version = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
        if &bytes[..8] != MAGIC
            || !matches!(
                version,
                VERSION_V2 | VERSION_V3 | VERSION_V4 | VERSION_V5 | VERSION_V6
            )
        {
            return Err(invalid_data("unknown snapshot magic or version"));
        }
        let header = Self {
            version,
            vcpus: u32::from_le_bytes(bytes[12..16].try_into().unwrap()),
            ram_len: u64::from_le_bytes(bytes[16..24].try_into().unwrap()),
            machine_len: u64::from_le_bytes(bytes[24..32].try_into().unwrap()),
        };
        if !(1..=u32::from(MAX_VCPUS)).contains(&header.vcpus) {
            return Err(invalid_data("invalid snapshot vCPU count"));
        }
        if header.ram_len == 0 {
            return Err(invalid_data("empty snapshot RAM"));
        }
        if !(1..=MAX_MACHINE_STATE_LEN).contains(&header.machine_len) {
            return Err(invalid_data("invalid machine state length"));
        }
        Ok(header)
    }

    pub(super) fn read_machine(&self, reader: &mut impl Read) -> Result<MachineState> {
        let mut bytes = vec![0; self.machine_len as usize];
        reader.read_exact(&mut bytes).map_err(Error::Snapshot)?;
        expect_eof(reader, "trailing bytes in snapshot state file")?;
        MachineState::decode(&bytes, self.vcpus, self.version)
    }
}

pub(super) fn expect_eof(reader: &mut impl Read, message: &'static str) -> Result<()> {
    match reader.read_exact(&mut [0]) {
        Ok(()) => Err(invalid_data(message)),
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => Ok(()),
        Err(error) => Err(Error::Snapshot(error)),
    }
}

fn invalid_data(message: &'static str) -> Error {
    Error::Snapshot(io::Error::new(io::ErrorKind::InvalidData, message))
}

enum MemorySink<'a> {
    #[cfg(test)]
    Stream(&'a mut dyn Write),
    SparseFile {
        file: &'a mut File,
        logical_pos: u64,
        file_pos: u64,
    },
}

impl MemorySink<'_> {
    fn write_chunk(&mut self, chunk: &[u8]) -> Result<()> {
        match self {
            #[cfg(test)]
            Self::Stream(writer) => writer.write_all(chunk).map_err(Error::Snapshot),
            Self::SparseFile {
                file,
                logical_pos,
                file_pos,
            } => write_sparse_chunk(file, logical_pos, file_pos, chunk).map_err(Error::Snapshot),
        }
    }

    fn finish(self) -> Result<()> {
        match self {
            #[cfg(test)]
            Self::Stream(writer) => writer.flush().map_err(Error::Snapshot),
            Self::SparseFile {
                file,
                logical_pos,
                file_pos,
            } => {
                if file_pos != logical_pos {
                    file.set_len(logical_pos).map_err(Error::Snapshot)?;
                }
                file.flush().map_err(Error::Snapshot)
            }
        }
    }
}

fn write_sparse_chunk(
    file: &mut File,
    logical_pos: &mut u64,
    file_pos: &mut u64,
    chunk: &[u8],
) -> io::Result<()> {
    let flush_run =
        |file: &mut File, file_pos: &mut u64, target: u64, data: &[u8]| -> io::Result<()> {
            if *file_pos != target {
                file.seek(SeekFrom::Start(target))?;
                *file_pos = target;
            }
            file.write_all(data)?;
            *file_pos += data.len() as u64;
            Ok(())
        };

    let mut off = 0usize;
    let mut run_start: Option<usize> = None;
    while off < chunk.len() {
        let block_end = (off + SPARSE_WRITE_BLOCK).min(chunk.len());
        if crate::memory::is_all_zero(&chunk[off..block_end]) {
            if let Some(start) = run_start.take() {
                flush_run(
                    file,
                    file_pos,
                    *logical_pos + start as u64,
                    &chunk[start..off],
                )?;
            }
        } else if run_start.is_none() {
            run_start = Some(off);
        }
        off = block_end;
    }
    if let Some(start) = run_start {
        flush_run(file, file_pos, *logical_pos + start as u64, &chunk[start..])?;
    }
    *logical_pos += chunk.len() as u64;
    Ok(())
}

#[cfg(test)]
pub(crate) fn write_to(
    state_writer: &mut dyn Write,
    memory_writer: &mut dyn Write,
    count: u32,
    version: u32,
    machine: &[u8],
    ram: &GuestRam,
    hotplug: Option<&HotplugSnapshot>,
) -> Result<()> {
    write_to_sink(
        state_writer,
        MemorySink::Stream(memory_writer),
        count,
        version,
        machine,
        ram,
        hotplug,
    )
}

/// Writes snapshot state and sparsely writes guest memory to a newly created
/// file, leaving all-zero 4 KiB blocks as holes while preserving exact logical
/// file length via `set_len`.
pub(crate) fn write_to_file(
    state_writer: &mut dyn Write,
    memory_file: &mut File,
    count: u32,
    version: u32,
    machine: &[u8],
    ram: &GuestRam,
    hotplug: Option<&HotplugSnapshot>,
) -> Result<()> {
    write_to_sink(
        state_writer,
        MemorySink::SparseFile {
            file: memory_file,
            logical_pos: 0,
            file_pos: 0,
        },
        count,
        version,
        machine,
        ram,
        hotplug,
    )
}

fn write_to_sink(
    state_writer: &mut dyn Write,
    mut memory_sink: MemorySink<'_>,
    count: u32,
    version: u32,
    machine: &[u8],
    ram: &GuestRam,
    hotplug: Option<&HotplugSnapshot>,
) -> Result<()> {
    let header = Header {
        version,
        vcpus: count,
        ram_len: ram.ranges().map(|(_, size)| size as u64).sum(),
        machine_len: machine.len() as u64,
    };
    let mut bytes = [0; HEADER_LEN];
    bytes[..8].copy_from_slice(MAGIC);
    bytes[8..12].copy_from_slice(&header.version.to_le_bytes());
    bytes[12..16].copy_from_slice(&header.vcpus.to_le_bytes());
    bytes[16..24].copy_from_slice(&header.ram_len.to_le_bytes());
    bytes[24..32].copy_from_slice(&header.machine_len.to_le_bytes());
    state_writer.write_all(&bytes).map_err(Error::Snapshot)?;
    state_writer.write_all(machine).map_err(Error::Snapshot)?;
    let mut buffer = vec![0; CHUNK];
    for (start, size) in ram.ranges() {
        for offset in (0..size).step_by(CHUNK) {
            let chunk = &mut buffer[..CHUNK.min(size - offset)];
            ram.boot_memory()
                .read_slice(chunk, GuestAddress(start.0 + offset as u64))
                .map_err(|source| Error::Snapshot(io::Error::other(source)))?;
            memory_sink.write_chunk(chunk)?;
        }
    }
    if let Some(hp) = hotplug {
        let view = ram.memory().memory();
        for (slot_idx, &bitmap) in hp.slot_bitmaps.iter().enumerate() {
            let mut bits = bitmap;
            while bits != 0 {
                let bit = bits.trailing_zeros() as usize;
                bits &= bits - 1;
                let gpa = hp.base + slot_idx as u64 * SLOT_SIZE + bit as u64 * BLOCK_SIZE;
                for offset in (0..BLOCK_SIZE).step_by(CHUNK) {
                    view.read_slice(&mut buffer, GuestAddress(gpa + offset))
                        .map_err(|source| Error::Snapshot(io::Error::other(source)))?;
                    memory_sink.write_chunk(&buffer)?;
                }
            }
        }
    }
    state_writer.flush().map_err(Error::Snapshot)?;
    memory_sink.finish()
}

pub(crate) fn create_new_file(path: &Path) -> Result<File> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(Error::Snapshot)
}

#[cfg(test)]
#[path = "../../tests/snapshot/image.rs"]
pub(super) mod tests;
