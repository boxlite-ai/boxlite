//! Builds the static executable the sandbox tests run inside bwrap.

use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=jailer-probe.rs");

    // The sandbox exposes neither a host shell nor its loader, so the probe
    // links statically. Tests read its path at compile time; other hosts get
    // the path without the file, because bwrap tests there skip before using it.
    let probe = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("jailer-probe");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux") {
        let rustc = env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
        let status = Command::new(rustc)
            .args([
                "--edition=2024",
                "-O",
                "-C",
                "target-feature=+crt-static",
                "-C",
                "relocation-model=static",
                "jailer-probe.rs",
                "-o",
            ])
            .arg(&probe)
            .status()
            .unwrap_or_else(|error| {
                panic!(
                    "Failed to start the Rust compiler for the sandbox test probe: {}",
                    error
                )
            });
        assert!(status.success(), "Failed to compile the sandbox test probe");
    }
    println!(
        "cargo:rustc-env=BOXLITE_TEST_JAILER_PROBE={}",
        probe.display()
    );
}
