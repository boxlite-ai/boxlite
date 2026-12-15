// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! Kernel fixtures shared by the VMM and Native Box boot tests.

use std::io::Write;

pub fn compress(elf: &[u8]) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let gz = {
        let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        enc.write_all(elf).unwrap();
        enc.finish().unwrap()
    };
    let bz2 = {
        let mut enc = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::fast());
        enc.write_all(elf).unwrap();
        enc.finish().unwrap()
    };
    let zst = zstd::stream::encode_all(elf, 1).unwrap();
    (gz, bz2, zst)
}

/// Flattens an ELF64 kernel's `PT_LOAD` segments into a contiguous raw image.
pub fn flatten_elf_to_raw(elf: &[u8]) -> (Vec<u8>, u64, u64, u64) {
    let entry = u64::from_le_bytes(elf[0x18..0x20].try_into().unwrap());
    let phoff = u64::from_le_bytes(elf[0x20..0x28].try_into().unwrap()) as usize;
    let phentsize = u16::from_le_bytes(elf[0x36..0x38].try_into().unwrap()) as usize;
    let phnum = u16::from_le_bytes(elf[0x38..0x3a].try_into().unwrap()) as usize;

    let mut segs = Vec::new();
    for i in 0..phnum {
        let ph = &elf[phoff + i * phentsize..phoff + (i + 1) * phentsize];
        if u32::from_le_bytes(ph[..4].try_into().unwrap()) != 1 {
            continue;
        }
        let offset = u64::from_le_bytes(ph[8..16].try_into().unwrap()) as usize;
        let paddr = u64::from_le_bytes(ph[24..32].try_into().unwrap());
        let filesz = u64::from_le_bytes(ph[32..40].try_into().unwrap()) as usize;
        let memsz = u64::from_le_bytes(ph[40..48].try_into().unwrap());
        if memsz > 0 {
            segs.push((paddr, offset, filesz, memsz));
        }
    }
    let min_paddr = segs.iter().map(|s| s.0).min().unwrap();
    let max_file_end = segs
        .iter()
        .filter(|s| s.2 > 0)
        .map(|s| s.0 + s.2 as u64)
        .max()
        .unwrap();
    let max_mem_end = segs.iter().map(|s| s.0 + s.3).max().unwrap();
    let mut flat = vec![0u8; (max_file_end - min_paddr) as usize];
    for (paddr, offset, filesz, _) in segs {
        if filesz > 0 {
            let dst = (paddr - min_paddr) as usize;
            flat[dst..dst + filesz].copy_from_slice(&elf[offset..offset + filesz]);
        }
    }
    (flat, min_paddr, entry, max_mem_end - min_paddr)
}
