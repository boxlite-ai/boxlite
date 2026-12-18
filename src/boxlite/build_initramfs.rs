//! Pure-`std` deterministic uncompressed SVR4 `newc` cpio initramfs builder.
//!
//! Used by `build.rs` to generate `guest-initramfs.cpio` in `OUT_DIR/runtime`
//! containing `boxlite-guest` and the static `mke2fs`/`resize2fs` helpers.
//! The directory tree, modes, symlinks, and `TRAILER!!!` match the PID 1 layout
//! expected by `boxlite-guest`.

use std::fs::{self, File};
use std::io::{self, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Filename of the build-time generated guest initramfs archive in the runtime dir.
pub const GUEST_INITRAMFS_FILENAME: &str = "guest-initramfs.cpio";

const NEWC_MAGIC: &[u8; 6] = b"070701";
const HEADER_LEN: usize = 110;
const TRAILER_NAME: &str = "TRAILER!!!";

const MODE_DIR_755: u32 = 0o040_755;
const MODE_DIR_1777: u32 = 0o041_777;
const MODE_REG_755: u32 = 0o100_755;
const MODE_SYMLINK: u32 = 0o120_777;

const ZERO_PAD: [u8; 3] = [0; 3];

static TMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// Streaming writer for uncompressed SVR4 `newc` (`070701`) cpio archives.
struct NewcWriter<W: Write> {
    writer: W,
    next_ino: u32,
}

impl<W: Write> NewcWriter<W> {
    fn new(writer: W) -> Self {
        Self {
            writer,
            next_ino: 1,
        }
    }

    fn alloc_ino(&mut self) -> io::Result<u32> {
        let ino = self.next_ino;
        self.next_ino = self
            .next_ino
            .checked_add(1)
            .ok_or_else(|| io::Error::other("initramfs inode counter overflow"))?;
        Ok(ino)
    }

    fn write_padding(&mut self, len: usize) -> io::Result<()> {
        let pad = (4 - (len % 4)) % 4;
        if pad > 0 {
            self.writer.write_all(&ZERO_PAD[..pad])?;
        }
        Ok(())
    }

    fn write_header(
        &mut self,
        ino: u32,
        mode: u32,
        nlink: u32,
        filesize: u32,
        name: &str,
    ) -> io::Result<()> {
        let name_len_with_nul = name.len().checked_add(1).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("initramfs entry name too long: {name}"),
            )
        })?;
        let namesize = u32::try_from(name_len_with_nul).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("initramfs entry name exceeds u32::MAX: {name}"),
            )
        })?;

        let header = format!(
            "{magic}{ino:08X}{mode:08X}{uid:08X}{gid:08X}{nlink:08X}{mtime:08X}{filesize:08X}\
             {devmajor:08X}{devminor:08X}{rdevmajor:08X}{rdevminor:08X}{namesize:08X}{check:08X}",
            magic = "070701",
            uid = 0u32,
            gid = 0u32,
            mtime = 0u32,
            devmajor = 0u32,
            devminor = 0u32,
            rdevmajor = 0u32,
            rdevminor = 0u32,
            check = 0u32,
        );
        debug_assert_eq!(header.len(), HEADER_LEN);
        debug_assert_eq!(&header.as_bytes()[..6], NEWC_MAGIC);

        self.writer.write_all(header.as_bytes())?;
        self.writer.write_all(name.as_bytes())?;
        self.writer.write_all(&[0])?;

        self.write_padding(HEADER_LEN + name_len_with_nul)
    }

    fn add_dir(&mut self, name: &str, mode: u32) -> io::Result<()> {
        validate_entry_name(name)?;
        let ino = self.alloc_ino()?;
        self.write_header(ino, mode, 2, 0, name)
    }

    fn add_file_from_path(&mut self, name: &str, src_path: &Path, mode: u32) -> io::Result<()> {
        validate_entry_name(name)?;
        let mut file = File::open(src_path).map_err(|e| {
            io::Error::new(
                e.kind(),
                format!("Failed to open {} for initramfs: {e}", src_path.display()),
            )
        })?;
        let expected_len = file
            .metadata()
            .map_err(|e| {
                io::Error::new(
                    e.kind(),
                    format!("Failed to stat {} for initramfs: {e}", src_path.display()),
                )
            })?
            .len();
        let filesize = u32::try_from(expected_len).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "Guest artifact {} ({expected_len} bytes) exceeds newc u32::MAX limit",
                    src_path.display()
                ),
            )
        })?;

        let ino = self.alloc_ino()?;
        self.write_header(ino, mode, 1, filesize, name)?;

        let copied = io::copy(
            &mut Read::by_ref(&mut file).take(expected_len),
            &mut self.writer,
        )?;
        if copied != expected_len {
            return Err(io::Error::other(format!(
                "Guest artifact {} shrank while building initramfs (expected {expected_len} bytes, copied {copied})",
                src_path.display()
            )));
        }

        let mut trailing = [0u8; 1];
        let extra = file.read(&mut trailing)?;
        if extra != 0 {
            return Err(io::Error::other(format!(
                "Guest artifact {} grew while building initramfs (expected {expected_len} bytes)",
                src_path.display()
            )));
        }

        self.write_padding(filesize as usize)
    }

    fn add_symlink(&mut self, name: &str, target: &str) -> io::Result<()> {
        validate_entry_name(name)?;
        if target.is_empty() || target.contains('\0') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("Invalid initramfs symlink target for {name}: {target:?}"),
            ));
        }
        let target_bytes = target.as_bytes();
        let filesize = u32::try_from(target_bytes.len()).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("initramfs symlink target for {name} exceeds u32::MAX"),
            )
        })?;

        let ino = self.alloc_ino()?;
        self.write_header(ino, MODE_SYMLINK, 1, filesize, name)?;
        self.writer.write_all(target_bytes)?;
        self.write_padding(target_bytes.len())
    }

    fn finish(mut self) -> io::Result<W> {
        self.write_header(0, 0, 1, 0, TRAILER_NAME)?;
        self.writer.flush()?;
        Ok(self.writer)
    }
}

fn validate_entry_name(name: &str) -> io::Result<()> {
    if name.is_empty()
        || name.starts_with('/')
        || name.ends_with('/')
        || name.contains('\0')
        || name
            .split('/')
            .any(|component| component.is_empty() || component == "." || component == "..")
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Invalid initramfs entry path: {name:?}"),
        ));
    }
    Ok(())
}

/// Removes the staging temporary file if writing or renaming fails.
struct TempFileGuard {
    path: PathBuf,
    persisted: bool,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            persisted: false,
        }
    }

    fn persist(mut self, dest: &Path) -> io::Result<()> {
        fs::rename(&self.path, dest)?;
        self.persisted = true;
        Ok(())
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if !self.persisted {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Build the deterministic uncompressed `newc` cpio guest initramfs atomically at `output_path`.
///
/// Entries are emitted in parent-before-child order so the Linux kernel's
/// `unpack_to_rootfs` populates the initramfs in a single pass. The archive is
/// written to a sibling temporary file with mode `0o644` and atomically renamed
/// into place so interrupted or concurrent builds never observe a partial file.
pub fn build_guest_initramfs(
    guest_path: &Path,
    mke2fs_path: &Path,
    resize2fs_path: &Path,
    output_path: &Path,
) -> io::Result<()> {
    let parent = output_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;

    let file_name = output_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(GUEST_INITRAMFS_FILENAME);
    let seq = TMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".{file_name}.tmp.{}.{seq}", std::process::id()));
    let guard = TempFileGuard::new(tmp_path.clone());

    let file = File::create(&tmp_path)?;
    let mut cpio = NewcWriter::new(BufWriter::new(file));

    // Directories (parent before child)
    cpio.add_dir("boxlite", MODE_DIR_755)?;
    cpio.add_dir("boxlite/bin", MODE_DIR_755)?;
    cpio.add_dir("dev", MODE_DIR_755)?;
    cpio.add_dir("proc", MODE_DIR_755)?;
    cpio.add_dir("sys", MODE_DIR_755)?;
    cpio.add_dir("tmp", MODE_DIR_1777)?;
    cpio.add_dir("var", MODE_DIR_755)?;
    cpio.add_dir("var/tmp", MODE_DIR_1777)?;
    cpio.add_dir("run", MODE_DIR_755)?;

    // Executables
    cpio.add_file_from_path("boxlite/bin/boxlite-guest", guest_path, MODE_REG_755)?;
    cpio.add_file_from_path("boxlite/bin/mke2fs", mke2fs_path, MODE_REG_755)?;
    cpio.add_file_from_path("boxlite/bin/resize2fs", resize2fs_path, MODE_REG_755)?;

    // Symlinks
    cpio.add_symlink("boxlite/bin/mkfs.ext4", "mke2fs")?;
    cpio.add_symlink("init", "boxlite/bin/boxlite-guest")?;

    let writer = cpio.finish()?;
    let file = writer.into_inner().map_err(|e| e.into_error())?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o644))?;
    }
    drop(file);

    guard.persist(output_path)
}

/// Resolved guest artifact inputs for a single target architecture under `target_dir`.
///
/// Shared by `generate_guest_initramfs` and `EmbeddedManifest` so both use the
/// exact same target root and architecture selection rules without ever mixing
/// binaries from different architectures.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedGuestInputs {
    /// Selected musl architecture (e.g. `"aarch64"` or `"x86_64"`), if any
    /// candidate architecture had at least one guest input present.
    pub arch: Option<String>,
    /// Path to `boxlite-guest` under the selected architecture, if present.
    pub guest: Option<PathBuf>,
    /// Path to `mke2fs` under the selected architecture, if present.
    pub mke2fs: Option<PathBuf>,
    /// Path to `resize2fs` under the selected architecture, if present.
    pub resize2fs: Option<PathBuf>,
    /// Input paths that `build.rs` should emit `cargo:rerun-if-changed` for.
    ///
    /// Stops at the locked architecture so single-arch builds do not re-run
    /// `build.rs` on every build due to permanently missing secondary-arch files.
    pub watched_paths: Vec<PathBuf>,
}

impl ResolvedGuestInputs {
    /// Return `(arch, guest, mke2fs, resize2fs)` when all three inputs are present
    /// for the selected architecture.
    pub fn complete_triplet(&self) -> Option<(&str, &Path, &Path, &Path)> {
        Some((
            self.arch.as_deref()?,
            self.guest.as_deref()?,
            self.mke2fs.as_deref()?,
            self.resize2fs.as_deref()?,
        ))
    }
}

/// Resolve pre-built musl guest artifacts (`boxlite-guest`, `mke2fs`, `resize2fs`)
/// from `target_dir` in `preferred_arches` order.
///
/// If an architecture directory contains at least one of the three inputs,
/// selection locks onto that architecture and never silently falls back to a
/// secondary architecture. Only when all three inputs are absent for the
/// preferred architecture does resolution try the next candidate architecture.
pub fn resolve_guest_inputs(
    target_dir: &Path,
    profile: &str,
    preferred_arches: &[&str],
) -> ResolvedGuestInputs {
    let mut watched_paths = Vec::new();

    for &arch in preferred_arches {
        let arch_dir = target_dir
            .join(format!("{arch}-unknown-linux-musl"))
            .join(profile);
        let guest = arch_dir.join("boxlite-guest");
        let mke2fs = arch_dir.join("mke2fs");
        let resize2fs = arch_dir.join("resize2fs");

        watched_paths.push(guest.clone());
        watched_paths.push(mke2fs.clone());
        watched_paths.push(resize2fs.clone());

        let guest = guest.is_file().then_some(guest);
        let mke2fs = mke2fs.is_file().then_some(mke2fs);
        let resize2fs = resize2fs.is_file().then_some(resize2fs);

        if guest.is_some() || mke2fs.is_some() || resize2fs.is_some() {
            return ResolvedGuestInputs {
                arch: Some(arch.to_string()),
                guest,
                mke2fs,
                resize2fs,
                watched_paths,
            };
        }
    }

    ResolvedGuestInputs {
        arch: None,
        guest: None,
        mke2fs: None,
        resize2fs: None,
        watched_paths,
    }
}

/// Generate `guest-initramfs.cpio` in `runtime_dir` when all three inputs are
/// present, or remove any stale archive from `runtime_dir` otherwise.
///
/// Returns `Ok(Some(output_path))` when a fresh archive was written, or
/// `Ok(None)` when inputs are incomplete and any stale archive was removed
/// (ignoring `ErrorKind::NotFound`).
pub fn sync_guest_initramfs(
    inputs: &ResolvedGuestInputs,
    runtime_dir: &Path,
) -> io::Result<Option<PathBuf>> {
    let output_path = runtime_dir.join(GUEST_INITRAMFS_FILENAME);
    if let Some((_, guest, mke2fs, resize2fs)) = inputs.complete_triplet() {
        build_guest_initramfs(guest, mke2fs, resize2fs, &output_path)?;
        return Ok(Some(output_path));
    }

    match fs::remove_file(&output_path) {
        Ok(()) => Ok(None),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Sync a single optional artifact into `dest`: copy when `Some(src)`, or remove
/// any stale file at `dest` when `None` (ignoring `ErrorKind::NotFound`).
///
/// Returns `Ok(Some(bytes_copied))` when copied, or `Ok(None)` when removed or absent.
pub fn sync_runtime_file(source: Option<&Path>, dest: &Path) -> io::Result<Option<u64>> {
    if let Some(src) = source {
        let bytes = fs::copy(src, dest)?;
        return Ok(Some(bytes));
    }

    match fs::remove_file(dest) {
        Ok(()) => Ok(None),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Result of syncing one standalone guest binary into `runtime_dir`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncedGuestBinary<'a> {
    pub name: &'static str,
    pub copied: Option<(&'a Path, u64)>,
}

/// Sync the standalone guest binaries (`boxlite-guest`, `guest-mke2fs`,
/// `guest-resize2fs`) into `runtime_dir` from `inputs`, removing any stale
/// copies for missing entries so `runtime_dir` never mixes architectures across
/// incremental rebuilds.
pub fn sync_guest_binaries<'a>(
    inputs: &'a ResolvedGuestInputs,
    runtime_dir: &Path,
) -> io::Result<Vec<SyncedGuestBinary<'a>>> {
    let entries = [
        ("boxlite-guest", inputs.guest.as_deref()),
        ("guest-mke2fs", inputs.mke2fs.as_deref()),
        ("guest-resize2fs", inputs.resize2fs.as_deref()),
    ];

    let mut synced = Vec::with_capacity(entries.len());
    for (name, source) in entries {
        let dest = runtime_dir.join(name);
        let copied = sync_runtime_file(source, &dest)?;
        synced.push(SyncedGuestBinary {
            name,
            copied: source.zip(copied),
        });
    }
    Ok(synced)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(label: &str) -> Self {
            let seq = TMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "boxlite-build-initramfs-{label}-{}-{seq}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[derive(Debug, PartialEq, Eq)]
    struct ParsedEntry {
        ino: u32,
        mode: u32,
        uid: u32,
        gid: u32,
        nlink: u32,
        mtime: u32,
        devmajor: u32,
        devminor: u32,
        rdevmajor: u32,
        rdevminor: u32,
        check: u32,
        name: String,
        data: Vec<u8>,
    }

    fn parse_hex_u32(slice: &[u8]) -> u32 {
        let s = std::str::from_utf8(slice).expect("valid ASCII hex");
        u32::from_str_radix(s, 16).expect("valid hex u32")
    }

    fn parse_newc(bytes: &[u8]) -> Vec<ParsedEntry> {
        assert_eq!(bytes.len() % 4, 0, "archive length must be 4-byte aligned");
        let mut entries = Vec::new();
        let mut pos = 0;

        while pos < bytes.len() {
            assert!(pos + HEADER_LEN <= bytes.len(), "truncated header at {pos}");
            assert_eq!(&bytes[pos..pos + 6], NEWC_MAGIC, "bad magic at {pos}");
            let h = &bytes[pos + 6..pos + HEADER_LEN];
            let ino = parse_hex_u32(&h[0..8]);
            let mode = parse_hex_u32(&h[8..16]);
            let uid = parse_hex_u32(&h[16..24]);
            let gid = parse_hex_u32(&h[24..32]);
            let nlink = parse_hex_u32(&h[32..40]);
            let mtime = parse_hex_u32(&h[40..48]);
            let filesize = parse_hex_u32(&h[48..56]) as usize;
            let devmajor = parse_hex_u32(&h[56..64]);
            let devminor = parse_hex_u32(&h[64..72]);
            let rdevmajor = parse_hex_u32(&h[72..80]);
            let rdevminor = parse_hex_u32(&h[80..88]);
            let namesize = parse_hex_u32(&h[88..96]) as usize;
            let check = parse_hex_u32(&h[96..104]);

            pos += HEADER_LEN;
            assert!(namesize >= 1, "namesize must include NUL terminator");
            assert!(pos + namesize <= bytes.len(), "truncated name");
            assert_eq!(bytes[pos + namesize - 1], 0, "name must be NUL-terminated");
            let name = std::str::from_utf8(&bytes[pos..pos + namesize - 1])
                .expect("UTF-8 name")
                .to_string();
            pos += namesize;

            let name_pad = (4 - (pos % 4)) % 4;
            assert!(
                bytes[pos..pos + name_pad].iter().all(|&b| b == 0),
                "non-zero name padding"
            );
            pos += name_pad;

            assert!(pos + filesize <= bytes.len(), "truncated file data");
            let data = bytes[pos..pos + filesize].to_vec();
            pos += filesize;

            let data_pad = (4 - (pos % 4)) % 4;
            assert!(
                bytes[pos..pos + data_pad].iter().all(|&b| b == 0),
                "non-zero data padding"
            );
            pos += data_pad;

            let is_trailer = name == TRAILER_NAME;
            entries.push(ParsedEntry {
                ino,
                mode,
                uid,
                gid,
                nlink,
                mtime,
                devmajor,
                devminor,
                rdevmajor,
                rdevminor,
                check,
                name,
                data,
            });
            if is_trailer {
                assert_eq!(pos, bytes.len(), "trailing bytes after TRAILER!!!");
                break;
            }
        }

        entries
    }

    fn write_fake_inputs(dir: &Path) -> (PathBuf, PathBuf, PathBuf) {
        let guest = dir.join("boxlite-guest");
        let mke2fs = dir.join("mke2fs");
        let resize2fs = dir.join("resize2fs");

        // Distinct non-4-byte-aligned sizes to exercise data padding.
        fs::write(&guest, vec![0xAA; 129]).unwrap();
        fs::write(&mke2fs, vec![0x11; 130]).unwrap();
        fs::write(&resize2fs, vec![0x22; 131]).unwrap();

        (guest, mke2fs, resize2fs)
    }

    #[test]
    fn guest_initramfs_filename_matches_crate_constant() {
        assert_eq!(GUEST_INITRAMFS_FILENAME, "guest-initramfs.cpio");
        assert_eq!(GUEST_INITRAMFS_FILENAME, crate::GUEST_INITRAMFS_FILENAME);
    }

    #[test]
    fn build_guest_initramfs_emits_valid_ordered_newc_archive() {
        let dir = TestDir::new("ordered");
        let (guest, mke2fs, resize2fs) = write_fake_inputs(dir.path());
        let out = dir.path().join(GUEST_INITRAMFS_FILENAME);

        build_guest_initramfs(&guest, &mke2fs, &resize2fs, &out).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&out).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o644, "initramfs archive must be non-executable 0644");
        }

        // No leftover temp files in the output directory.
        let leftover_temps: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
            .collect();
        assert!(
            leftover_temps.is_empty(),
            "temp file leaked: {leftover_temps:?}"
        );

        let bytes = fs::read(&out).unwrap();
        let entries = parse_newc(&bytes);

        let expected_names = [
            "boxlite",
            "boxlite/bin",
            "dev",
            "proc",
            "sys",
            "tmp",
            "var",
            "var/tmp",
            "run",
            "boxlite/bin/boxlite-guest",
            "boxlite/bin/mke2fs",
            "boxlite/bin/resize2fs",
            "boxlite/bin/mkfs.ext4",
            "init",
            TRAILER_NAME,
        ];
        let actual_names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(actual_names, expected_names);

        // Deterministic metadata and monotonic inodes for all non-trailer entries.
        for (idx, entry) in entries[..entries.len() - 1].iter().enumerate() {
            assert_eq!(entry.ino, (idx + 1) as u32, "entry {}", entry.name);
            assert_eq!(entry.uid, 0);
            assert_eq!(entry.gid, 0);
            assert_eq!(entry.mtime, 0);
            assert_eq!(entry.devmajor, 0);
            assert_eq!(entry.devminor, 0);
            assert_eq!(entry.rdevmajor, 0);
            assert_eq!(entry.rdevminor, 0);
            assert_eq!(entry.check, 0);
        }

        // Verify directory modes and nlink.
        for entry in &entries[..9] {
            let expected_mode = match entry.name.as_str() {
                "tmp" | "var/tmp" => MODE_DIR_1777,
                _ => MODE_DIR_755,
            };
            assert_eq!(entry.mode, expected_mode, "dir mode for {}", entry.name);
            assert_eq!(entry.nlink, 2, "dir nlink for {}", entry.name);
            assert!(entry.data.is_empty());
        }

        // Verify file contents and modes.
        assert_eq!(entries[9].mode, MODE_REG_755);
        assert_eq!(entries[9].nlink, 1);
        assert_eq!(entries[9].data, fs::read(&guest).unwrap());

        assert_eq!(entries[10].mode, MODE_REG_755);
        assert_eq!(entries[10].nlink, 1);
        assert_eq!(entries[10].data, fs::read(&mke2fs).unwrap());

        assert_eq!(entries[11].mode, MODE_REG_755);
        assert_eq!(entries[11].nlink, 1);
        assert_eq!(entries[11].data, fs::read(&resize2fs).unwrap());

        // Verify symlinks (target bytes without trailing NUL).
        assert_eq!(entries[12].mode, MODE_SYMLINK);
        assert_eq!(entries[12].nlink, 1);
        assert_eq!(entries[12].data, b"mke2fs");

        assert_eq!(entries[13].mode, MODE_SYMLINK);
        assert_eq!(entries[13].nlink, 1);
        assert_eq!(entries[13].data, b"boxlite/bin/boxlite-guest");

        // Verify TRAILER!!! metadata.
        let trailer = entries.last().unwrap();
        assert_eq!(trailer.name, TRAILER_NAME);
        assert_eq!(trailer.ino, 0);
        assert_eq!(trailer.mode, 0);
        assert_eq!(trailer.nlink, 1);
        assert!(trailer.data.is_empty());
    }

    #[test]
    fn build_guest_initramfs_is_deterministic() {
        let dir = TestDir::new("deterministic");
        let (guest, mke2fs, resize2fs) = write_fake_inputs(dir.path());
        let out1 = dir.path().join("first.cpio");
        let out2 = dir.path().join("second.cpio");

        build_guest_initramfs(&guest, &mke2fs, &resize2fs, &out1).unwrap();
        build_guest_initramfs(&guest, &mke2fs, &resize2fs, &out2).unwrap();

        assert_eq!(fs::read(&out1).unwrap(), fs::read(&out2).unwrap());
    }

    #[test]
    fn build_guest_initramfs_cleans_up_temp_file_on_missing_input() {
        let dir = TestDir::new("missing-input");
        let (guest, mke2fs, _) = write_fake_inputs(dir.path());
        let missing = dir.path().join("does-not-exist");
        let out = dir.path().join(GUEST_INITRAMFS_FILENAME);

        let err = build_guest_initramfs(&guest, &mke2fs, &missing, &out).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        assert!(!out.exists());

        let leftover_temps: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
            .collect();
        assert!(
            leftover_temps.is_empty(),
            "temp file leaked: {leftover_temps:?}"
        );
    }

    #[test]
    fn rejects_invalid_entry_names_and_symlink_targets() {
        let mut cpio = NewcWriter::new(Vec::new());
        for bad in [
            "",
            "/leading",
            "trailing/",
            "double//slash",
            "has\0nul",
            ".",
            "..",
            "a/../b",
            "a/./b",
        ] {
            assert!(
                cpio.add_dir(bad, MODE_DIR_755).is_err(),
                "expected add_dir({bad:?}) to fail"
            );
            assert!(
                cpio.add_symlink(bad, "target").is_err(),
                "expected add_symlink({bad:?}) to fail"
            );
        }

        assert!(cpio.add_symlink("ok", "").is_err());
        assert!(cpio.add_symlink("ok", "bad\0target").is_err());
    }

    fn populate_arch_inputs(
        target_dir: &Path,
        arch: &str,
        profile: &str,
        files: &[&str],
    ) -> PathBuf {
        let arch_dir = target_dir
            .join(format!("{arch}-unknown-linux-musl"))
            .join(profile);
        fs::create_dir_all(&arch_dir).unwrap();
        for name in files {
            fs::write(arch_dir.join(name), format!("{arch}-{name}")).unwrap();
        }
        arch_dir
    }

    #[test]
    fn sync_guest_initramfs_removes_stale_archive_when_inputs_incomplete() {
        let dir = TestDir::new("stale-cleanup");
        let target_dir = dir.path().join("custom-target");
        let runtime_dir = dir.path().join("runtime");
        fs::create_dir_all(&runtime_dir).unwrap();

        let arch_dir = populate_arch_inputs(
            &target_dir,
            "aarch64",
            "debug",
            &["boxlite-guest", "mke2fs", "resize2fs"],
        );

        let complete = resolve_guest_inputs(&target_dir, "debug", &["aarch64", "x86_64"]);
        let built = sync_guest_initramfs(&complete, &runtime_dir)
            .unwrap()
            .expect("complete inputs should generate archive");
        assert!(built.is_file());

        // Remove one input while reusing the same runtime_dir.
        fs::remove_file(arch_dir.join("resize2fs")).unwrap();
        let incomplete = resolve_guest_inputs(&target_dir, "debug", &["aarch64", "x86_64"]);
        assert!(incomplete.complete_triplet().is_none());

        let result = sync_guest_initramfs(&incomplete, &runtime_dir).unwrap();
        assert!(result.is_none());
        assert!(
            !runtime_dir.join(GUEST_INITRAMFS_FILENAME).exists(),
            "stale guest-initramfs.cpio must be removed when inputs are incomplete"
        );

        // Idempotent when no stale archive remains (ignores NotFound).
        assert!(
            sync_guest_initramfs(&incomplete, &runtime_dir)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn resolve_guest_inputs_locks_preferred_arch_and_clears_stale_archive_on_partial_inputs() {
        let dir = TestDir::new("lock-preferred-arch");
        let target_dir = dir.path().join("custom-target");
        let runtime_dir = dir.path().join("runtime");
        fs::create_dir_all(&runtime_dir).unwrap();

        // Preferred arch has only boxlite-guest; secondary arch has all three inputs.
        let aarch64_dir =
            populate_arch_inputs(&target_dir, "aarch64", "release", &["boxlite-guest"]);
        populate_arch_inputs(
            &target_dir,
            "x86_64",
            "release",
            &["boxlite-guest", "mke2fs", "resize2fs"],
        );

        // Seed a stale archive in runtime_dir to verify it gets deleted.
        let stale = runtime_dir.join(GUEST_INITRAMFS_FILENAME);
        fs::write(&stale, b"stale-cpio").unwrap();

        let inputs = resolve_guest_inputs(&target_dir, "release", &["aarch64", "x86_64"]);
        assert_eq!(inputs.arch.as_deref(), Some("aarch64"));
        assert_eq!(
            inputs.guest.as_deref(),
            Some(aarch64_dir.join("boxlite-guest").as_path())
        );
        assert!(
            inputs.mke2fs.is_none(),
            "must not fall back to secondary arch mke2fs"
        );
        assert!(
            inputs.resize2fs.is_none(),
            "must not fall back to secondary arch resize2fs"
        );
        assert!(inputs.complete_triplet().is_none());
        assert_eq!(inputs.watched_paths.len(), 3);
        assert!(
            inputs
                .watched_paths
                .iter()
                .all(|p| p.starts_with(&aarch64_dir)),
            "watched_paths should stop at locked preferred arch: {:?}",
            inputs.watched_paths
        );

        let synced = sync_guest_initramfs(&inputs, &runtime_dir).unwrap();
        assert!(synced.is_none());
        assert!(
            !stale.exists(),
            "stale archive must be deleted when locked preferred arch is incomplete"
        );
    }

    #[test]
    fn resolve_guest_inputs_uses_custom_target_dir_and_scopes_watched_paths() {
        let dir = TestDir::new("custom-target-dir");
        let custom_target_dir = dir.path().join("alt-cargo-target");
        let aarch64_dir = populate_arch_inputs(
            &custom_target_dir,
            "aarch64",
            "debug",
            &["boxlite-guest", "mke2fs", "resize2fs"],
        );

        let inputs = resolve_guest_inputs(&custom_target_dir, "debug", &["aarch64", "x86_64"]);
        assert_eq!(inputs.arch.as_deref(), Some("aarch64"));
        assert_eq!(
            inputs.guest.as_deref(),
            Some(aarch64_dir.join("boxlite-guest").as_path())
        );
        assert_eq!(
            inputs.mke2fs.as_deref(),
            Some(aarch64_dir.join("mke2fs").as_path())
        );
        assert_eq!(
            inputs.resize2fs.as_deref(),
            Some(aarch64_dir.join("resize2fs").as_path())
        );
        assert!(inputs.complete_triplet().is_some());
        assert_eq!(
            inputs.watched_paths,
            vec![
                aarch64_dir.join("boxlite-guest"),
                aarch64_dir.join("mke2fs"),
                aarch64_dir.join("resize2fs"),
            ]
        );

        // When preferred arch has zero inputs, secondary arch is selected and both arches are watched.
        let fallback_target_dir = dir.path().join("fallback-target");
        let x86_dir = populate_arch_inputs(
            &fallback_target_dir,
            "x86_64",
            "debug",
            &["boxlite-guest", "mke2fs", "resize2fs"],
        );
        let fallback = resolve_guest_inputs(&fallback_target_dir, "debug", &["aarch64", "x86_64"]);
        assert_eq!(fallback.arch.as_deref(), Some("x86_64"));
        assert_eq!(
            fallback.guest.as_deref(),
            Some(x86_dir.join("boxlite-guest").as_path())
        );
        assert_eq!(fallback.watched_paths.len(), 6);

        // When no inputs exist anywhere, all candidate paths remain watched.
        let empty_target_dir = dir.path().join("empty-target");
        let empty = resolve_guest_inputs(&empty_target_dir, "debug", &["aarch64", "x86_64"]);
        assert!(empty.arch.is_none());
        assert!(empty.complete_triplet().is_none());
        assert_eq!(empty.watched_paths.len(), 6);
    }

    #[test]
    fn sync_guest_binaries_and_initramfs_remove_stale_cross_arch_files_on_preferred_partial_hit() {
        let dir = TestDir::new("cross-arch-stale-binaries");
        let target_dir = dir.path().join("custom-target");
        let runtime_dir = dir.path().join("runtime");
        fs::create_dir_all(&runtime_dir).unwrap();

        // First build: only secondary arch (x86_64) has the full triplet.
        populate_arch_inputs(
            &target_dir,
            "x86_64",
            "release",
            &["boxlite-guest", "mke2fs", "resize2fs"],
        );
        let initial = resolve_guest_inputs(&target_dir, "release", &["aarch64", "x86_64"]);
        assert_eq!(initial.arch.as_deref(), Some("x86_64"));
        assert!(
            sync_guest_initramfs(&initial, &runtime_dir)
                .unwrap()
                .is_some()
        );
        sync_guest_binaries(&initial, &runtime_dir).unwrap();

        assert_eq!(
            fs::read_to_string(runtime_dir.join("boxlite-guest")).unwrap(),
            "x86_64-boxlite-guest"
        );
        assert!(runtime_dir.join("guest-mke2fs").is_file());
        assert!(runtime_dir.join("guest-resize2fs").is_file());
        assert!(runtime_dir.join(GUEST_INITRAMFS_FILENAME).is_file());

        // Second build reusing the same runtime_dir: preferred arch (aarch64) gains only boxlite-guest.
        populate_arch_inputs(&target_dir, "aarch64", "release", &["boxlite-guest"]);
        let partial_preferred =
            resolve_guest_inputs(&target_dir, "release", &["aarch64", "x86_64"]);
        assert_eq!(partial_preferred.arch.as_deref(), Some("aarch64"));

        assert!(
            sync_guest_initramfs(&partial_preferred, &runtime_dir)
                .unwrap()
                .is_none()
        );
        sync_guest_binaries(&partial_preferred, &runtime_dir).unwrap();

        assert_eq!(
            fs::read_to_string(runtime_dir.join("boxlite-guest")).unwrap(),
            "aarch64-boxlite-guest"
        );
        assert!(
            !runtime_dir.join("guest-mke2fs").exists(),
            "stale secondary-arch guest-mke2fs must be removed"
        );
        assert!(
            !runtime_dir.join("guest-resize2fs").exists(),
            "stale secondary-arch guest-resize2fs must be removed"
        );
        assert!(
            !runtime_dir.join(GUEST_INITRAMFS_FILENAME).exists(),
            "stale secondary-arch guest-initramfs.cpio must be removed"
        );

        // Idempotent when missing files are already absent (ignores NotFound).
        sync_guest_binaries(&partial_preferred, &runtime_dir).unwrap();
    }
}
