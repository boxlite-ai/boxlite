//! Low-level zstd/tar container primitives and SHA-256/file helpers.

use super::{MANIFEST_FILENAME, MAX_MANIFEST_BYTES};
use boxlite_shared::errors::{BoxliteError, BoxliteResult};
use sha2::{Digest, Sha256};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Component, Path};

pub(super) const ZSTD_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];
fn err(msg: impl Into<String>) -> BoxliteError {
    BoxliteError::Storage(msg.into())
}
fn is_manifest_path(p: &Path) -> bool {
    let mut normal = p.components().filter_map(|c| match c {
        Component::Normal(s) => Some(s),
        _ => None,
    });
    matches!(
        (normal.next(), normal.next()),
        (Some(s), None) if s.to_str().is_some_and(|name| name.eq_ignore_ascii_case(MANIFEST_FILENAME))
    )
}

fn open_archive_reader(archive_path: &Path) -> BoxliteResult<Box<dyn Read>> {
    let mut f = std::fs::File::open(archive_path).map_err(|e| {
        err(format!(
            "Failed to open archive {}: {e}",
            archive_path.display()
        ))
    })?;
    let mut magic = [0u8; 4];
    f.read_exact(&mut magic).map_err(|e| {
        err(format!(
            "Failed to read archive header {}: {e}",
            archive_path.display()
        ))
    })?;
    f.seek(SeekFrom::Start(0)).map_err(|e| {
        err(format!(
            "Failed to seek archive {}: {e}",
            archive_path.display()
        ))
    })?;
    if magic == ZSTD_MAGIC {
        Ok(Box::new(zstd::Decoder::new(f).map_err(|e| {
            err(format!("Failed to create zstd decoder: {e}"))
        })?))
    } else {
        Ok(Box::new(f))
    }
}

fn unpack_entries<R: Read>(
    entries: tar::Entries<'_, R>,
    dest_dir: &Path,
    reject_manifest: bool,
) -> BoxliteResult<()> {
    for entry in entries {
        let mut entry = entry.map_err(|e| err(format!("Failed to read archive member: {e}")))?;
        let et = entry.header().entry_type();
        if !matches!(
            et,
            tar::EntryType::Regular | tar::EntryType::Continuous | tar::EntryType::GNUSparse
        ) {
            let name = entry
                .path()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|_| "<unreadable>".into());
            return Err(err(format!(
                "Invalid archive: member '{name}' is {et:?}, only files are allowed"
            )));
        }
        let path = entry
            .path()
            .map_err(|e| err(format!("Invalid archive member path: {e}")))?;
        if reject_manifest && is_manifest_path(&path) {
            return Err(err(format!(
                "Invalid archive: duplicate {MANIFEST_FILENAME} member"
            )));
        }
        if !entry
            .unpack_in(dest_dir)
            .map_err(|e| err(format!("Failed to extract archive: {e}")))?
        {
            return Err(err("Invalid archive: path traversal rejected"));
        }
    }
    Ok(())
}

/// Build a zstd-compressed tar archive with `manifest.json` as the first member.
pub(crate) fn build_zstd_tar_archive(
    output_path: &Path,
    manifest_bytes: &[u8],
    members: &[(&Path, &str)],
    compression_level: i32,
) -> BoxliteResult<()> {
    if manifest_bytes.len() > MAX_MANIFEST_BYTES {
        return Err(err(format!("Manifest exceeds {MAX_MANIFEST_BYTES} bytes")));
    }
    let file = std::fs::File::create(output_path).map_err(|e| {
        err(format!(
            "Failed to create archive {}: {e}",
            output_path.display()
        ))
    })?;
    let encoder = zstd::Encoder::new(file, compression_level)
        .map_err(|e| err(format!("Failed to create zstd encoder: {e}")))?;
    let mut builder = tar::Builder::new(encoder);
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(tar::EntryType::Regular);
    header.set_mode(0o644);
    header.set_size(manifest_bytes.len() as u64);
    header.set_cksum();
    builder
        .append_data(&mut header, MANIFEST_FILENAME, manifest_bytes)
        .map_err(|e| err(format!("Failed to add manifest: {e}")))?;
    for (path, name) in members {
        builder
            .append_path_with_name(path, name)
            .map_err(|e| err(format!("Failed to add '{name}': {e}")))?;
    }
    builder
        .into_inner()
        .map_err(|e| err(format!("Failed to finalize tar: {e}")))?
        .finish()
        .map(|_| ())
        .map_err(|e| err(format!("Failed to finish zstd: {e}")))
}

/// Precheck and parse `manifest.json` before creating a `TempDir`, then extract remaining members.
pub(crate) fn extract_with_manifest_precheck<M>(
    archive_path: &Path,
    temp_root: &Path,
    parse_manifest: impl FnOnce(&[u8]) -> BoxliteResult<M>,
) -> BoxliteResult<(M, tempfile::TempDir)> {
    let mut archive = tar::Archive::new(open_archive_reader(archive_path)?);
    let mut entries = archive
        .entries()
        .map_err(|e| err(format!("Failed to read archive: {e}")))?;
    let mut first = entries
        .next()
        .ok_or_else(|| err(format!("Invalid archive: {MANIFEST_FILENAME} not found")))?
        .map_err(|e| err(format!("Failed to read archive member: {e}")))?;
    let ft = first.header().entry_type();
    if !matches!(ft, tar::EntryType::Regular | tar::EntryType::Continuous) {
        return Err(err(format!(
            "Invalid archive: first member is {ft:?}, expected regular file"
        )));
    }
    let fp = first
        .path()
        .map_err(|e| err(format!("Invalid archive member path: {e}")))?;
    if fp != Path::new(MANIFEST_FILENAME) {
        return Err(err(format!(
            "Invalid archive: first member must be {MANIFEST_FILENAME}, got '{}'",
            fp.display()
        )));
    }
    let sz = first.size();
    if sz > MAX_MANIFEST_BYTES as u64 {
        return Err(err(format!(
            "Invalid archive: {MANIFEST_FILENAME} exceeds {MAX_MANIFEST_BYTES} bytes"
        )));
    }
    let mut bytes = Vec::with_capacity(sz as usize);
    (&mut first)
        .take((MAX_MANIFEST_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|e| err(format!("Failed to read {MANIFEST_FILENAME}: {e}")))?;
    if bytes.len() > MAX_MANIFEST_BYTES {
        return Err(err(format!(
            "Invalid archive: {MANIFEST_FILENAME} exceeds {MAX_MANIFEST_BYTES} bytes"
        )));
    }
    let manifest = parse_manifest(&bytes)?;
    let temp_dir = tempfile::tempdir_in(temp_root)
        .map_err(|e| err(format!("Failed to create temp dir: {e}")))?;
    unpack_entries(entries, temp_dir.path(), true)?;
    Ok((manifest, temp_dir))
}

#[cfg(test)]
pub(crate) fn extract_archive(archive_path: &Path, dest_dir: &Path) -> BoxliteResult<()> {
    let mut archive = tar::Archive::new(open_archive_reader(archive_path)?);
    unpack_entries(
        archive
            .entries()
            .map_err(|e| err(format!("Failed to read archive: {e}")))?,
        dest_dir,
        false,
    )
}

/// Move a file, falling back to copy+remove on cross-device rename (`EXDEV`).
pub(crate) fn move_file(src: &Path, dst: &Path) -> BoxliteResult<()> {
    match std::fs::rename(src, dst) {
        Ok(()) => Ok(()),
        Err(e) if e.raw_os_error() == Some(libc::EXDEV) => {
            std::fs::copy(src, dst).map_err(|e| {
                err(format!(
                    "Failed to copy {} to {}: {e}",
                    src.display(),
                    dst.display()
                ))
            })?;
            std::fs::remove_file(src)
                .map_err(|e| err(format!("Failed to remove {}: {e}", src.display())))
        }
        Err(e) => Err(err(format!(
            "Failed to move {} to {}: {e}",
            src.display(),
            dst.display()
        ))),
    }
}

/// Block size (64 KiB) for canonical sparse file hashing.
pub(super) const SPARSE_HASH_BLOCK_SIZE: u64 = 64 * 1024;

/// Domain separation prefix for `sparse-sha256:` digests.
const SPARSE_HASH_DOMAIN_PREFIX: &[u8] = b"boxlite-sparse-sha256-v1\0";

#[inline]
#[allow(dead_code, reason = "used by sparse_sha256_file for checkpoint PRs")]
fn is_all_zero(slice: &[u8]) -> bool {
    let (chunks, remainder) = slice.as_chunks::<16>();
    chunks.iter().all(|chunk| u128::from_ne_bytes(*chunk) == 0) && remainder.iter().all(|&b| b == 0)
}

#[cfg(unix)]
#[allow(dead_code, reason = "used by sparse_sha256_file for checkpoint PRs")]
fn lseek_eintr(
    fd: std::os::unix::io::RawFd,
    offset: libc::off_t,
    whence: libc::c_int,
) -> libc::off_t {
    loop {
        // SAFETY: `fd` is an open file descriptor owned by the caller's `File`.
        let rc = unsafe { libc::lseek(fd, offset, whence) };
        if rc == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        return rc;
    }
}

/// Find the next block-aligned `[block_start, scan_end)` range containing non-hole data at or after `pos`.
#[allow(dead_code, reason = "used by sparse_sha256_file for checkpoint PRs")]
fn next_sparse_scan_range(file: &std::fs::File, pos: u64, file_len: u64) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;

        if let Ok(pos_off) = libc::off_t::try_from(pos) {
            let fd = file.as_raw_fd();
            let data_off = lseek_eintr(fd, pos_off, libc::SEEK_DATA);
            if data_off == -1 {
                if std::io::Error::last_os_error().raw_os_error() == Some(libc::ENXIO) {
                    return None;
                }
                return Some((pos, file_len));
            }
            let data_start = (data_off as u64).max(pos);
            let block_start = (data_start / SPARSE_HASH_BLOCK_SIZE) * SPARSE_HASH_BLOCK_SIZE;

            let hole_off = lseek_eintr(fd, data_off, libc::SEEK_HOLE);
            let scan_end = if hole_off >= 0 {
                let data_end = (hole_off as u64).max(data_start);
                data_end
                    .div_ceil(SPARSE_HASH_BLOCK_SIZE)
                    .saturating_mul(SPARSE_HASH_BLOCK_SIZE)
                    .max(block_start.saturating_add(SPARSE_HASH_BLOCK_SIZE))
                    .min(file_len)
            } else {
                file_len
            };
            return Some((block_start, scan_end));
        }
    }
    #[cfg(not(unix))]
    let _ = file;
    Some((pos, file_len))
}

/// Compute SHA-256 checksum of a file, returning `"sha256:<hex>"`.
pub(crate) fn sha256_file(path: &Path) -> BoxliteResult<String> {
    let mut file = std::fs::File::open(path).map_err(|e| {
        err(format!(
            "Failed to open {} for checksum: {e}",
            path.display()
        ))
    })?;
    let (mut hasher, mut buf) = (Sha256::new(), [0u8; 64 * 1024]);
    loop {
        let n = file.read(&mut buf).map_err(|e| {
            err(format!(
                "Failed to read {} for checksum: {e}",
                path.display()
            ))
        })?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(format!("sha256:{}", hex::encode(hasher.finalize())))
}

/// Compute canonical sparse SHA-256 checksum of a file, returning `"sparse-sha256:<hex>"`.
///
/// Produces identical digests for sparse files with holes and solid zero-filled files
/// of the same logical length, independent of filesystem hole granularity.
#[allow(dead_code, reason = "used by checkpoint import/export PRs")]
pub(crate) fn sparse_sha256_file(path: &Path) -> BoxliteResult<String> {
    let mut file = std::fs::File::open(path).map_err(|e| {
        err(format!(
            "Failed to open {} for sparse checksum: {e}",
            path.display()
        ))
    })?;

    let file_len = file
        .metadata()
        .map_err(|e| {
            err(format!(
                "Failed to stat {} for sparse checksum: {e}",
                path.display()
            ))
        })?
        .len();

    let mut hasher = Sha256::new();
    hasher.update(SPARSE_HASH_DOMAIN_PREFIX);
    hasher.update(file_len.to_le_bytes());

    let mut buf = vec![0u8; SPARSE_HASH_BLOCK_SIZE as usize];
    let mut pos: u64 = 0;

    while pos < file_len {
        let Some((block_start, scan_end)) = next_sparse_scan_range(&file, pos, file_len) else {
            break;
        };

        file.seek(SeekFrom::Start(block_start)).map_err(|e| {
            err(format!(
                "Failed to seek {} at offset {block_start}: {e}",
                path.display()
            ))
        })?;

        let mut cur = block_start;
        while cur < scan_end {
            let to_read = (scan_end - cur).min(SPARSE_HASH_BLOCK_SIZE);
            let slice = &mut buf[..to_read as usize];
            file.read_exact(slice).map_err(|e| {
                err(format!(
                    "Failed to read {} at offset {cur}: {e}",
                    path.display()
                ))
            })?;

            if !is_all_zero(slice) {
                hasher.update(cur.to_le_bytes());
                hasher.update((to_read as u32).to_le_bytes());
                hasher.update(slice);
            }

            cur += to_read;
        }

        pos = scan_end;
    }

    Ok(format!("sparse-sha256:{}", hex::encode(hasher.finalize())))
}
