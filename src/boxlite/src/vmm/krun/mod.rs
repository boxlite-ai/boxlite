//! Libkrun-based engine implementation.

mod constants;
pub mod context;
pub mod engine;
pub mod factory;

use boxlite_shared::{BoxliteError, BoxliteResult};
pub use engine::Krun;
pub use factory::KrunFactory;

pub(crate) fn check_status(label: &str, status: i32) -> BoxliteResult<()> {
    if status < 0 {
        tracing::error!(function = label, status, "libkrun FFI call failed");
        if status == -22 {
            return Err(BoxliteError::Engine(format!(
                "libkrun function '{}' returned EINVAL (-22). Possible causes:\n\
                 - macOS: VM address space limit reached (kern.hv.max_address_spaces)\n\
                 - Invalid rootfs structure (missing kernel or initrd)\n\
                 Run `boxlite list` to check active boxes.",
                label
            )));
        }
        Err(BoxliteError::Engine(format!(
            "libkrun function '{}' failed with status {}",
            label, status
        )))
    } else {
        Ok(())
    }
}

/// Convert a libkrun C status code to `std::io::Result<()>`, preserving negative errno
/// values via [`std::io::Error::from_raw_os_error`].
///
/// Returns `std::io::Result<()>` rather than `BoxliteError` so callers above this FFI
/// boundary can distinguish raw errno values (such as `EAGAIN`, `EBUSY`, `EEXIST`,
/// `EINVAL`, `ENOTSUP`, and `ESHUTDOWN`), which `From<std::io::Error> for BoxliteError`
/// discards.
pub(crate) fn check_errno_status(label: &str, status: i32) -> std::io::Result<()> {
    if status < 0 {
        tracing::error!(function = label, status, "libkrun FFI call failed");
        let err = status
            .checked_neg()
            .map(std::io::Error::from_raw_os_error)
            .unwrap_or_else(|| {
                std::io::Error::other(format!(
                    "libkrun function '{}' failed with status {}",
                    label, status
                ))
            });
        Err(err)
    } else {
        Ok(())
    }
}

#[cfg(test)]
#[path = "../tests/krun.rs"]
mod tests;
