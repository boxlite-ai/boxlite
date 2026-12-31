//! C ABI for `boxlite::runtime::advanced_options::AdvancedBoxOptions`.
//!
//! Mirrors the core model: advanced knobs (capabilities, security, mount
//! isolation, health check) live under `BoxOptions.advanced`, never directly on the box. Build a
//! `CAdvancedBoxOptions` handle via `boxlite_advanced_options_new`, toggle the
//! sandbox with `boxlite_advanced_options_set_security_enabled`, then apply it
//! to a `CBoxliteOptions` via `boxlite_options_set_advanced`.

use boxlite::experimental::custom_kernel::KernelOptions;
use std::os::raw::{c_char, c_int};

use boxlite::runtime::advanced_options::{
    AdvancedBoxOptions, ContainerCapabilities, NetworkPolicy, NetworkRateLimit, SecurityOptions,
};

use crate::error::{BoxliteErrorCode, FFIError, null_pointer_error, write_error};
use crate::util::c_str_to_string;
use crate::{CAdvancedBoxOptions, CBoxliteError};

/// Bandwidth caps for a box's network interface, from the box's point of view:
/// `tx_kbps` limits what the box sends (guest to internet), `rx_kbps` what
/// reaches it (internet to guest).
///
/// Zero leaves a direction unset. Burst allowances, packet-rate and connection
/// limits are platform policy and have no field here.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CNetworkRateLimit {
    /// Guest to internet cap in kilobits per second (0 = unset).
    pub tx_kbps: u64,
    /// Internet to guest cap in kilobits per second (0 = unset).
    pub rx_kbps: u64,
}

impl CNetworkRateLimit {
    pub(crate) fn from_applied(limit: NetworkRateLimit) -> Self {
        Self {
            tx_kbps: limit.tx_kbps.unwrap_or(0),
            rx_kbps: limit.rx_kbps.unwrap_or(0),
        }
    }
}

/// Set per-direction bandwidth caps on `opts`.
///
/// Passing `NULL` for `limit` clears any previously configured caps. A value
/// the bridge cannot represent returns `InvalidArgument`, writes an error to
/// `out_error`, and leaves the previous caps unchanged.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_advanced_options_set_network_rate_limit(
    opts: *mut CAdvancedBoxOptions,
    limit: *const CNetworkRateLimit,
    out_error: *mut CBoxliteError,
) -> BoxliteErrorCode {
    let result = (|| {
        let handle = unsafe { opts.as_mut() }.ok_or_else(|| null_pointer_error("opts"))?;
        let Some(raw) = (unsafe { limit.as_ref() }) else {
            handle.options.network_rate_limit = NetworkRateLimit::default();
            return Ok(());
        };
        let parsed = NetworkRateLimit {
            tx_kbps: (raw.tx_kbps > 0).then_some(raw.tx_kbps),
            rx_kbps: (raw.rx_kbps > 0).then_some(raw.rx_kbps),
        };
        parsed.validate()?;
        handle.options.network_rate_limit = parsed;
        Ok(())
    })();
    match result {
        Ok(()) => BoxliteErrorCode::Ok,
        Err(error) => {
            let code = crate::error::error_to_code(&error);
            unsafe { write_error(out_error, error) };
            code
        }
    }
}

/// Select the VMM backend for a new box (`"libkrun"` or `"native"`).
///
/// Passing `NULL` or an empty string resets the VMM to the runtime default
/// (`None`). Invalid or non-UTF-8 values return `InvalidArgument`, write an
/// error to `out_error`, and leave the previous VMM selection unchanged.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_advanced_options_set_vmm(
    opts: *mut CAdvancedBoxOptions,
    vmm: *const c_char,
    out_error: *mut CBoxliteError,
) -> BoxliteErrorCode {
    let result = (|| {
        let handle = unsafe { opts.as_mut() }.ok_or_else(|| null_pointer_error("opts"))?;
        if vmm.is_null() {
            handle.options.vmm = None;
            return Ok(());
        }
        let vmm = unsafe { c_str_to_string(vmm) }
            .map_err(|_| boxlite::BoxliteError::InvalidArgument("vmm is not valid UTF-8".into()))?;
        if vmm.is_empty() {
            handle.options.vmm = None;
            return Ok(());
        }
        let parsed = boxlite::VmmKind::parse_selectable(&vmm)?;
        handle.options.vmm = Some(parsed);
        Ok(())
    })();
    match result {
        Ok(()) => BoxliteErrorCode::Ok,
        Err(error) => {
            let code = crate::error::error_to_code(&error);
            unsafe { write_error(out_error, error) };
            code
        }
    }
}

/// Set nested virtualization for a new box. Runtime experimental authorization
/// is checked by create; the value is saved with the existing BoxConfig.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_advanced_options_set_nested_virtualization(
    opts: *mut CAdvancedBoxOptions,
    enabled: c_int,
) -> BoxliteErrorCode {
    let Some(handle) = (unsafe { opts.as_mut() }) else {
        return BoxliteErrorCode::InvalidArgument;
    };
    handle.options.nested_virtualization = enabled != 0;
    BoxliteErrorCode::Ok
}

/// Set an absolute host kernel path (RC). The runtime must enable custom-kernel.
/// Copies the path; invalid input leaves the previous option unchanged.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_advanced_options_set_kernel_path(
    opts: *mut CAdvancedBoxOptions,
    path: *const c_char,
    out_error: *mut FFIError,
) -> BoxliteErrorCode {
    let result = (|| {
        let handle = unsafe { opts.as_mut() }.ok_or_else(|| null_pointer_error("opts"))?;
        if path.is_null() {
            return Err(null_pointer_error("path"));
        }
        let path = unsafe { c_str_to_string(path) }.map_err(|_| {
            boxlite::BoxliteError::InvalidArgument("path is not valid UTF-8".into())
        })?;
        let kernel = KernelOptions::new(path);
        if !kernel.path.is_absolute() || !kernel.path.is_file() {
            return Err(boxlite::BoxliteError::Config(
                "custom kernel must be an absolute regular file".into(),
            ));
        }
        handle.options.kernel = Some(kernel);
        Ok(())
    })();
    match result {
        Ok(()) => BoxliteErrorCode::Ok,
        Err(error) => {
            let code = crate::error::error_to_code(&error);
            unsafe { write_error(out_error, error) };
            code
        }
    }
}

/// Opaque handle wrapping an `AdvancedBoxOptions`. Allocated via
/// `boxlite_advanced_options_new`, freed via `boxlite_advanced_options_free`.
pub struct AdvancedBoxOptionsHandle {
    pub options: AdvancedBoxOptions,
}

/// Allocate a `CAdvancedBoxOptions` initialized to `AdvancedBoxOptions::default()`
/// (secure-by-default security profile, mount isolation off, no health check).
///
/// Sets `*out_opts` to the new handle on `Ok`. The caller owns the handle and
/// must release it via `boxlite_advanced_options_free` once it has been applied
/// to a `CBoxliteOptions` via `boxlite_options_set_advanced` (or if no longer
/// needed).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_advanced_options_new(
    out_opts: *mut *mut CAdvancedBoxOptions,
    out_error: *mut FFIError,
) -> BoxliteErrorCode {
    unsafe {
        if out_opts.is_null() {
            write_error(out_error, null_pointer_error("out_opts"));
            return BoxliteErrorCode::InvalidArgument;
        }
        let handle = Box::new(AdvancedBoxOptionsHandle {
            options: AdvancedBoxOptions::default(),
        });
        *out_opts = Box::into_raw(handle);
        BoxliteErrorCode::Ok
    }
}

/// Release a `CAdvancedBoxOptions` previously returned by
/// `boxlite_advanced_options_new`. Null is a no-op.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_advanced_options_free(opts: *mut CAdvancedBoxOptions) {
    if opts.is_null() {
        return;
    }
    unsafe {
        drop(Box::from_raw(opts));
    }
}

/// Toggle the box's sandbox on the advanced options. `enabled` != 0 selects the
/// fully-isolated profile (`SecurityOptions::enabled()`, also the default when
/// this is never called); 0 selects `SecurityOptions::disabled()` (master
/// switch off, every sub-protection off — for debugging or environments that
/// genuinely can't sandbox). Null `opts` is a no-op.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_advanced_options_set_security_enabled(
    opts: *mut CAdvancedBoxOptions,
    enabled: c_int,
) {
    if opts.is_null() {
        return;
    }
    unsafe {
        (*opts).options.security = if enabled != 0 {
            SecurityOptions::enabled()
        } else {
            SecurityOptions::disabled()
        };
    }
}

/// Replace the capabilities added to BoxLite's Docker-compatible baseline.
///
/// A zero count clears the list. Negative counts, null handles, null arrays
/// with a positive count, null elements, and invalid UTF-8 fail closed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_advanced_options_set_capabilities_add(
    opts: *mut CAdvancedBoxOptions,
    capabilities: *const *const c_char,
    count: c_int,
) -> BoxliteErrorCode {
    set_capability_list(opts, capabilities, count, |caps, values| {
        caps.add = values;
    })
}

/// Replace the capabilities removed from the container capability set.
///
/// A zero count clears the list. Negative counts, null handles, null arrays
/// with a positive count, null elements, and invalid UTF-8 fail closed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_advanced_options_set_capabilities_drop(
    opts: *mut CAdvancedBoxOptions,
    capabilities: *const *const c_char,
    count: c_int,
) -> BoxliteErrorCode {
    set_capability_list(opts, capabilities, count, |caps, values| {
        caps.drop = values;
    })
}

const INVALID_CAPABILITY_INPUT: &str = "<invalid C capability input>";

/// Enable full capabilities and writable kernel mounts inside the guest only.
/// Runner sandbox security is unchanged. Returns InvalidArgument for a null
/// handle or a conflicting explicit capability policy.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_advanced_options_set_privileged(
    opts: *mut CAdvancedBoxOptions,
    enabled: c_int,
) -> BoxliteErrorCode {
    let Some(handle) = (unsafe { opts.as_mut() }) else {
        return BoxliteErrorCode::InvalidArgument;
    };
    if enabled != 0
        && handle.options.capabilities().is_some_and(|caps| {
            !caps.drop.is_empty()
                || caps.add.len() != 1
                || !matches!(caps.add[0].to_ascii_uppercase().as_str(), "ALL" | "CAP_ALL")
        })
    {
        return BoxliteErrorCode::InvalidArgument;
    }
    handle.options.set_privileged(enabled != 0);
    BoxliteErrorCode::Ok
}

fn set_capability_list(
    handle: *mut CAdvancedBoxOptions,
    capabilities: *const *const c_char,
    count: c_int,
    assign: impl FnOnce(&mut ContainerCapabilities, Vec<String>),
) -> BoxliteErrorCode {
    let Some(handle) = (unsafe { handle.as_mut() }) else {
        return BoxliteErrorCode::InvalidArgument;
    };

    let mut current = handle.options.capabilities().cloned().unwrap_or_default();

    let parse_result = match parse_capability_array(capabilities, count) {
        Ok(values) => {
            assign(&mut current, values);
            BoxliteErrorCode::Ok
        }
        Err(()) => {
            // Keep the handle invalid if a caller ignores the return code. The
            // subsequent BoxOptions::sanitize call then rejects the policy
            // instead of silently falling back to the baseline.
            assign(&mut current, vec![INVALID_CAPABILITY_INPUT.to_string()]);
            BoxliteErrorCode::InvalidArgument
        }
    };

    // Only reachable if this handle's options were already resolved (used to
    // build a box request) — not possible through this C API today, since
    // `boxlite_options_set_advanced` clones the options rather than resolving
    // this handle directly, but fail closed rather than silently keep stale
    // capabilities if that ever changes.
    if handle.options.set_capabilities(Some(current)).is_err() {
        return BoxliteErrorCode::InvalidArgument;
    }

    parse_result
}

fn parse_capability_array(
    capabilities: *const *const c_char,
    count: c_int,
) -> Result<Vec<String>, ()> {
    if count < 0 {
        return Err(());
    }
    if count == 0 {
        return Ok(Vec::new());
    }
    if capabilities.is_null() {
        return Err(());
    }

    let mut values = Vec::with_capacity(count as usize);
    unsafe {
        for index in 0..count {
            let capability = *capabilities.add(index as usize);
            if capability.is_null() {
                return Err(());
            }
            values.push(c_str_to_string(capability).map_err(|_| ())?);
        }
    }
    Ok(values)
}

/// Platform network policy for Runner-internal create and restore.
///
/// Excluded from the public header: only the Runner bridge declares it. Every
/// field is `0` = unset; see `boxlite::runtime::advanced_options::NetworkPolicy`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct CNetworkPolicy {
    pub tx_kbps: u64,
    pub rx_kbps: u64,
    pub tx_burst_bytes: u64,
    pub rx_burst_bytes: u64,
    pub tx_pps: u64,
    pub rx_pps: u64,
    pub max_active_connections: u64,
    pub max_new_cps: u64,
    pub cps_burst: u64,
}

/// Read and validate the policy a trusted Runner must hand every managed task.
/// A missing pointer or an invalid value fails before anything is dispatched.
pub(crate) unsafe fn parse_network_policy(
    policy: *const CNetworkPolicy,
    out_error: *mut FFIError,
) -> Result<NetworkPolicy, BoxliteErrorCode> {
    let Some(policy) = (unsafe { policy.as_ref() }) else {
        unsafe { write_error(out_error, null_pointer_error("network policy")) };
        return Err(BoxliteErrorCode::InvalidArgument);
    };
    let policy = NetworkPolicy {
        tx_kbps: policy.tx_kbps,
        rx_kbps: policy.rx_kbps,
        tx_burst_bytes: policy.tx_burst_bytes,
        rx_burst_bytes: policy.rx_burst_bytes,
        tx_pps: policy.tx_pps,
        rx_pps: policy.rx_pps,
        max_active_connections: policy.max_active_connections,
        max_new_cps: policy.max_new_cps,
        cps_burst: policy.cps_burst,
    };
    match policy.validate() {
        Ok(()) => Ok(policy),
        Err(error) => {
            let code = crate::error::error_to_code(&error);
            unsafe { write_error(out_error, error) };
            Err(code)
        }
    }
}
