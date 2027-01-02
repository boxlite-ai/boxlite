use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=bpf/memory_pressure.bpf.c");
    println!("cargo:rerun-if-env-changed=BPF_CLANG");
    if env::var_os("CARGO_FEATURE_EBPF_MEMORY_PRESSURE").is_none()
        || env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("linux")
    {
        return;
    }
    let output = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR is set"))
        .join("memory_pressure.bpf.o");
    let compiler = bpf_compiler();
    let compiled = Command::new(&compiler)
        .args(["-target", "bpf", "-O2", "-g", "-Wall"])
        .arg("-c")
        .arg("bpf/memory_pressure.bpf.c")
        .arg("-o")
        .arg(&output)
        .output()
        .unwrap_or_else(|error| {
            panic!("could not run BPF compiler {}: {error}", compiler.display())
        });
    if !compiled.status.success() {
        panic!(
            "BPF compilation failed using {}. Set BPF_CLANG to a clang with the BPF backend (on macOS, install Homebrew llvm). {}",
            compiler.display(),
            String::from_utf8_lossy(&compiled.stderr)
        );
    }
    assert!(
        output.metadata().is_ok_and(|metadata| metadata.len() > 0),
        "BPF compiler produced no object at {}",
        output.display()
    );
    println!(
        "cargo:rustc-env=BOXLITE_MEMORY_BPF_OBJECT={}",
        output.display()
    );
}

// Apple clang has no BPF backend. Homebrew keeps LLVM outside the default PATH.
fn bpf_compiler() -> PathBuf {
    if let Some(path) = env::var_os("BPF_CLANG") {
        return path.into();
    }
    if cfg!(target_os = "macos") {
        if let Ok(output) = Command::new("brew").args(["--prefix", "llvm"]).output() {
            if output.status.success() {
                let prefix = String::from_utf8_lossy(&output.stdout);
                let clang = PathBuf::from(prefix.trim()).join("bin/clang");
                if clang.is_file() {
                    return clang;
                }
            }
        }
    }
    "clang".into()
}
