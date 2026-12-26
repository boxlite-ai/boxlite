// Linker config and build-time boot asset embedding for the shim binary.
// boxlite is rlib-only post-#494, so link-args targeted at bins must be
// emitted from this crate, not boxlite's build.rs.

#[path = "build_initramfs.rs"]
mod build_initramfs;
#[path = "build_kernel.rs"]
mod build_kernel;

use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

fn target_dir_for_workspace(workspace_root: &Path) -> PathBuf {
    match env::var_os("CARGO_TARGET_DIR").filter(|value| !value.is_empty()) {
        Some(raw) => {
            let path = PathBuf::from(raw);
            if path.is_relative() {
                workspace_root.join(path)
            } else {
                path
            }
        }
        None => workspace_root.join("target"),
    }
}

fn remove_if_exists(path: &Path) {
    if let Err(error) = fs::remove_file(path)
        && error.kind() != io::ErrorKind::NotFound
    {
        panic!("Failed to remove stale {}: {error}", path.display());
    }
}

fn prepare_kernel_expr(target_dir: &Path, workspace_root: &Path, out_dir: &Path) -> String {
    let env_override = env::var_os("VMM_KERNEL");
    let resolved = build_kernel::resolve_guest_kernel(
        target_dir,
        Some(workspace_root),
        env_override.as_deref(),
    )
    .unwrap_or_else(|e| {
        panic!(
            "Failed to resolve {}: {e}",
            build_kernel::GUEST_KERNEL_FILENAME
        )
    });
    for path in &resolved.watched_paths {
        println!("cargo:rerun-if-changed={}", path.display());
    }

    match build_kernel::sync_guest_kernel(&resolved, out_dir) {
        Ok(Some(dest)) => {
            let source = resolved
                .source
                .as_deref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "<unknown>".to_string());
            println!(
                "cargo:warning=Embedding {}: {source} ({:.1} MB)",
                build_kernel::GUEST_KERNEL_FILENAME,
                fs::metadata(&dest).map(|m| m.len()).unwrap_or(0) as f64 / (1024.0 * 1024.0)
            );
            format!(
                "Some(include_bytes!(concat!(env!(\"OUT_DIR\"), \"/{}\")))",
                build_kernel::GUEST_KERNEL_FILENAME
            )
        }
        Ok(None) => {
            let checked: Vec<String> = resolved
                .watched_paths
                .iter()
                .map(|p| p.display().to_string())
                .collect();
            println!(
                "cargo:warning=Guest kernel not found (checked {}); embedding BUILTIN_KERNEL=None \
                 (run `make vmm:boot:host` or set VMM_KERNEL)",
                checked.join(", ")
            );
            "None".to_string()
        }
        Err(e) => {
            panic!(
                "Failed to sync {} into {}: {e}",
                build_kernel::GUEST_KERNEL_FILENAME,
                out_dir.display()
            );
        }
    }
}

fn prepare_initramfs_expr(target_dir: &Path, profile: &str, out_dir: &Path) -> String {
    let inputs = build_initramfs::resolve_guest_inputs(target_dir, profile, &["x86_64"]);
    for path in &inputs.watched_paths {
        println!("cargo:rerun-if-changed={}", path.display());
    }

    match build_initramfs::sync_guest_initramfs(&inputs, out_dir) {
        Ok(Some(dest)) => {
            let arch = inputs.arch.as_deref().unwrap_or("unknown");
            println!(
                "cargo:warning=Embedding {} ({arch}): {:.1} MB",
                build_initramfs::GUEST_INITRAMFS_FILENAME,
                fs::metadata(&dest).map(|m| m.len()).unwrap_or(0) as f64 / (1024.0 * 1024.0)
            );
            format!(
                "Some(include_bytes!(concat!(env!(\"OUT_DIR\"), \"/{}\")))",
                build_initramfs::GUEST_INITRAMFS_FILENAME
            )
        }
        Ok(None) => {
            println!(
                "cargo:warning=Guest initramfs inputs incomplete for profile '{profile}' \
                 (expected boxlite-guest, mke2fs, resize2fs under \
                 {}/x86_64-unknown-linux-musl/{profile}); embedding BUILTIN_INITRAMFS=None",
                target_dir.display()
            );
            "None".to_string()
        }
        Err(e) => {
            panic!(
                "Failed to sync {} into {}: {e}",
                build_initramfs::GUEST_INITRAMFS_FILENAME,
                out_dir.display()
            );
        }
    }
}

fn emit_builtin_boot_assets() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=build_initramfs.rs");
    println!("cargo:rerun-if-changed=build_kernel.rs");
    println!("cargo:rerun-if-env-changed=BOXLITE_DEPS_STUB");
    println!("cargo:rerun-if-env-changed=CARGO_TARGET_DIR");
    println!("cargo:rerun-if-env-changed=VMM_KERNEL");

    let out_dir = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR must be set"));
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let is_stub = env::var("BOXLITE_DEPS_STUB").as_deref() == Ok("1");

    let (kernel_expr, initramfs_expr) =
        if is_stub || !build_kernel::target_supports_guest_kernel(&target_os, &target_arch) {
            remove_if_exists(&out_dir.join(build_kernel::GUEST_KERNEL_FILENAME));
            remove_if_exists(&out_dir.join(build_initramfs::GUEST_INITRAMFS_FILENAME));
            ("None".to_string(), "None".to_string())
        } else {
            let manifest_dir =
                PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
            let workspace_root = manifest_dir
                .parent()
                .and_then(Path::parent)
                .expect("src/shim must sit two levels below the workspace root");
            let target_dir = target_dir_for_workspace(workspace_root);
            let profile = env::var("PROFILE").unwrap_or_else(|_| "debug".to_string());

            (
                prepare_kernel_expr(&target_dir, workspace_root, &out_dir),
                prepare_initramfs_expr(&target_dir, &profile, &out_dir),
            )
        };

    // Emit `static` items (not `const`) so `include_bytes!` produces a single
    // `.rodata` allocation shared by `main.rs` and `NativeVmmInstance::run()`
    // (`src/boxlite/src/vmm/native/engine.rs`).
    let contents = format!(
        "// Generated by build.rs — do not edit.\n\
         pub static BUILTIN_KERNEL: Option<&'static [u8]> = {kernel_expr};\n\
         pub static BUILTIN_INITRAMFS: Option<&'static [u8]> = {initramfs_expr};\n"
    );
    let generated_path = out_dir.join("builtin_boot_assets.rs");
    fs::write(&generated_path, contents).unwrap_or_else(|e| {
        panic!("Failed to write {}: {e}", generated_path.display());
    });
}

fn main() {
    // rpath: shim dlopen's libkrunfw.<X>.dylib (collected next to it in
    // the runtime directory) at runtime via libkrun's loader.
    #[cfg(target_os = "macos")]
    println!("cargo:rustc-link-arg=-Wl,-rpath,@loader_path");
    #[cfg(target_os = "linux")]
    println!("cargo:rustc-link-arg=-Wl,-rpath,$ORIGIN");

    // libkrun is a Rust staticlib that embeds its own copy of std; the shim
    // binary that links it needs --allow-multiple-definition so the linker
    // tolerates the duplicate std symbols.
    #[cfg(target_os = "linux")]
    println!("cargo:rustc-link-arg=-Wl,--allow-multiple-definition");

    emit_builtin_boot_assets();
}
