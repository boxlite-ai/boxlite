use std::env;
use std::fs;
use std::path::{Path, PathBuf};

const OUTBOUND_FUNCTIONS: [&str; 5] = [
    "boxlite_network_outbound_snapshot",
    "boxlite_network_outbound_status",
    "boxlite_network_outbound_recovery_status",
    "boxlite_network_replace_outbound_snapshot",
    "boxlite_network_recover_outbound_snapshot",
];

fn main() {
    let crate_dir = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let output_file = crate_dir.join("include/boxlite.h");
    let private_header = crate_dir.join("../go/outbound_revision_ffi.h");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        println!("cargo:rustc-cdylib-link-arg=-Wl,-install_name,@rpath/libboxlite.dylib");
    }

    // Create include directory if it doesn't exist
    fs::create_dir_all(output_file.parent().unwrap()).expect("Failed to create include directory");

    // Load cbindgen configuration from cbindgen.toml
    let config_path = crate_dir.join("cbindgen.toml");
    let config = cbindgen::Config::from_file(&config_path).expect("Failed to load cbindgen.toml");
    check_outbound_header(&crate_dir, &private_header, config.clone());

    // Generate C header from the C SDK crate.
    cbindgen::Builder::new()
        .with_crate(&crate_dir)
        .with_config(config)
        .generate()
        .expect("Unable to generate C bindings")
        .write_to_file(&output_file);

    println!("cargo:rerun-if-changed=src/");
    println!("cargo:rerun-if-changed=cbindgen.toml");
    println!("cargo:rerun-if-changed={}", private_header.display());
}

fn check_outbound_header(crate_dir: &Path, path: &Path, mut config: cbindgen::Config) {
    let excluded = &mut config.export.exclude;
    for name in OUTBOUND_FUNCTIONS {
        assert!(
            excluded.iter().any(|symbol| symbol == name),
            "{name} must be excluded from the public C header"
        );
    }
    excluded.retain(|name| !OUTBOUND_FUNCTIONS.contains(&name.as_str()));

    let mut reference = Vec::new();
    cbindgen::Builder::new()
        .with_crate(crate_dir)
        .with_config(config)
        .generate()
        .expect("Unable to generate the outbound ABI reference")
        .write(&mut reference);
    let reference = String::from_utf8(reference).expect("cbindgen output must be UTF-8");
    let header = fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("Unable to read {}: {error}", path.display()));
    for name in OUTBOUND_FUNCTIONS {
        assert_eq!(
            prototype(&header, name, "private outbound header"),
            prototype(&reference, name, "cbindgen reference"),
            "Outbound FFI signature mismatch for {name}"
        );
    }
}

fn prototype(header: &str, name: &str, source: &str) -> String {
    let marker = format!(" {name}(");
    let mut declarations = header.split_inclusive(';').filter_map(|segment| {
        let (prefix, _) = segment.split_once(&marker)?;
        let start = prefix.rfind('\n').map_or(0, |index| index + 1);
        let declaration = segment[start..].trim();
        if declaration.starts_with('/') {
            return None;
        }
        assert!(
            declaration.ends_with(");"),
            "Invalid declaration for {name} in {source}"
        );
        Some(declaration.split_whitespace().collect())
    });
    let declaration = declarations
        .next()
        .unwrap_or_else(|| panic!("Missing declaration for {name} in {source}"));
    assert!(
        declarations.next().is_none(),
        "Duplicate declaration for {name} in {source}"
    );
    declaration
}
