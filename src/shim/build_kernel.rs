//! Pure-`std` build-time resolver, validator, and atomic sync helper for the
//! native VMM guest kernel (`guest-vmlinux`).
//!
//! Used by `src/shim/build.rs` to copy the host-built `x86_64` ELF64 `vmlinux`
//! kernel into `OUT_DIR/guest-vmlinux` on Linux `x86_64` targets.

use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Filename of the build-time synced native guest kernel in `OUT_DIR`.
pub const GUEST_KERNEL_FILENAME: &str = "guest-vmlinux";
/// Default kernel output path relative to Cargo's target directory.
pub const DEFAULT_KERNEL_REL_PATH: &str = "vmm/boot/x86_64/vmlinux";

const ELF_HEADER_LEN: usize = 64;
const ELF_MAGIC: &[u8; 4] = b"\x7fELF";
const ELFCLASS64: u8 = 2;
const ELFDATA2LSB: u8 = 1;
const EM_X86_64: u16 = 62;

static TMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// Resolved guest kernel input and the candidate paths `build.rs` should watch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedGuestKernel {
    /// Selected kernel source file, or `None` if no default candidate exists.
    pub source: Option<PathBuf>,
    /// Paths inspected during resolution for `cargo:rerun-if-changed`.
    pub watched_paths: Vec<PathBuf>,
    /// True when `VMM_KERNEL` named a non-default explicit override path.
    pub explicit: bool,
}

/// Lexically normalize `.` and `..` components without accessing the filesystem.
fn normalize_lexical(path: &Path) -> PathBuf {
    use std::path::Component;

    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(
                    normalized.components().next_back(),
                    Some(Component::Normal(_))
                ) {
                    normalized.pop();
                } else if !matches!(
                    normalized.components().next_back(),
                    Some(Component::RootDir)
                ) {
                    normalized.push(component);
                }
            }
            other => normalized.push(other),
        }
    }
    normalized
}

/// Return true when the Cargo target platform embeds the native guest kernel.
pub fn target_supports_guest_kernel(target_os: &str, target_arch: &str) -> bool {
    target_os == "linux" && target_arch == "x86_64"
}

/// Resolve the native guest kernel path from `VMM_KERNEL` or default target locations.
///
/// Relative `env_override` values resolve against `workspace_root` when known so
/// Cargo matches Make's root-relative semantics. When `env_override` matches one
/// of the default workspace kernel paths, it is treated as non-explicit and a
/// missing file returns `source: None` instead of failing the build. Non-default
/// `env_override` paths must refer to an existing regular file. Otherwise checks
/// `target_dir/vmm/boot/x86_64/vmlinux` and, when `workspace_root/target != target_dir`,
/// falls back to `workspace_root/target/vmm/boot/x86_64/vmlinux`.
pub fn resolve_guest_kernel(
    target_dir: &Path,
    workspace_root: Option<&Path>,
    env_override: Option<&OsStr>,
) -> io::Result<ResolvedGuestKernel> {
    let mut candidates = vec![target_dir.join(DEFAULT_KERNEL_REL_PATH)];
    if let Some(root) = workspace_root {
        let default_target = root.join("target");
        if normalize_lexical(&default_target) != normalize_lexical(target_dir) {
            candidates.push(default_target.join(DEFAULT_KERNEL_REL_PATH));
        }
    }

    if let Some(raw) = env_override.filter(|value| !value.is_empty()) {
        let raw_path = Path::new(raw);
        let path = if raw_path.is_relative() {
            match workspace_root {
                Some(root) => root.join(raw_path),
                None => raw_path.to_path_buf(),
            }
        } else {
            raw_path.to_path_buf()
        };
        let norm_path = normalize_lexical(&path);
        let is_default = candidates
            .iter()
            .any(|candidate| normalize_lexical(candidate) == norm_path);
        if is_default {
            let source = path.is_file().then_some(path.clone());
            return Ok(ResolvedGuestKernel {
                source,
                watched_paths: vec![path],
                explicit: false,
            });
        }
        if !path.exists() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("VMM_KERNEL does not exist: {}", path.display()),
            ));
        }
        if !path.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("VMM_KERNEL is not a regular file: {}", path.display()),
            ));
        }
        return Ok(ResolvedGuestKernel {
            source: Some(path.clone()),
            watched_paths: vec![path],
            explicit: true,
        });
    }

    let mut watched_paths = Vec::with_capacity(candidates.len());
    for candidate in candidates {
        watched_paths.push(candidate.clone());
        if candidate.is_file() {
            return Ok(ResolvedGuestKernel {
                source: Some(candidate),
                watched_paths,
                explicit: false,
            });
        }
    }

    Ok(ResolvedGuestKernel {
        source: None,
        watched_paths,
        explicit: false,
    })
}

/// Validate that `path` starts with a little-endian ELF64 `EM_X86_64` header.
pub fn validate_x86_64_elf(path: &Path) -> io::Result<()> {
    let mut file = File::open(path).map_err(|e| {
        io::Error::new(
            e.kind(),
            format!("Failed to open guest kernel {}: {e}", path.display()),
        )
    })?;
    let mut header = [0u8; ELF_HEADER_LEN];
    if let Err(e) = file.read_exact(&mut header) {
        if e.kind() == io::ErrorKind::UnexpectedEof {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "Guest kernel {} is truncated (expected at least {ELF_HEADER_LEN}-byte ELF64 header)",
                    path.display()
                ),
            ));
        }
        return Err(e);
    }

    if &header[0..4] != ELF_MAGIC {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Guest kernel {} is not an ELF file", path.display()),
        ));
    }
    if header[4] != ELFCLASS64 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "Guest kernel {} is not ELF64 (e_ident[4] = {})",
                path.display(),
                header[4]
            ),
        ));
    }
    if header[5] != ELFDATA2LSB {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "Guest kernel {} is not little-endian ELF (e_ident[5] = {})",
                path.display(),
                header[5]
            ),
        ));
    }
    let e_machine = u16::from_le_bytes([header[18], header[19]]);
    if e_machine != EM_X86_64 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "Guest kernel {} has unsupported ELF machine {e_machine} (expected EM_X86_64 = {EM_X86_64})",
                path.display()
            ),
        ));
    }

    Ok(())
}

/// Remove any stale `guest-vmlinux` in `runtime_dir`, ignoring `NotFound`.
pub fn remove_stale_guest_kernel(runtime_dir: &Path) -> io::Result<()> {
    let dest = runtime_dir.join(GUEST_KERNEL_FILENAME);
    match fs::remove_file(&dest) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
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

/// Sync `resolved` into `runtime_dir/guest-vmlinux` atomically with mode `0o644`,
/// or remove any stale file when `resolved.source` is `None`.
pub fn sync_guest_kernel(
    resolved: &ResolvedGuestKernel,
    runtime_dir: &Path,
) -> io::Result<Option<PathBuf>> {
    let Some(src) = resolved.source.as_deref() else {
        remove_stale_guest_kernel(runtime_dir)?;
        return Ok(None);
    };

    validate_x86_64_elf(src)?;
    fs::create_dir_all(runtime_dir)?;

    let seq = TMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let tmp_path = runtime_dir.join(format!(
        ".{GUEST_KERNEL_FILENAME}.tmp.{}.{seq}",
        std::process::id()
    ));
    let guard = TempFileGuard::new(tmp_path.clone());

    let mut input = File::open(src).map_err(|e| {
        io::Error::new(
            e.kind(),
            format!("Failed to open guest kernel {}: {e}", src.display()),
        )
    })?;
    let output = File::create(&tmp_path)?;
    let mut writer = BufWriter::new(output);
    io::copy(&mut input, &mut writer)?;
    writer.flush()?;
    let file = writer.into_inner().map_err(|e| e.into_error())?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o644))?;
    }
    drop(file);

    let dest = runtime_dir.join(GUEST_KERNEL_FILENAME);
    guard.persist(&dest)?;
    Ok(Some(dest))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(label: &str) -> Self {
            let seq = TMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "boxlite-build-kernel-{label}-{}-{seq}",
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

    fn make_elf_header(class: u8, data: u8, machine: u16, payload: &[u8]) -> Vec<u8> {
        let mut bytes = vec![0u8; ELF_HEADER_LEN];
        bytes[0..4].copy_from_slice(ELF_MAGIC);
        bytes[4] = class;
        bytes[5] = data;
        let machine_bytes = if data == ELFDATA2LSB {
            machine.to_le_bytes()
        } else {
            machine.to_be_bytes()
        };
        bytes[18..20].copy_from_slice(&machine_bytes);
        bytes.extend_from_slice(payload);
        bytes
    }

    fn valid_x86_64_elf(payload: &[u8]) -> Vec<u8> {
        make_elf_header(ELFCLASS64, ELFDATA2LSB, EM_X86_64, payload)
    }

    #[test]
    fn guest_kernel_constants_are_expected() {
        assert_eq!(GUEST_KERNEL_FILENAME, "guest-vmlinux");
        assert_eq!(DEFAULT_KERNEL_REL_PATH, "vmm/boot/x86_64/vmlinux");
    }

    #[test]
    fn target_supports_guest_kernel_matrix() {
        assert!(target_supports_guest_kernel("linux", "x86_64"));
        assert!(!target_supports_guest_kernel("linux", "aarch64"));
        assert!(!target_supports_guest_kernel("macos", "aarch64"));
        assert!(!target_supports_guest_kernel("macos", "x86_64"));
        assert!(!target_supports_guest_kernel("windows", "x86_64"));
    }

    #[test]
    fn resolve_guest_kernel_prefers_target_dir_and_falls_back_to_workspace_target() {
        let dir = TestDir::new("resolve-fallback");
        let workspace_root = dir.path().join("workspace");
        let custom_target = dir.path().join("custom-target");
        let ws_target = workspace_root.join("target");
        let custom_kernel = custom_target.join(DEFAULT_KERNEL_REL_PATH);
        let ws_kernel = ws_target.join(DEFAULT_KERNEL_REL_PATH);

        // Missing everywhere watches both candidates in order.
        let missing = resolve_guest_kernel(&custom_target, Some(&workspace_root), None).unwrap();
        assert_eq!(
            missing,
            ResolvedGuestKernel {
                source: None,
                watched_paths: vec![custom_kernel.clone(), ws_kernel.clone()],
                explicit: false,
            }
        );

        // When target_dir == workspace_root/target, candidate is not duplicated.
        let same_missing = resolve_guest_kernel(&ws_target, Some(&workspace_root), None).unwrap();
        assert_eq!(same_missing.source, None);
        assert_eq!(same_missing.watched_paths, vec![ws_kernel.clone()]);
        assert!(!same_missing.explicit);

        // Falls back to workspace_root/target when custom target_dir lacks the kernel.
        fs::create_dir_all(ws_kernel.parent().unwrap()).unwrap();
        fs::write(&ws_kernel, valid_x86_64_elf(b"ws")).unwrap();
        let fallback = resolve_guest_kernel(&custom_target, Some(&workspace_root), None).unwrap();
        assert_eq!(
            fallback,
            ResolvedGuestKernel {
                source: Some(ws_kernel.clone()),
                watched_paths: vec![custom_kernel.clone(), ws_kernel],
                explicit: false,
            }
        );

        // Once custom_target contains the kernel, resolution stops before watching fallback.
        fs::create_dir_all(custom_kernel.parent().unwrap()).unwrap();
        fs::write(&custom_kernel, valid_x86_64_elf(b"custom")).unwrap();
        let preferred = resolve_guest_kernel(&custom_target, Some(&workspace_root), None).unwrap();
        assert_eq!(
            preferred,
            ResolvedGuestKernel {
                source: Some(custom_kernel.clone()),
                watched_paths: vec![custom_kernel],
                explicit: false,
            }
        );
    }

    #[test]
    fn resolve_guest_kernel_handles_env_override_and_errors() {
        let dir = TestDir::new("env-override");
        let workspace_root = dir.path().join("workspace");
        let target_dir = workspace_root.join("target");
        let override_path = dir.path().join("override-vmlinux");
        fs::write(&override_path, valid_x86_64_elf(b"env")).unwrap();

        let resolved = resolve_guest_kernel(
            &target_dir,
            Some(&workspace_root),
            Some(override_path.as_os_str()),
        )
        .unwrap();
        assert_eq!(
            resolved,
            ResolvedGuestKernel {
                source: Some(override_path.clone()),
                watched_paths: vec![override_path],
                explicit: true,
            }
        );

        // Relative VMM_KERNEL resolves against workspace_root (matching Make semantics).
        let rel_kernel = workspace_root.join("custom").join("vmlinux");
        fs::create_dir_all(rel_kernel.parent().unwrap()).unwrap();
        fs::write(&rel_kernel, valid_x86_64_elf(b"rel")).unwrap();
        let rel_resolved = resolve_guest_kernel(
            &target_dir,
            Some(&workspace_root),
            Some(OsStr::new("custom/vmlinux")),
        )
        .unwrap();
        assert_eq!(
            rel_resolved,
            ResolvedGuestKernel {
                source: Some(rel_kernel.clone()),
                watched_paths: vec![rel_kernel],
                explicit: true,
            }
        );

        // Default kernel path passed via VMM_KERNEL (e.g. from make/test.mk) is non-explicit:
        // missing file returns source: None instead of failing ordinary builds.
        let default_kernel = target_dir.join(DEFAULT_KERNEL_REL_PATH);
        let default_env = resolve_guest_kernel(
            &target_dir,
            Some(&workspace_root),
            Some(OsStr::new("target/vmm/boot/x86_64/../x86_64/vmlinux")),
        )
        .unwrap();
        assert_eq!(
            default_env,
            ResolvedGuestKernel {
                source: None,
                watched_paths: vec![
                    workspace_root.join("target/vmm/boot/x86_64/../x86_64/vmlinux")
                ],
                explicit: false,
            }
        );
        let abs_default_env = resolve_guest_kernel(
            &target_dir,
            Some(&workspace_root),
            Some(default_kernel.as_os_str()),
        )
        .unwrap();
        assert_eq!(
            abs_default_env,
            ResolvedGuestKernel {
                source: None,
                watched_paths: vec![default_kernel],
                explicit: false,
            }
        );

        // Empty VMM_KERNEL is treated as unset.
        let empty = resolve_guest_kernel(&target_dir, None, Some(OsStr::new(""))).unwrap();
        assert_eq!(empty.source, None);
        assert!(!empty.explicit);
        assert_eq!(
            empty.watched_paths,
            vec![target_dir.join(DEFAULT_KERNEL_REL_PATH)]
        );

        // Non-existent non-default explicit VMM_KERNEL fails loudly instead of skipping.
        let missing = dir.path().join("does-not-exist");
        let err = resolve_guest_kernel(&target_dir, None, Some(missing.as_os_str())).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        assert!(err.to_string().contains("VMM_KERNEL"));

        // Directory passed as VMM_KERNEL fails with InvalidInput.
        let err =
            resolve_guest_kernel(&target_dir, None, Some(dir.path().as_os_str())).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn validate_x86_64_elf_accepts_valid_and_rejects_invalid_files() {
        let dir = TestDir::new("validate-elf");

        let valid = dir.path().join("valid");
        fs::write(&valid, valid_x86_64_elf(b"kernel")).unwrap();
        validate_x86_64_elf(&valid).unwrap();

        let empty = dir.path().join("empty");
        fs::write(&empty, b"").unwrap();
        assert_eq!(
            validate_x86_64_elf(&empty).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );

        let truncated = dir.path().join("truncated");
        fs::write(&truncated, &valid_x86_64_elf(b"")[..63]).unwrap();
        assert_eq!(
            validate_x86_64_elf(&truncated).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );

        let non_elf = dir.path().join("non-elf");
        fs::write(&non_elf, vec![b'M'; ELF_HEADER_LEN]).unwrap();
        assert_eq!(
            validate_x86_64_elf(&non_elf).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );

        let elf32 = dir.path().join("elf32");
        fs::write(&elf32, make_elf_header(1, ELFDATA2LSB, EM_X86_64, b"")).unwrap();
        assert_eq!(
            validate_x86_64_elf(&elf32).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );

        let big_endian = dir.path().join("elf64-be");
        fs::write(&big_endian, make_elf_header(ELFCLASS64, 2, EM_X86_64, b"")).unwrap();
        assert_eq!(
            validate_x86_64_elf(&big_endian).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );

        let aarch64 = dir.path().join("elf64-aarch64");
        fs::write(&aarch64, make_elf_header(ELFCLASS64, ELFDATA2LSB, 183, b"")).unwrap();
        let err = validate_x86_64_elf(&aarch64).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("183"), "{err}");
    }

    #[test]
    fn sync_guest_kernel_copies_atomically_with_0644_and_cleans_stale_files() {
        let dir = TestDir::new("sync");
        let runtime_dir = dir.path().join("runtime");
        let src = dir.path().join("vmlinux");
        let bytes = valid_x86_64_elf(b"kernel-v1");
        fs::write(&src, &bytes).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&src, fs::Permissions::from_mode(0o755)).unwrap();
        }

        let resolved = ResolvedGuestKernel {
            source: Some(src.clone()),
            watched_paths: vec![src.clone()],
            explicit: false,
        };
        let dest = sync_guest_kernel(&resolved, &runtime_dir).unwrap().unwrap();
        assert_eq!(dest, runtime_dir.join(GUEST_KERNEL_FILENAME));
        assert_eq!(fs::read(&dest).unwrap(), bytes);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&dest).unwrap().permissions().mode() & 0o777,
                0o644
            );
        }

        let leftover_temps: Vec<_> = fs::read_dir(&runtime_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
            .collect();
        assert!(
            leftover_temps.is_empty(),
            "temp file leaked: {leftover_temps:?}"
        );

        // Invalid ELF is rejected without overwriting existing guest-vmlinux.
        let bad = dir.path().join("bad-vmlinux");
        fs::write(&bad, b"not-an-elf").unwrap();
        let bad_resolved = ResolvedGuestKernel {
            source: Some(bad),
            watched_paths: Vec::new(),
            explicit: true,
        };
        assert!(sync_guest_kernel(&bad_resolved, &runtime_dir).is_err());
        assert_eq!(fs::read(&dest).unwrap(), bytes);

        // Missing source removes stale guest-vmlinux cleanly and is idempotent.
        let none = ResolvedGuestKernel {
            source: None,
            watched_paths: Vec::new(),
            explicit: false,
        };
        assert_eq!(sync_guest_kernel(&none, &runtime_dir).unwrap(), None);
        assert!(!dest.exists());
        assert_eq!(sync_guest_kernel(&none, &runtime_dir).unwrap(), None);
    }

    #[test]
    fn remove_stale_guest_kernel_ignores_not_found() {
        let dir = TestDir::new("remove-stale");
        let runtime_dir = dir.path().join("runtime");
        fs::create_dir_all(&runtime_dir).unwrap();
        remove_stale_guest_kernel(&runtime_dir).unwrap();

        let kernel = runtime_dir.join(GUEST_KERNEL_FILENAME);
        fs::write(&kernel, b"stale").unwrap();
        remove_stale_guest_kernel(&runtime_dir).unwrap();
        assert!(!kernel.exists());
    }
}
