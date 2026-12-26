//! Registration-only process evidence. Never hash an installation path which
//! may already point to the next release while this process is still serving.
use cp_contracts::rpc::RegisterRunner;
use sha2::{Digest, Sha256};
use std::{io, sync::OnceLock};

fn digest(mut reader: impl io::Read) -> io::Result<String> {
    let mut hash = Sha256::new();
    io::copy(&mut reader, &mut hash)?;
    Ok(format!("sha256:{:x}", hash.finalize()))
}

/// Call at startup before sending the first registration. Retries reuse the
/// same bytes. A failed read permanently prevents this process from registering.
pub fn identify(request: &mut RegisterRunner) -> io::Result<()> {
    request.binary_digest.clear();
    request.binary_digest = executable_digest()?;
    Ok(())
}

pub(crate) fn executable_digest() -> io::Result<String> {
    static RUNNING: OnceLock<io::Result<String>> = OnceLock::new();
    let result = RUNNING.get_or_init(|| {
        #[cfg(target_os = "linux")]
        let path = "/proc/self/exe";
        #[cfg(not(target_os = "linux"))]
        let path = std::env::current_exe()?;
        digest(std::fs::File::open(path)?)
    });
    result
        .as_ref()
        .cloned()
        .map_err(|e| io::Error::new(e.kind(), "cannot identify running executable"))
}

#[test]
fn hashes_bytes_instead_of_file_metadata() {
    assert_eq!(
        digest(&b"abc"[..]).unwrap(),
        "sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn registration_retries_preserve_identity() {
    let mut r = RegisterRunner::default();
    identify(&mut r).unwrap();
    let first = r.binary_digest.clone();
    assert!(cp_contracts::runner::valid_binary_digest(&first));
    identify(&mut r).unwrap();
    assert_eq!(first, r.binary_digest);
}
