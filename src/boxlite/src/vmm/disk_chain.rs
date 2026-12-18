//! Host-side disk backing chain validation and pre-opening.
//!
//! Opens a disk image and its backing chain top-to-bottom on the host before
//! passing the descriptors over `vmm.sock` via `SCM_RIGHTS`. Each layer is
//! opened with `O_NOFOLLOW | O_CLOEXEC | O_NONBLOCK`, verified to be a regular
//! file, and checked for cycles, depth limits, and valid QCOW2 headers.
//!
//! `O_NOFOLLOW` protects the opened leaf path component (not ancestor
//! directories), and backing paths may be absolute or contain `..`. This
//! contract is intended for trusted host-managed disk chains.

use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use super::DiskFormat;
use super::vmm_socket::MAX_ANCILLARY_FDS;

const QCOW2_MAGIC: u32 = 0x5146_49fb;
const QCOW2_V2_HEADER_LEN: usize = 72;
const QCOW2_V3_HEADER_LEN: usize = 104;
const QCOW2_MIN_CLUSTER_BITS: u32 = 9;
const QCOW2_MAX_CLUSTER_BITS: u32 = 21;
const QCOW2_INCOMPAT_EXTERNAL_DATA: u64 = 1 << 2;
const QCOW2_EXT_BACKING_FORMAT: u32 = 0xe279_2aca;
// Matches `imago` 0.2.6 backing filename limit (<= 1023 bytes).
const MAX_BACKING_FILE_SIZE: u32 = 1023;
const MAX_HEADER_EXTENSIONS_BYTES: u64 = 64 * 1024;
const MAX_BACKING_FORMAT_LEN: u32 = 64;

/// A validated, pre-opened disk layer chain ordered top-to-bottom.
pub(crate) struct OpenedDiskChain {
    pub(crate) files: Vec<File>,
    pub(crate) formats: Vec<DiskFormat>,
}

/// Opens `path` and every backing layer it references, returning descriptors
/// and formats ordered top-to-bottom.
pub(crate) fn open_disk_chain(
    path: &Path,
    format: DiskFormat,
    read_only: bool,
) -> io::Result<OpenedDiskChain> {
    let mut files = Vec::new();
    let mut formats = Vec::new();
    let mut seen = HashSet::new();
    let mut current_path = path.to_path_buf();
    let mut current_format = format;

    loop {
        let writable = files.is_empty() && !read_only;
        let file = OpenOptions::new()
            .read(true)
            .write(writable)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
            .open(&current_path)?;

        let meta = file.metadata()?;
        if !meta.file_type().is_file() {
            return Err(invalid_input(format!(
                "disk image {} is not a regular file",
                current_path.display()
            )));
        }
        if !seen.insert((meta.dev(), meta.ino())) {
            return Err(invalid_input(format!(
                "disk backing chain contains a cycle at {}",
                current_path.display()
            )));
        }

        let next = match current_format {
            DiskFormat::Raw => None,
            DiskFormat::Qcow2 => parse_qcow2_backing(&file, meta.len(), &current_path)?,
        };

        files.push(file);
        formats.push(current_format);

        match next {
            None => break,
            Some((next_path, next_format)) => {
                if files.len() >= MAX_ANCILLARY_FDS {
                    return Err(invalid_input(format!(
                        "disk backing chain exceeds maximum depth of {MAX_ANCILLARY_FDS}"
                    )));
                }
                current_path = next_path;
                current_format = next_format;
            }
        }
    }

    Ok(OpenedDiskChain { files, formats })
}

fn parse_qcow2_backing(
    file: &File,
    file_len: u64,
    current_path: &Path,
) -> io::Result<Option<(PathBuf, DiskFormat)>> {
    if file_len < QCOW2_V2_HEADER_LEN as u64 {
        return Err(invalid_input("qcow2 header is truncated"));
    }

    let mut header = [0u8; QCOW2_V3_HEADER_LEN];
    let prefix_len = (file_len as usize).min(QCOW2_V3_HEADER_LEN);
    read_exact_at(file, 0, &mut header[..prefix_len])?;

    let magic = u32::from_be_bytes(header[0..4].try_into().expect("four bytes"));
    if magic != QCOW2_MAGIC {
        return Err(invalid_input("invalid qcow2 magic"));
    }

    let version = u32::from_be_bytes(header[4..8].try_into().expect("four bytes"));
    let cluster_bits = u32::from_be_bytes(header[20..24].try_into().expect("four bytes"));
    if !(QCOW2_MIN_CLUSTER_BITS..=QCOW2_MAX_CLUSTER_BITS).contains(&cluster_bits) {
        return Err(invalid_input(format!(
            "invalid qcow2 cluster_bits {cluster_bits}"
        )));
    }
    let cluster_size = 1u64 << cluster_bits;

    let header_len: u64 = match version {
        2 => QCOW2_V2_HEADER_LEN as u64,
        3 => {
            if prefix_len < QCOW2_V3_HEADER_LEN {
                return Err(invalid_input("qcow2 v3 header is truncated"));
            }
            let header_length =
                u32::from_be_bytes(header[100..104].try_into().expect("four bytes"));
            if (header_length as usize) < QCOW2_V3_HEADER_LEN
                || header_length % 8 != 0
                || u64::from(header_length) > file_len
                || u64::from(header_length) > cluster_size
            {
                return Err(invalid_input("invalid qcow2 v3 header_length"));
            }
            let incompat = u64::from_be_bytes(header[72..80].try_into().expect("eight bytes"));
            if incompat & QCOW2_INCOMPAT_EXTERNAL_DATA != 0 {
                return Err(invalid_input("qcow2 external data files are not supported"));
            }
            if incompat != 0 {
                return Err(invalid_input(
                    "qcow2 image has unsupported incompatible features",
                ));
            }
            u64::from(header_length)
        }
        _ => {
            return Err(invalid_input(format!(
                "unsupported qcow2 version {version}"
            )));
        }
    };

    let backing_offset = u64::from_be_bytes(header[8..16].try_into().expect("eight bytes"));
    if backing_offset == 0 {
        return Ok(None);
    }
    if backing_offset < header_len {
        return Err(invalid_input("qcow2 backing_file_offset overlaps header"));
    }

    let backing_size = u32::from_be_bytes(header[16..20].try_into().expect("four bytes"));
    if backing_size == 0 || backing_size > MAX_BACKING_FILE_SIZE {
        return Err(invalid_input(format!(
            "invalid qcow2 backing_file_size {backing_size}"
        )));
    }
    let backing_end = backing_offset
        .checked_add(u64::from(backing_size))
        .ok_or_else(|| invalid_input("qcow2 backing file range overflow"))?;
    if backing_end > file_len || backing_end > cluster_size {
        return Err(invalid_input(
            "qcow2 backing file name extends past first cluster or EOF",
        ));
    }

    let mut name_bytes = vec![0u8; backing_size as usize];
    read_exact_at(file, backing_offset, &mut name_bytes)?;
    let backing_name = std::str::from_utf8(&name_bytes)
        .map_err(|_| invalid_input("qcow2 backing file path is not valid UTF-8"))?;
    if backing_name.is_empty() || backing_name.contains('\0') {
        return Err(invalid_input("qcow2 backing file path is empty or has NUL"));
    }

    let backing_format =
        parse_backing_format_extension(file, header_len, backing_offset, cluster_size, file_len)?;
    let backing_path = resolve_backing_path(current_path, Path::new(backing_name));
    Ok(Some((backing_path, backing_format)))
}

fn parse_backing_format_extension(
    file: &File,
    header_len: u64,
    backing_offset: u64,
    cluster_size: u64,
    file_len: u64,
) -> io::Result<DiskFormat> {
    let natural_end = file_len.min(backing_offset).min(cluster_size);
    let scan_budget_end = header_len.saturating_add(MAX_HEADER_EXTENSIONS_BYTES);
    let ext_limit = natural_end.min(scan_budget_end);
    let mut offset = header_len;
    let mut format: Option<DiskFormat> = None;
    let mut terminated = false;

    while offset < ext_limit {
        let hdr_end = offset
            .checked_add(8)
            .ok_or_else(|| invalid_input("qcow2 header extension offset overflow"))?;
        if hdr_end > ext_limit {
            if ext_limit < natural_end {
                return Err(invalid_input(
                    "qcow2 header extensions exceeded scan budget",
                ));
            }
            return Err(invalid_input("truncated qcow2 header extension"));
        }

        let mut ext_hdr = [0u8; 8];
        read_exact_at(file, offset, &mut ext_hdr)?;
        let ext_type = u32::from_be_bytes(ext_hdr[0..4].try_into().expect("four bytes"));
        let ext_len = u32::from_be_bytes(ext_hdr[4..8].try_into().expect("four bytes"));
        if ext_type == 0 {
            terminated = true;
            break;
        }

        let data_start = hdr_end;
        let data_end = data_start
            .checked_add(u64::from(ext_len))
            .ok_or_else(|| invalid_input("qcow2 header extension length overflow"))?;
        let padded_len = u64::from(ext_len)
            .checked_add(7)
            .map(|v| v & !7)
            .ok_or_else(|| invalid_input("qcow2 header extension alignment overflow"))?;
        let padded_end = data_start
            .checked_add(padded_len)
            .ok_or_else(|| invalid_input("qcow2 header extension offset overflow"))?;
        if data_end > ext_limit || padded_end > ext_limit {
            return Err(invalid_input(
                "qcow2 header extension exceeds allowed header bounds",
            ));
        }

        if ext_type == QCOW2_EXT_BACKING_FORMAT {
            if ext_len == 0 || ext_len > MAX_BACKING_FORMAT_LEN {
                return Err(invalid_input(
                    "invalid qcow2 backing_file_format extension length",
                ));
            }
            let mut fmt_bytes = vec![0u8; ext_len as usize];
            read_exact_at(file, data_start, &mut fmt_bytes)?;
            let parsed = match fmt_bytes.as_slice() {
                b"raw" => DiskFormat::Raw,
                b"qcow2" => DiskFormat::Qcow2,
                _ => return Err(invalid_input("unknown qcow2 backing_file_format")),
            };
            if let Some(prev) = format
                && prev != parsed
            {
                return Err(invalid_input(
                    "conflicting qcow2 backing_file_format extensions",
                ));
            }
            format = Some(parsed);
        }

        offset = padded_end;
    }

    if !terminated && ext_limit < natural_end {
        return Err(invalid_input(
            "qcow2 header extensions exceeded scan budget without terminator",
        ));
    }

    format
        .ok_or_else(|| invalid_input("qcow2 backing_file_format extension (0xe2792aca) is missing"))
}

fn resolve_backing_path(current_path: &Path, backing: &Path) -> PathBuf {
    if backing.is_absolute() {
        return backing.to_path_buf();
    }
    match current_path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(backing),
        _ => Path::new(".").join(backing),
    }
}

fn read_exact_at(file: &File, mut offset: u64, mut buf: &mut [u8]) -> io::Result<()> {
    while !buf.is_empty() {
        match file.read_at(buf, offset) {
            Ok(0) => {
                return Err(invalid_input("unexpected EOF while reading qcow2 header"));
            }
            Ok(n) => {
                offset = offset
                    .checked_add(n as u64)
                    .ok_or_else(|| invalid_input("qcow2 read offset overflow"))?;
                buf = &mut buf[n..];
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

fn invalid_input(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::unix::fs::symlink;

    struct Qcow2HeaderBuilder {
        version: u32,
        incompat: u64,
        backing: Option<String>,
        backing_size_override: Option<u32>,
        extensions: Vec<(u32, Vec<u8>)>,
        include_end_marker: bool,
    }

    impl Qcow2HeaderBuilder {
        fn v3() -> Self {
            Self {
                version: 3,
                incompat: 0,
                backing: None,
                backing_size_override: None,
                extensions: Vec::new(),
                include_end_marker: true,
            }
        }

        fn backing(mut self, path: impl Into<String>, format: Option<&str>) -> Self {
            self.backing = Some(path.into());
            if let Some(fmt) = format {
                self.extensions
                    .push((QCOW2_EXT_BACKING_FORMAT, fmt.as_bytes().to_vec()));
            }
            self
        }

        fn build(&self) -> Vec<u8> {
            let header_len = if self.version == 3 {
                QCOW2_V3_HEADER_LEN
            } else {
                QCOW2_V2_HEADER_LEN
            };
            let mut buf = vec![0u8; header_len];
            buf[0..4].copy_from_slice(&QCOW2_MAGIC.to_be_bytes());
            buf[4..8].copy_from_slice(&self.version.to_be_bytes());
            buf[20..24].copy_from_slice(&16u32.to_be_bytes()); // cluster_bits = 16
            buf[24..32].copy_from_slice(&(1024 * 1024u64).to_be_bytes()); // virtual size
            if self.version == 3 {
                buf[72..80].copy_from_slice(&self.incompat.to_be_bytes());
                buf[96..100].copy_from_slice(&4u32.to_be_bytes()); // refcount_order
                buf[100..104].copy_from_slice(&(header_len as u32).to_be_bytes());
            }

            for (ext_type, payload) in &self.extensions {
                buf.extend_from_slice(&ext_type.to_be_bytes());
                buf.extend_from_slice(&(payload.len() as u32).to_be_bytes());
                buf.extend_from_slice(payload);
                let pad = (8 - (payload.len() % 8)) % 8;
                buf.resize(buf.len() + pad, 0);
            }
            if self.include_end_marker && !self.extensions.is_empty() {
                buf.extend_from_slice(&0u32.to_be_bytes());
                buf.extend_from_slice(&0u32.to_be_bytes());
            }

            if let Some(ref backing) = self.backing {
                let offset = buf.len() as u64;
                let size = self.backing_size_override.unwrap_or(backing.len() as u32);
                buf[8..16].copy_from_slice(&offset.to_be_bytes());
                buf[16..20].copy_from_slice(&size.to_be_bytes());
                buf.extend_from_slice(backing.as_bytes());
            }
            buf
        }
    }

    fn write_file(path: &Path, bytes: &[u8]) {
        let mut f = File::create(path).unwrap();
        f.write_all(bytes).unwrap();
    }

    #[test]
    fn opens_single_raw_file() {
        let dir = tempfile::tempdir().unwrap();
        let raw = dir.path().join("disk.raw");
        write_file(&raw, &[0u8; 4096]);

        let chain = open_disk_chain(&raw, DiskFormat::Raw, false).unwrap();
        assert_eq!(chain.files.len(), 1);
        assert_eq!(chain.formats, vec![DiskFormat::Raw]);
    }

    #[test]
    fn opens_multi_layer_qcow2_chain_with_relative_paths() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("sub/dir");
        std::fs::create_dir_all(&nested).unwrap();

        let base = dir.path().join("base.raw");
        write_file(&base, &[0u8; 4096]);

        let mid = dir.path().join("sub/mid.qcow2");
        write_file(
            &mid,
            &Qcow2HeaderBuilder::v3()
                .backing("../base.raw", Some("raw"))
                .build(),
        );

        let top = nested.join("top.qcow2");
        write_file(
            &top,
            &Qcow2HeaderBuilder::v3()
                .backing("../mid.qcow2", Some("qcow2"))
                .build(),
        );

        let chain = open_disk_chain(&top, DiskFormat::Qcow2, false).unwrap();
        assert_eq!(chain.files.len(), 3);
        assert_eq!(
            chain.formats,
            vec![DiskFormat::Qcow2, DiskFormat::Qcow2, DiskFormat::Raw]
        );
    }

    #[test]
    fn rejects_symlinks_on_top_and_backing_layers() {
        let dir = tempfile::tempdir().unwrap();
        let raw = dir.path().join("real.raw");
        write_file(&raw, &[0u8; 4096]);
        let link = dir.path().join("link.raw");
        symlink(&raw, &link).unwrap();

        let err = open_disk_chain(&link, DiskFormat::Raw, false)
            .err()
            .expect("top symlink must fail");
        assert_eq!(err.raw_os_error(), Some(libc::ELOOP));

        let top = dir.path().join("top.qcow2");
        write_file(
            &top,
            &Qcow2HeaderBuilder::v3()
                .backing("link.raw", Some("raw"))
                .build(),
        );
        let err = open_disk_chain(&top, DiskFormat::Qcow2, false)
            .err()
            .expect("backing symlink must fail");
        assert_eq!(err.raw_os_error(), Some(libc::ELOOP));
    }

    #[test]
    fn rejects_directory_and_fifo_without_blocking() {
        let dir = tempfile::tempdir().unwrap();
        let err = open_disk_chain(dir.path(), DiskFormat::Raw, true)
            .err()
            .expect("directory must fail");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

        let fifo = dir.path().join("disk.fifo");
        let c_fifo = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        // SAFETY: `c_fifo` is a valid NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);

        let err = open_disk_chain(&fifo, DiskFormat::Raw, true)
            .err()
            .expect("fifo must fail without blocking");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn enforces_max_depth_eight_passes_nine_fails() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("layer0.raw");
        write_file(&base, &[0u8; 4096]);

        let mut prev = "layer0.raw".to_string();
        let mut prev_fmt = "raw";
        for i in 1..=8 {
            let name = format!("layer{i}.qcow2");
            write_file(
                &dir.path().join(&name),
                &Qcow2HeaderBuilder::v3()
                    .backing(&prev, Some(prev_fmt))
                    .build(),
            );
            prev = name;
            prev_fmt = "qcow2";
        }

        // layer7 -> ... -> layer0 is 8 layers total: must succeed.
        let ok_chain =
            open_disk_chain(&dir.path().join("layer7.qcow2"), DiskFormat::Qcow2, false).unwrap();
        assert_eq!(ok_chain.files.len(), MAX_ANCILLARY_FDS);

        // layer8 -> ... -> layer0 is 9 layers total: must fail.
        let err = open_disk_chain(&dir.path().join("layer8.qcow2"), DiskFormat::Qcow2, false)
            .err()
            .expect("9 layers must fail");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn rejects_self_loop_and_two_hop_cycle() {
        let dir = tempfile::tempdir().unwrap();
        let self_loop = dir.path().join("self.qcow2");
        write_file(
            &self_loop,
            &Qcow2HeaderBuilder::v3()
                .backing("self.qcow2", Some("qcow2"))
                .build(),
        );
        let err = open_disk_chain(&self_loop, DiskFormat::Qcow2, false)
            .err()
            .expect("self loop must fail");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

        let a = dir.path().join("a.qcow2");
        let b = dir.path().join("b.qcow2");
        write_file(
            &a,
            &Qcow2HeaderBuilder::v3()
                .backing("b.qcow2", Some("qcow2"))
                .build(),
        );
        write_file(
            &b,
            &Qcow2HeaderBuilder::v3()
                .backing("a.qcow2", Some("qcow2"))
                .build(),
        );
        let err = open_disk_chain(&a, DiskFormat::Qcow2, false)
            .err()
            .expect("2-hop cycle must fail");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn rejects_invalid_backing_size_and_format_extensions() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base.raw");
        write_file(&base, &[0u8; 4096]);

        // Zero backing_size with non-zero backing_offset.
        let zero_size = dir.path().join("zero_size.qcow2");
        let mut builder = Qcow2HeaderBuilder::v3().backing("base.raw", Some("raw"));
        builder.backing_size_override = Some(0);
        write_file(&zero_size, &builder.build());
        assert_eq!(
            open_disk_chain(&zero_size, DiskFormat::Qcow2, false)
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::InvalidInput
        );

        // Oversized backing_size (> 4096).
        let huge_size = dir.path().join("huge_size.qcow2");
        let mut builder = Qcow2HeaderBuilder::v3().backing("base.raw", Some("raw"));
        builder.backing_size_override = Some(MAX_BACKING_FILE_SIZE + 1);
        write_file(&huge_size, &builder.build());
        assert_eq!(
            open_disk_chain(&huge_size, DiskFormat::Qcow2, false)
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::InvalidInput
        );

        // Missing 0xe2792aca extension (fail-closed).
        let missing_ext = dir.path().join("missing_ext.qcow2");
        write_file(
            &missing_ext,
            &Qcow2HeaderBuilder::v3().backing("base.raw", None).build(),
        );
        assert_eq!(
            open_disk_chain(&missing_ext, DiskFormat::Qcow2, false)
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::InvalidInput
        );

        // Unknown 0xe2792aca format value.
        let unknown_ext = dir.path().join("unknown_ext.qcow2");
        write_file(
            &unknown_ext,
            &Qcow2HeaderBuilder::v3()
                .backing("base.raw", Some("vmdk"))
                .build(),
        );
        assert_eq!(
            open_disk_chain(&unknown_ext, DiskFormat::Qcow2, false)
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::InvalidInput
        );

        // Conflicting duplicate 0xe2792aca extensions.
        let conflict_ext = dir.path().join("conflict_ext.qcow2");
        let mut builder = Qcow2HeaderBuilder::v3().backing("base.raw", Some("raw"));
        builder
            .extensions
            .push((QCOW2_EXT_BACKING_FORMAT, b"qcow2".to_vec()));
        write_file(&conflict_ext, &builder.build());
        assert_eq!(
            open_disk_chain(&conflict_ext, DiskFormat::Qcow2, false)
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[test]
    fn rejects_v3_incompat_flags_and_truncated_headers() {
        let dir = tempfile::tempdir().unwrap();

        // External data file bit (1 << 2).
        let ext_data = dir.path().join("ext_data.qcow2");
        let mut builder = Qcow2HeaderBuilder::v3();
        builder.incompat = QCOW2_INCOMPAT_EXTERNAL_DATA;
        write_file(&ext_data, &builder.build());
        assert_eq!(
            open_disk_chain(&ext_data, DiskFormat::Qcow2, false)
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::InvalidInput
        );

        // Corrupt bit (1 << 1).
        let corrupt = dir.path().join("corrupt.qcow2");
        let mut builder = Qcow2HeaderBuilder::v3();
        builder.incompat = 1 << 1;
        write_file(&corrupt, &builder.build());
        assert_eq!(
            open_disk_chain(&corrupt, DiskFormat::Qcow2, false)
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::InvalidInput
        );

        // Truncated v2/v3 headers.
        let trunc_short = dir.path().join("trunc_short.qcow2");
        write_file(&trunc_short, &Qcow2HeaderBuilder::v3().build()[..40]);
        assert_eq!(
            open_disk_chain(&trunc_short, DiskFormat::Qcow2, false)
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::InvalidInput
        );

        let trunc_v3 = dir.path().join("trunc_v3.qcow2");
        write_file(&trunc_v3, &Qcow2HeaderBuilder::v3().build()[..80]);
        assert_eq!(
            open_disk_chain(&trunc_v3, DiskFormat::Qcow2, false)
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[test]
    fn rejects_header_overlap_unaligned_header_padded_overflow_budget_and_1024_name() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base.raw");
        write_file(&base, &[0u8; 4096]);

        // 1. backing_offset < header_len (v3 header_length = 112, backing_offset = 104).
        // Include a valid 0xe2792aca extension at offset 112 so rejection is strictly
        // due to the header overlap check rather than a missing format extension.
        let overlap = dir.path().join("overlap.qcow2");
        let mut buf = vec![0u8; 256];
        buf[0..4].copy_from_slice(&QCOW2_MAGIC.to_be_bytes());
        buf[4..8].copy_from_slice(&3u32.to_be_bytes());
        buf[20..24].copy_from_slice(&16u32.to_be_bytes());
        buf[100..104].copy_from_slice(&112u32.to_be_bytes());
        buf[8..16].copy_from_slice(&104u64.to_be_bytes());
        buf[16..20].copy_from_slice(&8u32.to_be_bytes());
        buf[104..112].copy_from_slice(b"base.raw");
        buf[112..116].copy_from_slice(&QCOW2_EXT_BACKING_FORMAT.to_be_bytes());
        buf[116..120].copy_from_slice(&3u32.to_be_bytes());
        buf[120..123].copy_from_slice(b"raw");
        write_file(&overlap, &buf);
        let err = open_disk_chain(&overlap, DiskFormat::Qcow2, false)
            .err()
            .expect("backing_offset < header_len must fail");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(
            err.to_string().contains("overlaps header"),
            "unexpected error: {err}"
        );

        // 2. Unaligned v3 header_length (108 % 8 != 0).
        let unaligned = dir.path().join("unaligned.qcow2");
        let mut buf = Qcow2HeaderBuilder::v3().build();
        buf.resize(256, 0);
        buf[100..104].copy_from_slice(&108u32.to_be_bytes());
        write_file(&unaligned, &buf);
        assert_eq!(
            open_disk_chain(&unaligned, DiskFormat::Qcow2, false)
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::InvalidInput
        );

        // 3. Extension padded end exceeds backing_offset (data_end == 115 <= 116, padded_end == 120 > 116).
        let padded_overflow = dir.path().join("padded_overflow.qcow2");
        let mut buf = vec![0u8; 256];
        buf[0..4].copy_from_slice(&QCOW2_MAGIC.to_be_bytes());
        buf[4..8].copy_from_slice(&3u32.to_be_bytes());
        buf[20..24].copy_from_slice(&16u32.to_be_bytes());
        buf[100..104].copy_from_slice(&(QCOW2_V3_HEADER_LEN as u32).to_be_bytes());
        // Extension at 104: type=0xe2792aca, len=3 ("raw"), data_end=115, padded_end=120.
        buf[104..108].copy_from_slice(&QCOW2_EXT_BACKING_FORMAT.to_be_bytes());
        buf[108..112].copy_from_slice(&3u32.to_be_bytes());
        buf[112..115].copy_from_slice(b"raw");
        // Put backing_offset at 116 (inside the 8-byte padding).
        buf[8..16].copy_from_slice(&116u64.to_be_bytes());
        buf[16..20].copy_from_slice(&8u32.to_be_bytes());
        buf[116..124].copy_from_slice(b"base.raw");
        write_file(&padded_overflow, &buf);
        assert_eq!(
            open_disk_chain(&padded_overflow, DiskFormat::Qcow2, false)
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::InvalidInput
        );

        // 4. Scan budget (64 KiB) exhausted without end-of-extensions terminator.
        let budget = dir.path().join("budget.qcow2");
        // cluster_bits = 17 (128 KiB) so natural_end > header_len + 64 KiB.
        let mut buf = vec![0u8; 128 * 1024];
        buf[0..4].copy_from_slice(&QCOW2_MAGIC.to_be_bytes());
        buf[4..8].copy_from_slice(&3u32.to_be_bytes());
        buf[20..24].copy_from_slice(&17u32.to_be_bytes());
        buf[100..104].copy_from_slice(&(QCOW2_V3_HEADER_LEN as u32).to_be_bytes());
        // Put backing format extension first, then fill >= 64 KiB with dummy extensions (no terminator).
        let mut pos = QCOW2_V3_HEADER_LEN;
        buf[pos..pos + 4].copy_from_slice(&QCOW2_EXT_BACKING_FORMAT.to_be_bytes());
        buf[pos + 4..pos + 8].copy_from_slice(&3u32.to_be_bytes());
        buf[pos + 8..pos + 11].copy_from_slice(b"raw");
        pos += 16;
        let fill_end = QCOW2_V3_HEADER_LEN + MAX_HEADER_EXTENSIONS_BYTES as usize;
        while pos < fill_end {
            // 8-byte dummy extension with 0-byte payload (type = 0x12345678).
            buf[pos..pos + 4].copy_from_slice(&0x1234_5678u32.to_be_bytes());
            buf[pos + 4..pos + 8].copy_from_slice(&0u32.to_be_bytes());
            pos += 8;
        }
        // Place backing file name after scan budget, still inside first 128 KiB cluster.
        let backing_off = (fill_end + 64) as u64;
        buf[8..16].copy_from_slice(&backing_off.to_be_bytes());
        buf[16..20].copy_from_slice(&8u32.to_be_bytes());
        buf[backing_off as usize..backing_off as usize + 8].copy_from_slice(b"base.raw");
        write_file(&budget, &buf);
        assert_eq!(
            open_disk_chain(&budget, DiskFormat::Qcow2, false)
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::InvalidInput
        );

        // 5. backing_file_size == 1024 rejected (imago 0.2.6 limit is 1023).
        let over_1023 = dir.path().join("over_1023.qcow2");
        let long_name = "a".repeat(1024);
        write_file(
            &over_1023,
            &Qcow2HeaderBuilder::v3()
                .backing(long_name, Some("raw"))
                .build(),
        );
        assert_eq!(
            open_disk_chain(&over_1023, DiskFormat::Qcow2, false)
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::InvalidInput
        );

        // 6. backing_offset + backing_size exceeds first cluster (cluster_bits = 9 => 512 bytes).
        let past_cluster = dir.path().join("past_cluster.qcow2");
        let mut buf = vec![0u8; 1024];
        buf[0..4].copy_from_slice(&QCOW2_MAGIC.to_be_bytes());
        buf[4..8].copy_from_slice(&3u32.to_be_bytes());
        buf[20..24].copy_from_slice(&9u32.to_be_bytes()); // 512B cluster
        buf[100..104].copy_from_slice(&(QCOW2_V3_HEADER_LEN as u32).to_be_bytes());
        buf[104..108].copy_from_slice(&QCOW2_EXT_BACKING_FORMAT.to_be_bytes());
        buf[108..112].copy_from_slice(&3u32.to_be_bytes());
        buf[112..115].copy_from_slice(b"raw");
        buf[8..16].copy_from_slice(&508u64.to_be_bytes());
        buf[16..20].copy_from_slice(&8u32.to_be_bytes());
        buf[508..516].copy_from_slice(b"base.raw");
        write_file(&past_cluster, &buf);
        assert_eq!(
            open_disk_chain(&past_cluster, DiskFormat::Qcow2, false)
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[test]
    fn accepts_exact_scan_budget_terminator_and_first_cluster_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base.raw");
        write_file(&base, &[0u8; 4096]);

        // 1. End-of-extensions marker (8 bytes of 0) occupies the exact final 8 bytes of the 64 KiB budget.
        let exact_budget = dir.path().join("exact_budget.qcow2");
        let mut buf = vec![0u8; 128 * 1024];
        buf[0..4].copy_from_slice(&QCOW2_MAGIC.to_be_bytes());
        buf[4..8].copy_from_slice(&3u32.to_be_bytes());
        buf[20..24].copy_from_slice(&17u32.to_be_bytes()); // 128 KiB cluster
        buf[100..104].copy_from_slice(&(QCOW2_V3_HEADER_LEN as u32).to_be_bytes());
        let mut pos = QCOW2_V3_HEADER_LEN;
        buf[pos..pos + 4].copy_from_slice(&QCOW2_EXT_BACKING_FORMAT.to_be_bytes());
        buf[pos + 4..pos + 8].copy_from_slice(&3u32.to_be_bytes());
        buf[pos + 8..pos + 11].copy_from_slice(b"raw");
        pos += 16;
        let budget_end = QCOW2_V3_HEADER_LEN + MAX_HEADER_EXTENSIONS_BYTES as usize;
        // Fill up to budget_end - 8 with 8-byte dummy extensions, leaving the last 8 bytes as 0 (terminator).
        while pos < budget_end - 8 {
            buf[pos..pos + 4].copy_from_slice(&0x1234_5678u32.to_be_bytes());
            buf[pos + 4..pos + 8].copy_from_slice(&0u32.to_be_bytes());
            pos += 8;
        }
        assert_eq!(pos, budget_end - 8);
        // Place backing file name after budget_end, still inside first 128 KiB cluster.
        let backing_off = (budget_end + 64) as u64;
        buf[8..16].copy_from_slice(&backing_off.to_be_bytes());
        buf[16..20].copy_from_slice(&8u32.to_be_bytes());
        buf[backing_off as usize..backing_off as usize + 8].copy_from_slice(b"base.raw");
        write_file(&exact_budget, &buf);
        let chain = open_disk_chain(&exact_budget, DiskFormat::Qcow2, false).unwrap();
        assert_eq!(chain.formats, vec![DiskFormat::Qcow2, DiskFormat::Raw]);

        // 2. backing_offset + backing_size == cluster_size (exact equality boundary: 504 + 8 == 512).
        let exact_cluster = dir.path().join("exact_cluster.qcow2");
        let mut buf = vec![0u8; 1024];
        buf[0..4].copy_from_slice(&QCOW2_MAGIC.to_be_bytes());
        buf[4..8].copy_from_slice(&3u32.to_be_bytes());
        buf[20..24].copy_from_slice(&9u32.to_be_bytes()); // 512B cluster
        buf[100..104].copy_from_slice(&(QCOW2_V3_HEADER_LEN as u32).to_be_bytes());
        buf[104..108].copy_from_slice(&QCOW2_EXT_BACKING_FORMAT.to_be_bytes());
        buf[108..112].copy_from_slice(&3u32.to_be_bytes());
        buf[112..115].copy_from_slice(b"raw");
        buf[8..16].copy_from_slice(&504u64.to_be_bytes());
        buf[16..20].copy_from_slice(&8u32.to_be_bytes());
        buf[504..512].copy_from_slice(b"base.raw");
        write_file(&exact_cluster, &buf);
        let chain = open_disk_chain(&exact_cluster, DiskFormat::Qcow2, false).unwrap();
        assert_eq!(chain.formats, vec![DiskFormat::Qcow2, DiskFormat::Raw]);
    }
}
