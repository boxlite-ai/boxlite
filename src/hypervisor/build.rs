// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! Lets an x86_64 Mac compile this crate without a VM backend when
//! `BOXLITE_NO_VM_BACKEND` is set, so backend-independent unit tests can run there.

use std::env;

fn main() {
    println!("cargo::rustc-check-cfg=cfg(boxlite_no_vm_backend)");
    println!("cargo::rerun-if-env-changed=BOXLITE_NO_VM_BACKEND");
    let x86_64_mac = env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos")
        && env::var("CARGO_CFG_TARGET_ARCH").as_deref() == Ok("x86_64");
    if x86_64_mac && env::var_os("BOXLITE_NO_VM_BACKEND").is_some() {
        println!("cargo::rustc-cfg=boxlite_no_vm_backend");
    }
}
