// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! Decompression of gzip/bzip2/zstd ELF64 kernel images; `super::elf`
//! validates what they decode to.

use std::io::{self, ErrorKind, Read, Seek, SeekFrom};

use crate::KernelFormat;

/// Bytes read per pass while searching an image for its stream signature.
const SCAN_CHUNK: usize = 64 * 1024;

/// Decode only the first stream. Embedded kernels may have trailing data.
pub(super) fn decompress_elf<R: Read + Seek>(
    reader: &mut R,
    format: KernelFormat,
) -> io::Result<Vec<u8>> {
    let mut image = Vec::new();
    match format {
        KernelFormat::ImageGz => {
            seek_stream(reader, &[0x1f, 0x8b, 0x08])?;
            flate2::read::GzDecoder::new(reader).read_to_end(&mut image)?;
        }
        KernelFormat::ImageBz2 => {
            seek_stream(reader, b"BZh")?;
            bzip2::read::BzDecoder::new(reader).read_to_end(&mut image)?;
        }
        KernelFormat::ImageZstd => {
            seek_stream(reader, &[0x28, 0xb5, 0x2f, 0xfd])?;
            zstd::stream::read::Decoder::new(reader)?
                .single_frame()
                .read_to_end(&mut image)?;
        }
        _ => unreachable!("expected a compressed kernel"),
    }
    Ok(image)
}

fn seek_stream(reader: &mut (impl Read + Seek), magic: &[u8]) -> io::Result<()> {
    let mut buf = [0; SCAN_CHUNK];
    let mut kept = 0;
    loop {
        let read = reader.read(&mut buf[kept..])?;
        if read == 0 {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "missing kernel compression signature",
            ));
        }
        let len = kept + read;
        if let Some(pos) = buf[..len].windows(magic.len()).position(|w| w == magic) {
            reader.seek(SeekFrom::Current(-((len - pos) as i64)))?;
            return Ok(());
        }
        // A signature can straddle two reads.
        kept = len.min(magic.len() - 1);
        buf.copy_within(len - kept..len, 0);
    }
}

#[cfg(test)]
#[path = "../../tests/compressed/mod.rs"]
mod tests;
