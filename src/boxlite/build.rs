#[cfg(target_os = "linux")]
mod seccomp_profile;

use regex::Regex;
use sha2::{Digest, Sha256};
use std::cell::OnceCell;
use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Cargo build-script facts shared across runtime preparation steps.
struct CargoBuildContext {
    manifest_dir: PathBuf,
    out_dir: PathBuf,
    // Resolve lazily so registry/prebuilt builds do not require a source workspace.
    workspace_root: OnceCell<Option<PathBuf>>,
    primary_package: bool,
}

impl CargoBuildContext {
    /// Capture the Cargo environment values this build script needs.
    fn new() -> Self {
        let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
        let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
        let primary_package = env::var_os("CARGO_PRIMARY_PACKAGE").is_some();

        Self {
            manifest_dir,
            out_dir,
            workspace_root: OnceCell::new(),
            primary_package,
        }
    }

    /// Return Cargo's build output directory.
    fn out_dir(&self) -> &Path {
        &self.out_dir
    }

    /// Return the source workspace root when this build is inside one.
    fn workspace_root(&self) -> Option<&Path> {
        self.workspace_root
            .get_or_init(|| Self::find_workspace_root(&self.manifest_dir))
            .as_deref()
    }

    /// Return true when BoxLite is being built by a downstream consumer.
    fn is_dependency_build(&self) -> bool {
        if self.primary_package {
            return false;
        }

        match Self::target_dir_for_workspace(self.workspace_root()) {
            Some(target_dir) => !self.out_dir.starts_with(target_dir),
            None => true,
        }
    }

    /// Resolve Cargo's target directory for the source workspace.
    fn target_dir_for_workspace(workspace_root: Option<&Path>) -> Option<PathBuf> {
        let workspace_root = workspace_root?;
        Some(
            env::var_os("CARGO_TARGET_DIR")
                .map(PathBuf::from)
                .map(|target_dir| {
                    if target_dir.is_absolute() {
                        target_dir
                    } else {
                        workspace_root.join(target_dir)
                    }
                })
                .unwrap_or_else(|| workspace_root.join("target")),
        )
    }

    /// Find the cargo workspace root by walking up from CARGO_MANIFEST_DIR.
    /// Looks for a Cargo.toml containing `[workspace]`.
    fn find_workspace_root(manifest_dir: &Path) -> Option<PathBuf> {
        let mut dir = manifest_dir;
        loop {
            let cargo_toml = dir.join("Cargo.toml");
            if cargo_toml.is_file()
                && fs::read_to_string(&cargo_toml)
                    .is_ok_and(|contents| contents.contains("[workspace]"))
            {
                return Some(dir.to_path_buf());
            }
            dir = match dir.parent() {
                Some(parent) => parent,
                None => {
                    println!(
                        "cargo:warning=BoxLite workspace root was not found from {}; source runtime embedding will be skipped unless a prebuilt runtime is available",
                        manifest_dir.display()
                    );
                    return None;
                }
            };
        }
    }
}

/// Copies all dynamic library files from source directory to destination.
/// Only copies files with library extensions (.dylib, .so, .so.*, .dll).
/// Preserves symlinks to avoid duplicating the same library multiple times.
fn copy_libs(source: &Path, dest: &Path) -> Result<(), String> {
    if !source.exists() {
        return Err(format!(
            "Source directory does not exist: {}",
            source.display()
        ));
    }

    fs::create_dir_all(dest).map_err(|e| {
        format!(
            "Failed to create destination directory {}: {}",
            dest.display(),
            e
        )
    })?;

    for entry in fs::read_dir(source).map_err(|e| {
        format!(
            "Failed to read source directory {}: {}",
            source.display(),
            e
        )
    })? {
        let entry = entry.map_err(|e| format!("Failed to read directory entry: {}", e))?;
        let source_path = entry.path();

        let file_name = source_path.file_name().ok_or("Failed to get filename")?;

        // Only process library files
        if !is_library_file(&source_path) {
            continue;
        }

        let dest_path = dest.join(file_name);

        // Check if source is a symlink
        let metadata = fs::symlink_metadata(&source_path).map_err(|e| {
            format!(
                "Failed to read metadata for {}: {}",
                source_path.display(),
                e
            )
        })?;

        if metadata.file_type().is_symlink() {
            // Skip symlinks - runtime linker uses the full versioned name embedded in the binary
            // (e.g., @rpath/libkrun.1.15.1.dylib, not @rpath/libkrun.dylib)
            // Symlinks are only needed during build-time linking
            continue;
        }

        if metadata.is_file() {
            // Regular file - remove existing file first (maybe read-only)
            if dest_path.exists() {
                fs::remove_file(&dest_path).map_err(|e| {
                    format!(
                        "Failed to remove existing file {}: {}",
                        dest_path.display(),
                        e
                    )
                })?;
            }

            // Copy the file
            fs::copy(&source_path, &dest_path).map_err(|e| {
                format!(
                    "Failed to copy {} -> {}: {}",
                    source_path.display(),
                    dest_path.display(),
                    e
                )
            })?;

            println!(
                "cargo:warning=Bundled library: {}",
                file_name.to_string_lossy()
            );
        }
    }

    Ok(())
}

/// Checks if a file is a dynamic library based on its extension.
fn is_library_file(path: &Path) -> bool {
    let filename = path.file_name().and_then(|n| n.to_str()).unwrap_or("");

    // macOS: .dylib
    if filename.ends_with(".dylib") {
        return true;
    }

    // Linux: .so or .so.VERSION
    if filename.contains(".so") {
        return true;
    }

    // Windows: .dll
    if filename.ends_with(".dll") {
        return true;
    }

    false
}

/// Auto-discovers and bundles all dependencies from -sys crates.
///
/// Convention: Each -sys crate emits `cargo:{NAME}_BOXLITE_DEP=<path>`
/// which becomes `DEP_{LINKS}_{NAME}_BOXLITE_DEP` env var.
///
/// The path can be either:
/// - A directory: copies all library files (.dylib, .so, .dll) from it
/// - A file: copies that single file
///
/// Returns a list of (name, bundled_path) pairs.
fn bundle_boxlite_deps(runtime_dir: &Path) -> Vec<(String, PathBuf)> {
    // Pattern: DEP_{LINKS}_{NAME}_BOXLITE_DEP
    // Example: DEP_KRUN_LIBKRUN_BOXLITE_DEP -> libkrun (directory)
    // Example: DEP_E2FSPROGS_MKE2FS_BOXLITE_DEP -> mke2fs (file)
    let re = Regex::new(r"^DEP_[A-Z0-9]+_([A-Z0-9]+)_BOXLITE_DEP$").unwrap();

    let mut collected = Vec::new();

    for (key, source_path_str) in env::vars() {
        if let Some(caps) = re.captures(&key) {
            let name = caps[1].to_lowercase();
            let source_path = Path::new(&source_path_str);

            if !source_path.exists() {
                panic!("Dependency path does not exist: {}", source_path_str);
            }

            println!(
                "cargo:warning=Found dependency: {} at {}",
                name, source_path_str
            );

            if source_path.is_dir() {
                // Directory: copy library files
                match copy_libs(source_path, runtime_dir) {
                    Ok(()) => {
                        collected.push((name, runtime_dir.to_path_buf()));
                    }
                    Err(e) => {
                        panic!("Failed to copy {}: {}", name, e);
                    }
                }
            } else {
                // File: copy single file
                let file_name = source_path.file_name().expect("Failed to get filename");
                let dest_path = runtime_dir.join(file_name);

                if dest_path.exists() {
                    fs::remove_file(&dest_path).unwrap_or_else(|e| {
                        panic!("Failed to remove {}: {}", dest_path.display(), e)
                    });
                }

                fs::copy(source_path, &dest_path).unwrap_or_else(|e| {
                    panic!(
                        "Failed to copy {} -> {}: {}",
                        source_path.display(),
                        dest_path.display(),
                        e
                    )
                });

                println!("cargo:warning=Bundled: {}", file_name.to_string_lossy());
                collected.push((name, dest_path));
            }
        }
    }

    collected
}

/// Compiles seccomp JSON filters to BPF bytecode at build time.
///
/// This function:
/// 1. Determines the appropriate JSON filter based on target architecture
/// 2. Compiles the JSON to BPF bytecode using seccompiler
/// 3. Saves the binary filter to OUT_DIR/seccomp_filter.bpf
///
/// The compiled filter is embedded in the binary and deserialized at runtime,
/// providing zero-overhead syscall filtering.
#[cfg(target_os = "linux")]
fn compile_seccomp_filters() {
    use seccomp_profile::{resolve_seccomp_profile, SeccompProfileResolution};
    use std::collections::HashMap;
    use std::convert::TryInto;
    use std::fs;
    use std::io::Cursor;

    let target = env::var("TARGET").expect("Missing TARGET env var");
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_arch = env::var("CARGO_CFG_TARGET_ARCH").expect("Missing target arch");
    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    let target_abi = env::var("CARGO_CFG_TARGET_ABI").unwrap_or_default();
    let target_pointer_width = env::var("CARGO_CFG_TARGET_POINTER_WIDTH").unwrap_or_default();
    let out_dir = env::var("OUT_DIR").expect("Missing OUT_DIR");

    let json_path = match resolve_seccomp_profile(
        Path::new("resources/seccomp"),
        &target,
        &target_os,
        &target_arch,
        &target_env,
        &target_abi,
        &target_pointer_width,
    ) {
        Ok(SeccompProfileResolution::SkipNonLinux { target_os }) => {
            println!(
                "cargo:warning=Seccomp compilation skipped (target OS is '{}')",
                target_os
            );
            return;
        }
        Ok(SeccompProfileResolution::Exact(path)) => path,
        Ok(SeccompProfileResolution::Canonical(path)) => {
            println!(
                "cargo:warning=No exact seccomp filter for {}, using canonical profile {}",
                target,
                path.display()
            );
            path
        }
        Err(msg) => panic!("{msg}"),
    };

    // Compile JSON to BPF bytecode using seccompiler 0.5.0 API
    let bpf_path = format!("{}/seccomp_filter.bpf", out_dir);

    println!(
        "cargo:warning=Compiling seccomp filter: {} -> {}",
        json_path.display(),
        bpf_path
    );

    // Read JSON file
    let json_content = fs::read(&json_path)
        .unwrap_or_else(|e| panic!("Failed to read seccomp JSON {}: {}", json_path.display(), e));

    // Convert target_arch string to TargetArch enum
    let arch: seccompiler::TargetArch = target_arch
        .as_str()
        .try_into()
        .unwrap_or_else(|e| panic!("Unsupported target architecture {}: {:?}", target_arch, e));

    // Compile JSON to BpfMap using Cursor to satisfy Read trait
    let reader = Cursor::new(json_content);
    let bpf_map = seccompiler::compile_from_json(reader, arch).unwrap_or_else(|e| {
        panic!(
            "Failed to compile seccomp filters from {}: {}",
            json_path.display(),
            e
        )
    });

    // Convert BpfMap (HashMap<String, Vec<sock_filter>>) to our format (HashMap<String, Vec<u64>>)
    // sock_filter is a C struct that is 8 bytes (u64) per instruction
    let mut converted_map: HashMap<String, Vec<u64>> = HashMap::new();
    for (thread_name, filter) in bpf_map {
        let instructions: Vec<u64> = filter
            .iter()
            .map(|instr| {
                // Convert sock_filter to u64
                // sock_filter is #[repr(C)] with fields: code(u16), jt(u8), jf(u8), k(u32)
                // Layout: [code:2][jt:1][jf:1][k:4] = 8 bytes total
                unsafe { std::mem::transmute_copy(instr) }
            })
            .collect();
        converted_map.insert(thread_name, instructions);
    }

    // Serialize converted map to binary using bincode
    // IMPORTANT: Use the same configuration as runtime deserialization (seccomp.rs)
    let bincode_config = bincode::config::standard().with_fixed_int_encoding();
    let serialized = bincode::encode_to_vec(&converted_map, bincode_config)
        .unwrap_or_else(|e| panic!("Failed to serialize BPF filters: {}", e));

    // Write to output file
    fs::write(&bpf_path, serialized)
        .unwrap_or_else(|e| panic!("Failed to write BPF filter to {}: {}", bpf_path, e));

    println!(
        "cargo:warning=Successfully compiled seccomp filter ({} bytes)",
        fs::metadata(&bpf_path).unwrap().len()
    );

    // Rerun if JSON changes
    println!("cargo:rerun-if-changed={}", json_path.display());
    println!("cargo:rerun-if-changed=resources/seccomp/");
}

#[cfg(not(target_os = "linux"))]
/// Skip seccomp filter generation on non-Linux targets.
fn compile_seccomp_filters() {
    // No-op on non-Linux platforms
    println!("cargo:warning=Seccomp compilation skipped (not Linux)");
}

/// Prebuilt runtime artifact state under OUT_DIR/runtime.
struct PrebuiltRuntime {
    runtime_dir: PathBuf,
}

impl PrebuiltRuntime {
    const FILE_MANIFEST: &'static str = ".boxlite-runtime-files";
    const MANIFEST_HEADER: &'static str = "# boxlite-runtime-files v2";
    const TARBALL_NAME: &'static str = "boxlite-runtime.tar.gz";

    /// Create a handle for an extracted prebuilt runtime directory.
    fn new(runtime_dir: &Path) -> Self {
        Self {
            runtime_dir: runtime_dir.to_path_buf(),
        }
    }

    /// Return the generated file manifest path.
    fn manifest_path(&self) -> PathBuf {
        self.runtime_dir.join(Self::FILE_MANIFEST)
    }

    /// List runtime files and symlinks that came from the release artifact.
    fn scan_file_names(&self) -> io::Result<Vec<String>> {
        let mut files = Vec::new();
        for entry in fs::read_dir(&self.runtime_dir)? {
            let entry = entry?;
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            if name == Self::FILE_MANIFEST || name == Self::TARBALL_NAME {
                continue;
            }

            let metadata = fs::symlink_metadata(&path)?;
            if metadata.is_file() || metadata.file_type().is_symlink() {
                files.push(name);
            }
        }
        files.sort();
        Ok(files)
    }

    /// Write the artifact-defined runtime file manifest.
    fn write_file_manifest(&self) -> io::Result<Vec<String>> {
        let files = self.scan_file_names()?;
        if files.is_empty() {
            return Err(io::Error::other(
                "prebuilt runtime did not contain any files",
            ));
        }

        let mut contents = String::from(Self::MANIFEST_HEADER);
        contents.push('\n');
        for file in &files {
            contents.push_str(file);
            contents.push('\n');
        }
        // The release artifact defines the required runtime set; avoid OS-specific lists here.
        fs::write(self.manifest_path(), contents)?;
        Ok(files)
    }

    /// Read the artifact-defined runtime file manifest.
    fn read_file_manifest(&self) -> io::Result<Vec<String>> {
        let contents = fs::read_to_string(self.manifest_path())?;
        let mut lines = contents.lines();
        if lines.next() != Some(Self::MANIFEST_HEADER) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "outdated prebuilt runtime manifest version",
            ));
        }
        Ok(lines
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(ToOwned::to_owned)
            .collect())
    }

    /// Return user-facing reasons why the runtime cannot be embedded.
    fn incomplete_reasons(&self) -> Vec<String> {
        if !self.runtime_dir.exists() {
            return vec!["runtime directory missing".to_string()];
        }

        let files = match self.read_file_manifest() {
            Ok(files) => files,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return vec!["prebuilt runtime manifest missing".to_string()];
            }
            Err(e) => return vec![format!("failed to read prebuilt runtime manifest: {e}")],
        };

        if files.is_empty() {
            return vec!["prebuilt runtime manifest is empty".to_string()];
        }

        let mut reasons: Vec<String> = files
            .iter()
            .filter(|name| !self.runtime_dir.join(name).exists())
            .map(|name| format!("missing manifest entry {name}"))
            .collect();

        let expected: std::collections::BTreeSet<&str> = files.iter().map(String::as_str).collect();
        match self.scan_file_names() {
            Ok(actual) => {
                for name in actual {
                    if !expected.contains(name.as_str()) {
                        reasons.push(format!("unexpected file in prebuilt runtime: {name}"));
                    }
                }
            }
            Err(e) => reasons.push(format!("failed to scan prebuilt runtime directory: {e}")),
        }

        if fs::symlink_metadata(self.runtime_dir.join(Self::TARBALL_NAME)).is_ok() {
            reasons.push(format!(
                "unexpected file in prebuilt runtime: {}",
                Self::TARBALL_NAME
            ));
        }

        reasons
    }

    /// Return true when the runtime directory matches the current manifest exactly.
    fn is_complete(&self) -> bool {
        self.incomplete_reasons().is_empty()
    }

    /// Maps the host platform to the runtime artifact target name.
    /// Matches the naming convention from config.yml and build-runtime.yml.
    fn runtime_target() -> Option<&'static str> {
        let os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
        let arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();

        match (os.as_str(), arch.as_str()) {
            ("macos", "aarch64") => Some("darwin-arm64"),
            ("linux", "x86_64") => Some("linux-x64-gnu"),
            ("linux", "aarch64") => Some("linux-arm64-gnu"),
            _ => None,
        }
    }

    /// Downloads a file from URL using curl.
    fn download_file(url: &str, dest: &Path) -> io::Result<()> {
        println!("cargo:warning=Downloading {}...", url);

        let output = Command::new("sh")
            .args([
                "-c",
                include_str!("download-archive.sh"),
                "download-archive",
                url,
            ])
            .arg(dest)
            .arg("curl")
            .output()?;

        if !output.status.success() {
            return Err(io::Error::other(format!(
                "curl failed: {}",
                String::from_utf8_lossy(&output.stderr)
            )));
        }

        Ok(())
    }

    /// Remove prior runtime entries except `TARBALL_NAME` before extracting
    /// a prebuilt tarball so artifacts from a previous Source build cannot leak
    /// into the prebuilt manifest.
    fn clear_except_tarball(&self) -> io::Result<()> {
        for entry in fs::read_dir(&self.runtime_dir)? {
            let entry = entry?;
            if entry.file_name() == Self::TARBALL_NAME {
                continue;
            }
            let path = entry.path();
            if fs::symlink_metadata(&path)?.is_dir() {
                fs::remove_dir_all(&path)?;
            } else {
                fs::remove_file(&path)?;
            }
        }
        Ok(())
    }

    /// Extracts an entire tarball to the runtime directory.
    fn extract_tarball(&self, tarball: &Path) -> io::Result<()> {
        let status = Command::new("tar")
            .args([
                "-xzf",
                tarball.to_str().unwrap(),
                "-C",
                self.runtime_dir.to_str().unwrap(),
                "--strip-components=1",
            ])
            .status()?;

        if !status.success() {
            return Err(io::Error::other("tar extraction failed"));
        }

        Ok(())
    }

    /// Creates unversioned symlinks for versioned library files.
    ///
    /// Build-time linking (`-lkrun`) requires `libkrun.dylib` (unversioned),
    /// but the prebuilt tarball only contains versioned files like `libkrun.1.16.0.dylib`.
    /// This creates the symlinks that `make install` would normally create.
    ///
    /// Patterns:
    /// - macOS: `libfoo.1.2.3.dylib` → `libfoo.dylib`
    /// - Linux: `libfoo.so.1.2.3` → `libfoo.so`
    fn create_library_symlinks(&self) {
        // macOS: lib<name>.<version>.dylib → lib<name>.dylib
        // Linux: lib<name>.so.<version>    → lib<name>.so
        let re = Regex::new(r"^(lib\w+)\.(\d+\.)*\d+\.dylib$|^(lib\w+\.so)\.\d+(\.\d+)*$").unwrap();

        let entries: Vec<_> = fs::read_dir(&self.runtime_dir)
            .into_iter()
            .flatten()
            .filter_map(|e| e.ok())
            .collect();

        for entry in &entries {
            let filename = entry.file_name();
            let filename = filename.to_string_lossy();

            if let Some(caps) = re.captures(&filename) {
                // Group 1 = macOS base (e.g., "libkrun"), Group 3 = Linux base (e.g., "libkrun.so")
                let base = caps.get(1).or(caps.get(3)).map(|m| m.as_str());
                if let Some(base) = base {
                    let symlink_name = if caps.get(1).is_some() {
                        format!("{}.dylib", base)
                    } else {
                        base.to_string()
                    };

                    let symlink_path = self.runtime_dir.join(&symlink_name);
                    if !symlink_path.exists() {
                        #[cfg(unix)]
                        {
                            // Relative symlink: libkrun.dylib → libkrun.1.16.0.dylib
                            std::os::unix::fs::symlink(filename.as_ref(), &symlink_path).ok();
                            println!(
                                "cargo:warning=Created symlink: {} -> {}",
                                symlink_name, filename
                            );
                        }
                    }
                }
            }
        }
    }

    /// Downloads prebuilt runtime binaries from GitHub Releases.
    ///
    /// Called when BOXLITE_DEPS_STUB is set (i.e., -sys crates skipped their builds).
    /// Downloads the full `boxlite-runtime-v{version}-{target}.tar.gz` tarball which contains
    /// all native libraries (libkrun, libgvproxy, etc.) and tool binaries.
    fn download(&self) -> bool {
        if self.is_complete() {
            println!("cargo:warning=Prebuilt runtime already present, skipping download");
            return true;
        }

        let target = match Self::runtime_target() {
            Some(t) => t,
            None => {
                println!("cargo:warning=Unsupported platform for prebuilt download, skipping");
                return false;
            }
        };

        let version = env::var("CARGO_PKG_VERSION").unwrap();
        let default_url = format!(
            "https://github.com/boxlite-ai/boxlite/releases/download/v{version}/boxlite-runtime-v{version}-{target}.tar.gz"
        );

        println!("cargo:rerun-if-env-changed=BOXLITE_RUNTIME_URL");
        let url = env::var("BOXLITE_RUNTIME_URL").unwrap_or(default_url);

        fs::create_dir_all(&self.runtime_dir)
            .unwrap_or_else(|e| panic!("Failed to create runtime directory: {}", e));

        let tarball_path = self.runtime_dir.join(Self::TARBALL_NAME);

        match Self::download_file(&url, &tarball_path) {
            Ok(()) => {}
            Err(e) => {
                println!(
                    "cargo:warning=Failed to download prebuilt runtime from {}: {}",
                    url, e
                );
                println!("cargo:warning=Native libraries will not be available.");
                return false;
            }
        }

        if let Err(e) = self.clear_except_tarball() {
            fs::remove_file(&tarball_path).ok();
            println!(
                "cargo:warning=Failed to clear runtime directory before prebuilt extraction: {}",
                e
            );
            return false;
        }

        match self.extract_tarball(&tarball_path) {
            Ok(()) => {
                // Clean up tarball before listing
                if let Err(e) = fs::remove_file(&tarball_path) {
                    println!(
                        "cargo:warning=Failed to remove prebuilt runtime tarball {}: {}",
                        tarball_path.display(),
                        e
                    );
                    return false;
                }

                // Create unversioned symlinks for build-time linking
                self.create_library_symlinks();

                let files = match self.write_file_manifest() {
                    Ok(files) => files,
                    Err(e) => {
                        println!("cargo:warning=Failed to write runtime manifest: {}", e);
                        return false;
                    }
                };
                println!(
                    "cargo:warning=Downloaded prebuilt runtime v{}: [{}]",
                    version,
                    files.join(", ")
                );
                let incomplete = self.incomplete_reasons();
                if !incomplete.is_empty() {
                    println!(
                        "cargo:warning=Prebuilt runtime is incomplete: {}",
                        incomplete.join(", ")
                    );
                    return false;
                }
                true
            }
            Err(e) => {
                fs::remove_file(&tarball_path).ok();
                println!("cargo:warning=Failed to extract runtime tarball: {}", e);
                false
            }
        }
    }
}

/// How native dependencies are resolved.
///
/// Controlled by the `BOXLITE_DEPS_STUB` environment variable:
/// - unset  → `Source`:   build -sys crates from source, bundle outputs
/// - `1`    → `Stub`:     skip everything, for CI `cargo check`/`cargo clippy`
/// - `2`    → `Prebuilt`: skip -sys builds, download prebuilt from GitHub Releases
enum DepsMode {
    Source,
    Stub,
    Prebuilt,
}

impl DepsMode {
    /// Convert BOXLITE_DEPS_STUB into the native dependency resolution mode.
    fn from_env() -> Self {
        match env::var("BOXLITE_DEPS_STUB").ok().as_deref() {
            Some("2") => Self::Prebuilt,
            Some(_) => Self::Stub,
            None => Self::Source,
        }
    }
}

/// Auto-set BOXLITE_DEPS_STUB=2 when downloaded from a registry (crates.io).
/// Cargo adds .cargo_vcs_info.json to published packages.
fn auto_detect_registry() {
    if env::var("BOXLITE_DEPS_STUB").is_err() {
        let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
        if manifest_dir.join(".cargo_vcs_info.json").exists() {
            // SAFETY: build.rs is single-threaded; no concurrent env var access.
            unsafe { env::set_var("BOXLITE_DEPS_STUB", "2") };
        }
    }
}

// ── Embedded runtime manifest generation ────────────────────────────────

/// Embedded runtime manifest generator.
///
/// Lightweight handle that stores the runtime directory path.
/// Call `generate()` to scan the directory, write `embedded_manifest.rs`,
/// and emit content hashes via `cargo:rustc-env`.
struct EmbeddedManifest {
    runtime_dir: PathBuf,
}

impl EmbeddedManifest {
    const EXCLUDED_BOOT_ASSETS: &'static [&'static str] =
        &["guest-vmlinux", "guest-initramfs.cpio"];

    /// Create a manifest generator for the given runtime directory.
    fn new(runtime_dir: &Path) -> Self {
        Self {
            runtime_dir: runtime_dir.to_path_buf(),
        }
    }

    /// Scan `runtime_dir` for regular files (skipping symlinks, directories,
    /// and standalone boot asset filenames).
    fn scan_entries(&self) -> Vec<(String, PathBuf, u32)> {
        let mut entries = Vec::new();
        if self.runtime_dir.exists() {
            for entry in fs::read_dir(&self.runtime_dir)
                .unwrap_or_else(|e| panic!("Failed to read runtime dir: {}", e))
            {
                let entry = entry.unwrap();
                let path = entry.path();
                let name = entry.file_name().to_string_lossy().to_string();
                if name == PrebuiltRuntime::FILE_MANIFEST
                    || name == PrebuiltRuntime::TARBALL_NAME
                    || Self::EXCLUDED_BOOT_ASSETS.contains(&name.as_str())
                {
                    continue;
                }

                let meta = fs::symlink_metadata(&path).unwrap();
                if !meta.is_file() {
                    continue;
                }

                let mode = Self::file_mode(&path);
                entries.push((name, path, mode));
            }
        }
        // Sort for deterministic code generation and hashing
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        entries
    }

    // ── Private helpers ─────────────────────────────────────────────

    /// Write the generated manifest and emit its build metadata.
    fn emit_manifest(manifest_path: &Path, entries: &[(String, PathBuf, u32)]) {
        Self::write_manifest_rs(manifest_path, entries);
        Self::emit_content_hash(entries);
        if !entries.is_empty() {
            Self::log_summary(entries);
        }
    }

    /// Generate the Rust source included by runtime::embedded.
    fn write_manifest_rs(manifest_path: &Path, entries: &[(String, PathBuf, u32)]) {
        if entries.is_empty() {
            fs::write(
                manifest_path,
                "// Auto-generated by build.rs — no embedded files\n\
                 pub const MANIFEST: &[(&str, u32, &[u8])] = &[];\n",
            )
            .unwrap_or_else(|e| panic!("Failed to write empty manifest: {}", e));
            return;
        }

        let mut code = String::from("// Auto-generated by build.rs — do not edit\n");
        code.push_str("pub const MANIFEST: &[(&str, u32, &[u8])] = &[\n");
        for (name, path, mode) in entries {
            let abs = path.to_string_lossy().replace('\\', "/");
            code.push_str(&format!(
                "    (\"{}\", 0o{:o}, include_bytes!(\"{}\")),\n",
                name, mode, abs
            ));
            println!("cargo:rerun-if-changed={}", path.display());
        }
        code.push_str("];\n");

        fs::write(manifest_path, &code)
            .unwrap_or_else(|e| panic!("Failed to write embedded manifest: {}", e));
    }

    /// Hash manifest names, modes, and bytes for cache invalidation.
    fn emit_content_hash(entries: &[(String, PathBuf, u32)]) {
        let mut hasher = Sha256::new();
        for (name, path, mode) in entries {
            hasher.update(name.as_bytes());
            hasher.update(mode.to_le_bytes());
            let content = fs::read(path)
                .unwrap_or_else(|e| panic!("Failed to read {} for hashing: {}", path.display(), e));
            hasher.update(&content);
        }
        let hash = hex::encode(hasher.finalize());
        let prefix = &hash[..12];
        println!("cargo:rustc-env=BOXLITE_MANIFEST_HASH={}", prefix);
        println!(
            "cargo:rustc-env=BOXLITE_BUILD_PROFILE={}",
            env::var("PROFILE").unwrap()
        );
        println!("cargo:warning=Embedded manifest hash: {}", prefix);
    }

    /// Log the generated embedded runtime size summary.
    fn log_summary(entries: &[(String, PathBuf, u32)]) {
        let total_size: u64 = entries
            .iter()
            .map(|(_, p, _)| fs::metadata(p).map(|m| m.len()).unwrap_or(0))
            .sum();
        println!(
            "cargo:warning=Embedded runtime: {} files, {:.1} MB total",
            entries.len(),
            total_size as f64 / (1024.0 * 1024.0)
        );
    }

    /// Return the Unix permission bits to preserve in the generated manifest.
    fn file_mode(path: &Path) -> u32 {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::metadata(path)
                .map(|metadata| metadata.permissions().mode() & 0o777)
                .unwrap_or(0o644)
        }

        #[cfg(not(unix))]
        {
            let _ = path;
            0o644
        }
    }

    // ── Embedded manifest generation ────────────────────────────────

    /// Top-level entry point for embedded manifest generation.
    ///
    /// When embedding is on and deps are available (Source mode), finds
    /// pre-built shim/guest binaries, copies them to the runtime dir, and
    /// generates an `include_bytes!` manifest for all files in the runtime dir.
    ///
    /// Debug builds skip embedding unless `BOXLITE_EMBED_RUNTIME=1`, so local
    /// CLI/SDK binaries do not absorb a 100MB+ `include_bytes!` payload.
    /// Release and `make dist:*` still embed. Feature-off and Stub stay empty.
    fn generate(&self, mode: &DepsMode, cargo: &CargoBuildContext) {
        let manifest_path = cargo.out_dir().join("embedded_manifest.rs");

        if !embed_runtime_binaries() {
            // Empty payload, but still emit hash/profile rustc-env — embedded.rs
            // always compiles under the default feature and uses env!().
            Self::emit_manifest(&manifest_path, &[]);
            return;
        }

        if matches!(mode, DepsMode::Stub) {
            Self::emit_manifest(&manifest_path, &[]);
            return;
        }

        if matches!(mode, DepsMode::Prebuilt) {
            let entries = self.scan_entries();
            Self::emit_manifest(&manifest_path, &entries);
            return;
        }

        let prebuilt_runtime = PrebuiltRuntime::new(&self.runtime_dir);
        if cargo.is_dependency_build() && prebuilt_runtime.is_complete() {
            let entries = self.scan_entries();
            Self::emit_manifest(&manifest_path, &entries);
            return;
        }

        // Feature enabled: collect pre-built binaries into runtime_dir,
        // then generate include_bytes! for all files.
        let Some(workspace_root) = cargo.workspace_root() else {
            let entries = self.scan_entries();
            Self::emit_manifest(&manifest_path, &entries);
            return;
        };

        fs::create_dir_all(&self.runtime_dir)
            .unwrap_or_else(|e| panic!("Failed to create runtime directory: {}", e));

        let profile = env::var("PROFILE").unwrap();
        let target_dir = CargoBuildContext::target_dir_for_workspace(Some(workspace_root))
            .unwrap_or_else(|| workspace_root.join("target"));

        self.copy_prebuilt_binary(
            "boxlite-shim",
            Self::find_prebuilt_shim(&target_dir, &profile).as_deref(),
        );
        // Lock a single guest architecture for boxlite-guest and its e2fsprogs
        // tools so binaries from different architectures are never mixed.
        // Guest e2fsprogs tools are embedded under distinct names so they never
        // shadow the host mke2fs bundled by bundle_boxlite_deps (disk/ext4.rs).
        let (guest_dir, watched_guest_inputs) =
            Self::resolve_prebuilt_guest_dir(&target_dir, &profile);
        for path in watched_guest_inputs {
            println!("cargo:rerun-if-changed={}", path.display());
        }
        for (dest_name, src_name) in [
            ("boxlite-guest", "boxlite-guest"),
            ("guest-mke2fs", "mke2fs"),
            ("guest-resize2fs", "resize2fs"),
        ] {
            let source = guest_dir
                .as_deref()
                .map(|dir| dir.join(src_name))
                .filter(|path| path.is_file());
            if source.is_none() {
                remove_file_if_exists(&self.runtime_dir.join(dest_name));
            }
            self.copy_prebuilt_binary(dest_name, source.as_deref());
        }

        let entries = self.scan_entries();
        Self::emit_manifest(&manifest_path, &entries);
    }

    /// Copy a pre-built binary into the runtime directory.
    ///
    /// Always overwrites the destination to avoid stale binaries when the source
    /// is rebuilt. Emits `cargo:rerun-if-changed` for the source path so cargo
    /// re-runs build.rs when the binary changes.
    ///
    /// If `source` is `None`, warns and skips — this happens when building
    /// boxlite-shim itself (the binary doesn't exist yet). The embedded manifest
    /// will simply omit it.
    fn copy_prebuilt_binary(&self, name: &str, source: Option<&Path>) {
        let Some(source) = source else {
            println!("cargo:warning={} not found, skipping embed", name);
            return;
        };

        // Re-run build.rs when the source binary changes.
        println!("cargo:rerun-if-changed={}", source.display());

        let dest = self.runtime_dir.join(name);
        fs::copy(source, &dest).unwrap_or_else(|e| {
            panic!(
                "Failed to copy {} -> {}: {}",
                source.display(),
                dest.display(),
                e
            )
        });

        // Ensure boxlite-shim has the hypervisor entitlement on macOS. Cargo's
        // implicit bin-target rebuild (triggered by any `cargo test -p boxlite`)
        // produces an unsigned shim; without this step the embedded copy — and
        // therefore every integration test — would fail with
        // "Hypervisor.framework access denied".
        if name == "boxlite-shim" && cfg!(target_os = "macos") {
            sign_shim_with_entitlements(&dest);
        }

        println!(
            "cargo:warning=Embedded {}: {} ({:.1} MB)",
            name,
            source.display(),
            fs::metadata(&dest).map(|m| m.len()).unwrap_or(0) as f64 / (1024.0 * 1024.0)
        );
    }

    /// Find pre-built boxlite-shim binary for the given build profile.
    ///
    /// Search order:
    /// 1. Native: `target/{profile}/boxlite-shim` (macOS)
    /// 2. Linux gnu: `target/{arch}-unknown-linux-gnu/{profile}/boxlite-shim` (static glibc)
    fn find_prebuilt_shim(target_dir: &Path, profile: &str) -> Option<PathBuf> {
        // Native path (macOS)
        let native = target_dir.join(profile).join("boxlite-shim");
        if native.is_file() {
            return Some(native);
        }

        // Linux gnu (static glibc — Go c-archive is incompatible with musl TLS)
        // Check matching architecture first to avoid picking wrong binary on
        // multi-arch machines.
        for arch in Self::preferred_arches() {
            let gnu = target_dir
                .join(format!("{}-unknown-linux-gnu", arch))
                .join(profile)
                .join("boxlite-shim");
            if gnu.is_file() {
                return Some(gnu);
            }
        }

        None
    }

    /// Resolve a single musl guest output directory for `boxlite-guest` and its
    /// companion e2fsprogs tools (`mke2fs`, `resize2fs`), along with all
    /// candidate paths examined so Cargo re-runs when missing inputs appear.
    ///
    /// Locks the first architecture in `preferred_arches()` that contains at
    /// least one candidate file so a partial preferred-arch build never falls
    /// through to a different architecture.
    fn resolve_prebuilt_guest_dir(
        target_dir: &Path,
        profile: &str,
    ) -> (Option<PathBuf>, Vec<PathBuf>) {
        let mut watched = Vec::new();
        for arch in Self::preferred_arches() {
            let dir = target_dir
                .join(format!("{arch}-unknown-linux-musl"))
                .join(profile);
            let candidates = [
                dir.join("boxlite-guest"),
                dir.join("mke2fs"),
                dir.join("resize2fs"),
            ];
            let has_any = candidates.iter().any(|path| path.is_file());
            watched.extend(candidates);
            if has_any {
                return (Some(dir), watched);
            }
        }

        (None, watched)
    }

    /// Return architecture list with the build target's arch first.
    ///
    /// On multi-arch machines with both x86_64 and aarch64 binaries built,
    /// this ensures we pick the one matching the current build target.
    fn preferred_arches() -> Vec<&'static str> {
        let arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
        match arch.as_str() {
            "aarch64" => vec!["aarch64", "x86_64"],
            "x86_64" => vec!["x86_64", "aarch64"],
            _ => vec!["x86_64", "aarch64"],
        }
    }
}

/// Sign a macOS binary with the hypervisor entitlement (ad-hoc).
///
/// A freshly built shim can be unsigned even when a previous build output was
/// signed by `scripts/build/sign.sh`. Signing the runtime-dir copy here makes
/// the embed step self-sufficient and prevents VM startup failures with
/// "Hypervisor.framework access denied".
fn sign_shim_with_entitlements(binary: &Path) {
    const ENTITLEMENTS: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>com.apple.security.hypervisor</key>
    <true/>
    <key>com.apple.security.cs.disable-library-validation</key>
    <true/>
</dict>
</plist>
"#;

    // codesign's --entitlements needs a real file path; pass a temp plist
    // written next to the binary.
    let plist_path = binary.with_file_name(format!(
        "{}.entitlements.plist",
        binary
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("shim")
    ));
    if let Err(e) = fs::write(&plist_path, ENTITLEMENTS) {
        println!(
            "cargo:warning=failed to write entitlements plist for {}: {}",
            binary.display(),
            e
        );
        return;
    }

    let output = Command::new("codesign")
        .args([
            "-s",
            "-",
            "--force",
            "--entitlements",
            plist_path
                .to_str()
                .expect("entitlements path must be UTF-8"),
            binary.to_str().expect("shim path must be valid UTF-8"),
        ])
        .output();

    let _ = fs::remove_file(&plist_path);

    match output {
        Ok(out) if out.status.success() => {
            println!(
                "cargo:warning=Signed {} with hypervisor entitlement",
                binary.display()
            );
        }
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            println!(
                "cargo:warning=codesign on {} failed ({}): {}",
                binary.display(),
                out.status,
                stderr.trim()
            );
        }
        Err(e) => {
            println!(
                "cargo:warning=codesign could not be spawned for {}: {}",
                binary.display(),
                e
            );
        }
    }
}

#[path = "src/default_runtime_dir.rs"]
mod default_runtime_dir;
use default_runtime_dir::default_runtime_dir;

/// Whether to `include_bytes!` shim/guest into the crate.
///
/// Release always embeds (self-contained dist). Debug does not, unless
/// `BOXLITE_EMBED_RUNTIME=1`, so `make cli` can point at `target/<profile>/runtime`
/// instead of rebuilding the host crate when those binaries change.
fn embed_runtime_binaries() -> bool {
    if env::var("CARGO_FEATURE_EMBEDDED_RUNTIME").is_err() {
        return false;
    }
    match env::var("PROFILE").as_deref() {
        Ok("release") => true,
        _ => env::var("BOXLITE_EMBED_RUNTIME").as_deref() == Ok("1"),
    }
}

/// Remove `path` if it exists, ignoring `NotFound`.
fn remove_file_if_exists(path: &Path) {
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => panic!(
            "Failed to remove stale runtime file {}: {e}",
            path.display()
        ),
    }
}

/// Remove standalone boot asset files from a Source runtime directory.
fn remove_excluded_boot_assets(runtime_dir: &Path) {
    for name in EmbeddedManifest::EXCLUDED_BOOT_ASSETS {
        remove_file_if_exists(&runtime_dir.join(name));
    }
}

/// Collects all FFI dependencies into a single runtime directory.
/// This directory can be used by downstream crates (e.g., Python SDK) to
/// bundle all required libraries and binaries together.
fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=src/default_runtime_dir.rs");
    println!("cargo:rerun-if-env-changed=BOXLITE_DEPS_STUB");
    println!("cargo:rerun-if-env-changed=BOXLITE_EMBED_RUNTIME");
    println!("cargo:rerun-if-env-changed=CARGO_TARGET_DIR");

    auto_detect_registry();

    // Compile KVM smoke test helper (C, Linux only).
    // Rust's libc::ioctl() variadic FFI has ABI issues with some KVM ioctls
    // on nested virtualization, so the smoke test is implemented in C.
    #[cfg(target_os = "linux")]
    {
        println!("cargo:rerun-if-changed=src/kvm_smoke.c");
        cc::Build::new()
            .file("src/kvm_smoke.c")
            .compile("kvm_smoke");
    }

    // Compile seccomp filters at build time (fast, required for include_bytes!())
    compile_seccomp_filters();

    let cargo = CargoBuildContext::new();
    let mode = DepsMode::from_env();

    let runtime_dir = cargo.out_dir().join("runtime");
    let prebuilt_runtime = PrebuiltRuntime::new(&runtime_dir);

    match &mode {
        DepsMode::Stub => {
            // Check-only mode: skip dependency bundling but still generate
            // the embedded manifest (needed for env!() macros in embedded.rs)
            println!("cargo:warning=BOXLITE_DEPS_STUB=1: skipping dependency bundling");
            println!("cargo:runtime_dir=/nonexistent");
            EmbeddedManifest::new(&runtime_dir).generate(&mode, &cargo);
            return;
        }
        DepsMode::Prebuilt => {
            // Download prebuilt runtime from GitHub Releases
            println!("cargo:warning=BOXLITE_DEPS_STUB=2: downloading prebuilt runtime");
            fs::create_dir_all(&runtime_dir)
                .unwrap_or_else(|e| panic!("Failed to create runtime directory: {}", e));
            if !prebuilt_runtime.download() {
                panic!(
                    "Failed to prepare complete prebuilt BoxLite runtime in {}",
                    runtime_dir.display()
                );
            }
            // Embed runtime directory for compile-time fallback by RuntimeBinaryFinder.
            // Runtime override remains BOXLITE_RUNTIME_DIR (read via std::env::var).
            // Compile-time embed is only needed in prebuilt mode.
            println!(
                "cargo:rustc-env=BOXLITE_RUNTIME_DIR={}",
                runtime_dir.display()
            );
        }
        DepsMode::Source => {
            // Normal: decide whether to reuse or fetch a prebuilt runtime before
            // copying any Source-mode outputs so the two sources never mix.
            fs::create_dir_all(&runtime_dir)
                .unwrap_or_else(|e| panic!("Failed to create runtime directory: {}", e));
            let reuse_prebuilt = cargo.is_dependency_build() && prebuilt_runtime.is_complete();
            if embed_runtime_binaries() && cargo.is_dependency_build() && !reuse_prebuilt {
                let incomplete = prebuilt_runtime.incomplete_reasons();
                println!(
                    "cargo:warning=Dependency build has incomplete runtime [{}]; downloading prebuilt runtime",
                    incomplete.join(", ")
                );
                if !prebuilt_runtime.download() {
                    panic!(
                        "Failed to prepare complete prebuilt BoxLite runtime in {}",
                        runtime_dir.display()
                    );
                }
            } else if reuse_prebuilt {
                println!(
                    "cargo:warning=Reusing complete prebuilt runtime in {}",
                    runtime_dir.display()
                );
            } else {
                remove_file_if_exists(&prebuilt_runtime.manifest_path());
                remove_excluded_boot_assets(&runtime_dir);
                let collected = bundle_boxlite_deps(&runtime_dir);
                if !collected.is_empty() {
                    let names: Vec<_> = collected.iter().map(|(name, _)| name.as_str()).collect();
                    println!("cargo:warning=Bundled: {}", names.join(", "));
                }
            }
        }
    };

    // Tell the linker where to find the bundled libraries.
    println!("cargo:rustc-link-search=native={}", runtime_dir.display());

    // libkrun is a Rust staticlib that embeds its own copy of std.
    // When linked into integration test binaries (src/boxlite/tests/), std
    // symbols conflict; --allow-multiple-definition lets the linker pick one.
    // The shim binary needs the same flag — emitted from src/shim/build.rs.
    #[cfg(target_os = "linux")]
    println!("cargo:rustc-link-arg-tests=-Wl,--allow-multiple-definition");

    // Expose the runtime directory to downstream crates (e.g., Python SDK)
    println!("cargo:runtime_dir={}", runtime_dir.display());

    // Generate embedded runtime manifest (include_bytes! for self-contained SDKs)
    EmbeddedManifest::new(&runtime_dir).generate(&mode, &cargo);

    // Debug non-embed: bake a directory so the binary finds shim/guest without
    // BOXLITE_RUNTIME_DIR. In-tree uses the stable symlink dir (guest rebuilds
    // do not force a host crate rebuild). Dependency / crates.io builds use
    // OUT_DIR/runtime, where Prebuilt actually extracts. Process env still wins.
    if !embed_runtime_binaries() {
        let profile = env::var("PROFILE").unwrap_or_else(|_| "debug".to_string());
        let default_dir = default_runtime_dir(
            cargo.is_dependency_build(),
            CargoBuildContext::target_dir_for_workspace(cargo.workspace_root()).as_deref(),
            &runtime_dir,
            &profile,
        );
        println!(
            "cargo:rustc-env=BOXLITE_DEFAULT_RUNTIME_DIR={}",
            default_dir.display()
        );
    }
}
