//! Boot assets embedded into the `boxlite-shim` binary at build time.

include!(concat!(env!("OUT_DIR"), "/builtin_boot_assets.rs"));
