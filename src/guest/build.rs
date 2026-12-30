use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=bpf/memory_pressure.bpf.c");
    println!("cargo:rerun-if-env-changed=BPF_CLANG");
    if env::var_os("CARGO_FEATURE_EBPF_MEMORY_PRESSURE").is_none() {
        return;
    }
    let output = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR is set"))
        .join("memory_pressure.bpf.o");
    let compiler = env::var_os("BPF_CLANG").unwrap_or_else(|| "clang".into());
    let compiled = Command::new(&compiler)
        .args(["-target", "bpf", "-O2", "-g", "-Wall"])
        .arg("-c")
        .arg("bpf/memory_pressure.bpf.c")
        .arg("-o")
        .arg(&output)
        .output()
        .unwrap_or_else(|error| {
            panic!(
                "could not run BPF compiler {}: {error}",
                PathBuf::from(&compiler).display()
            )
        });
    if !compiled.status.success() {
        panic!(
            "BPF compilation failed using {}: {}",
            PathBuf::from(&compiler).display(),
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
