// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! Bounded decompression of embedded gzip/bzip2/zstd ELF64 kernel payloads.

use std::io::{self, ErrorKind, Read, Seek, SeekFrom};

pub(crate) const HEADER_SCAN_LIMIT: usize = 1024 * 1024;
pub(crate) const MAX_MAGIC_CANDIDATES: usize = 8;
pub(crate) const MAX_DECOMPRESSED_KERNEL_BYTES: usize = 256 * 1024 * 1024;
pub(crate) const ZSTD_WINDOW_LOG_MAX: u32 = 27;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Compression {
    Gzip,
    Bzip2,
    Zstd,
}

pub(crate) fn decompress_elf<R: Read + Seek>(r: &mut R, kind: Compression) -> io::Result<Vec<u8>> {
    decompress_elf_with_limit(r, kind, MAX_DECOMPRESSED_KERNEL_BYTES)
}

pub(crate) fn decompress_elf_with_limit<R: Read + Seek>(
    reader: &mut R,
    kind: Compression,
    max_bytes: usize,
) -> io::Result<Vec<u8>> {
    reader.seek(SeekFrom::Start(0))?;
    let mut header = Vec::new();
    reader
        .by_ref()
        .take(HEADER_SCAN_LIMIT as u64 + 3)
        .read_to_end(&mut header)?;
    let offsets = magic_offsets(&header, kind);
    if offsets.is_empty() {
        return Err(invalid_data(
            "no compressed kernel header found within 1 MiB",
        ));
    }
    let mut last_err = invalid_data("no compressed ELF payload found");
    for offset in offsets {
        reader.seek(SeekFrom::Start(offset as u64))?;
        match decode_candidate(reader, kind, max_bytes) {
            Ok(bytes) => return Ok(bytes),
            Err((true, err)) => return Err(err),
            Err((false, err)) => last_err = err,
        }
    }
    Err(last_err)
}

fn decode_candidate<R: Read>(
    reader: &mut R,
    kind: Compression,
    max_bytes: usize,
) -> Result<Vec<u8>, (bool, io::Error)> {
    match kind {
        Compression::Gzip => read_elf_payload(flate2::read::GzDecoder::new(reader), max_bytes),
        Compression::Bzip2 => read_elf_payload(bzip2::read::BzDecoder::new(reader), max_bytes),
        Compression::Zstd => {
            let mut dec = zstd::stream::read::Decoder::new(reader)
                .map_err(|e| (false, invalid_data(e)))?
                .single_frame();
            dec.window_log_max(ZSTD_WINDOW_LOG_MAX)
                .map_err(|e| (false, invalid_data(e)))?;
            read_elf_payload(dec, max_bytes)
        }
    }
}

fn read_elf_payload(mut dec: impl Read, max_bytes: usize) -> Result<Vec<u8>, (bool, io::Error)> {
    if max_bytes < 4 {
        return Err((
            true,
            invalid_data(format!(
                "decompressed kernel exceeds {max_bytes} byte limit"
            )),
        ));
    }
    let mut out = Vec::new();
    dec.by_ref()
        .take(4)
        .read_to_end(&mut out)
        .map_err(|e| (false, invalid_data(e)))?;
    if out != b"\x7fELF" {
        return Err((
            false,
            invalid_data("decompressed payload is not an ELF image"),
        ));
    }
    let remaining = (max_bytes - 4) as u64 + 1;
    dec.by_ref()
        .take(remaining)
        .read_to_end(&mut out)
        .map_err(|e| (false, invalid_data(e)))?;
    if out.len() > max_bytes {
        return Err((
            true,
            invalid_data(format!(
                "decompressed kernel exceeds {max_bytes} byte limit"
            )),
        ));
    }
    Ok(out)
}

fn magic_offsets(header: &[u8], kind: Compression) -> Vec<usize> {
    let len = if kind == Compression::Gzip { 3 } else { 4 };
    header
        .windows(len)
        .enumerate()
        .take(HEADER_SCAN_LIMIT)
        .filter_map(|(i, w)| {
            let hit = match kind {
                Compression::Gzip => w == [0x1f, 0x8b, 0x08],
                Compression::Bzip2 => w[..3] == *b"BZh" && (b'1'..=b'9').contains(&w[3]),
                Compression::Zstd => w == [0x28, 0xb5, 0x2f, 0xfd],
            };
            hit.then_some(i)
        })
        .take(MAX_MAGIC_CANDIDATES)
        .collect()
}

fn invalid_data(msg: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, msg)
}

#[cfg(test)]
#[path = "../../tests/compressed/mod.rs"]
mod tests;
