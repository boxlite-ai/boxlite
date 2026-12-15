// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! Unit tests for gzip/bzip2/zstd ELF64 kernel decompression.

use std::io::{self, Cursor};

use super::{SCAN_CHUNK, decompress_elf};
use crate::KernelFormat;
use crate::boot::{elf::tests::fixture, tests::images};

#[test]
fn decodes_one_stream_at_zero_across_chunks_and_beyond_the_auto_probe() {
    let elf = fixture();
    let (gz, bz2, zst) = images::compress(&elf);
    for (format, bytes) in [
        (KernelFormat::ImageGz, gz),
        (KernelFormat::ImageBz2, bz2),
        (KernelFormat::ImageZstd, zst),
    ] {
        for offset in [
            0,
            SCAN_CHUNK - 1,
            SCAN_CHUNK - 2,
            SCAN_CHUNK - 3,
            1024 * 1024 + 1,
        ] {
            let mut blob = vec![0x90; offset];
            blob.extend_from_slice(&bytes);
            blob.extend_from_slice(&bytes);
            blob.extend_from_slice(b"trailer");
            let decoded = decompress_elf(&mut Cursor::new(blob), format).unwrap();
            assert_eq!(decoded, elf, "{format:?} at {offset}");
        }
    }
}

#[test]
fn rejects_missing_or_corrupt_first_stream_even_if_a_valid_stream_follows() {
    let (gz, bz2, zst) = images::compress(&fixture());
    for (format, corrupt, valid) in [
        (KernelFormat::ImageGz, &b"\x1f\x8b\x08\xff"[..], gz),
        (KernelFormat::ImageBz2, &b"BZh9invalid"[..], bz2),
        (
            KernelFormat::ImageZstd,
            &b"\x28\xb5\x2f\xfd\xff\xff\xff"[..],
            zst,
        ),
    ] {
        let err = decompress_elf(&mut Cursor::new(vec![0; SCAN_CHUNK + 1]), format).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        let mut blob = corrupt.to_vec();
        blob.extend_from_slice(&valid);
        assert!(
            decompress_elf(&mut Cursor::new(blob), format).is_err(),
            "{format:?}"
        );
    }
}
