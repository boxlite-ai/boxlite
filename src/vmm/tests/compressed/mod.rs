// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! Unit tests for bounded compressed ELF64 kernel decompression.

use std::io::{self, Cursor, Write};

use super::{
    Compression, HEADER_SCAN_LIMIT, MAX_DECOMPRESSED_KERNEL_BYTES, decompress_elf,
    decompress_elf_with_limit,
};
use crate::boot::elf::tests::fixture;

fn compress(kind: Compression, payload: &[u8]) -> Vec<u8> {
    match kind {
        Compression::Gzip => {
            let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
            enc.write_all(payload).unwrap();
            enc.finish().unwrap()
        }
        Compression::Bzip2 => {
            let mut enc = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::fast());
            enc.write_all(payload).unwrap();
            enc.finish().unwrap()
        }
        Compression::Zstd => zstd::stream::encode_all(payload, 1).unwrap(),
    }
}

fn stray_magic(kind: Compression) -> &'static [u8] {
    match kind {
        Compression::Gzip => &[0x1f, 0x8b, 0x08, 0xde, 0xad, 0xbe, 0xef],
        Compression::Bzip2 => b"BZh9not-valid-bzip2",
        Compression::Zstd => &[0x28, 0xb5, 0x2f, 0xfd, 0xff, 0xff, 0xff],
    }
}

#[test]
fn decompresses_valid_elf_for_all_three_formats() {
    let elf = fixture();
    for kind in [Compression::Gzip, Compression::Bzip2, Compression::Zstd] {
        let compressed = compress(kind, &elf);
        let decoded = decompress_elf(&mut Cursor::new(&compressed), kind).unwrap();
        assert_eq!(decoded, elf, "{kind:?}");
    }
}

#[test]
fn skips_boot_stub_with_false_positive_magic_and_ignores_trailing_bytes() {
    let elf = fixture();
    for kind in [Compression::Gzip, Compression::Bzip2, Compression::Zstd] {
        let mut blob = vec![0x90; 128];
        blob.extend_from_slice(stray_magic(kind));
        blob.extend_from_slice(&[0x00; 64]);
        blob.extend_from_slice(&compress(kind, &elf));
        blob.extend_from_slice(b"TRAILING-PIGGYDATA-BYTES-0123456789");

        let decoded = decompress_elf(&mut Cursor::new(&blob), kind).unwrap();
        assert_eq!(decoded, elf, "{kind:?}");
    }
}

#[test]
fn rejects_payload_starting_at_or_past_header_scan_limit() {
    let elf = fixture();
    for kind in [Compression::Gzip, Compression::Bzip2, Compression::Zstd] {
        let mut blob = vec![0u8; HEADER_SCAN_LIMIT];
        blob.extend_from_slice(&compress(kind, &elf));

        let err = decompress_elf(&mut Cursor::new(&blob), kind).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{kind:?}");
    }
}

#[test]
fn rejects_corrupt_streams_with_invalid_data() {
    for kind in [Compression::Gzip, Compression::Bzip2, Compression::Zstd] {
        let err = decompress_elf(&mut Cursor::new(stray_magic(kind)), kind).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{kind:?}");
    }
}

#[test]
fn rejects_decompressed_output_exceeding_limit_without_oom() {
    assert_eq!(MAX_DECOMPRESSED_KERNEL_BYTES, 256 * 1024 * 1024);
    let mut big = b"\x7fELF".to_vec();
    big.resize(8192, 0x41);
    for kind in [Compression::Gzip, Compression::Bzip2, Compression::Zstd] {
        let compressed = compress(kind, &big);
        let err = decompress_elf_with_limit(&mut Cursor::new(&compressed), kind, 4096).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{kind:?}");
    }
}

#[test]
fn rejects_zstd_oversized_window_descriptor() {
    // Valid zstd frame header with Single_Segment=0, Window_Descriptor=0xa8 (windowLog=31 = 2 GiB > 128 MiB cap).
    let crafted = [
        0x28, 0xb5, 0x2f, 0xfd, 0x00, 0xa8, 0x21, 0x00, 0x00, 0x7f, b'E', b'L', b'F',
    ];
    let err = decompress_elf(&mut Cursor::new(&crafted), Compression::Zstd).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
}

#[test]
fn accepts_four_byte_magic_starting_at_last_byte_of_header_scan_limit() {
    let elf = fixture();
    for kind in [Compression::Bzip2, Compression::Zstd] {
        let mut blob = vec![0u8; HEADER_SCAN_LIMIT - 1];
        blob.extend_from_slice(&compress(kind, &elf));
        let decoded = decompress_elf(&mut Cursor::new(&blob), kind).unwrap();
        assert_eq!(decoded, elf, "{kind:?}");
    }
}

#[test]
fn earlier_oversized_non_elf_stream_is_rejected_at_four_bytes_and_later_elf_succeeds() {
    let elf = fixture();
    let non_elf_big = vec![b'X'; 8192];
    for kind in [Compression::Gzip, Compression::Bzip2, Compression::Zstd] {
        let mut blob = compress(kind, &non_elf_big);
        blob.extend_from_slice(&compress(kind, &elf));
        // Limit is smaller than non_elf_big (8192) but larger than elf (~516 bytes).
        let decoded = decompress_elf_with_limit(&mut Cursor::new(&blob), kind, 4096).unwrap();
        assert_eq!(decoded, elf, "{kind:?}");
    }
}
