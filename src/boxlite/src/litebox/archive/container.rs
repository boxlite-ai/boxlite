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
    let sz = first
        .header()
        .size()
        .map_err(|e| err(format!("Invalid manifest header size: {e}")))?;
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
    std::fs::write(temp_dir.path().join(MANIFEST_FILENAME), &bytes)
        .map_err(|e| err(format!("Failed to write {MANIFEST_FILENAME}: {e}")))?;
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
