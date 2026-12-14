//! Internal revision control ABI for the Go coordinator and Runner.
use super::*;
use boxlite::litebox::outbound_control::{self, ReadMode};
use boxlite::net::{
    OutboundReplaceOutcome, OutboundReplacement, OutboundRevision, OutboundSnapshot,
};

#[cfg(test)]
#[path = "../tests/outbound_revision.rs"]
mod tests;

/// Mode 0 reads status, 1 reads boot-bound Runner status and 2 reads only the
/// saved policy and revision. Mode 2 never queries the live network backend.
/// On success, release *out_json with boxlite_free_string. On error it is NULL.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_network_outbound_status(
    network: *mut CBoxNetworkHandle,
    read_mode: u8,
    out_json: *mut *mut c_char,
    out_error: *mut CBoxliteError,
) -> BoxliteErrorCode {
    unsafe {
        read_json(network, out_json, out_error, |network| {
            let mode = match read_mode {
                0 => ReadMode::Status,
                1 => ReadMode::Recovery,
                2 => ReadMode::Snapshot,
                _ => {
                    return Err(BoxliteError::InvalidArgument(
                        "read_mode must be 0, 1 or 2".into(),
                    ));
                }
            };
            network
                .tokio_rt
                .block_on(outbound_control::read(&network.handle, mode))
        })
    }
}

/// Apply a trusted coordinator's complete policy and fresh candidate revision.
/// Inputs are borrowed UTF-8 strings for the call; revisions are outside policy JSON.
/// A NULL boot selects ordinary replacement. A supplied boot must be a valid token.
/// Ok with *out_applied=1 means applied; Ok with 0 means the precondition failed.
/// *out_applied is initialized to 0 before input validation.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_network_replace_outbound_snapshot(
    network: *mut CBoxNetworkHandle,
    boot_id: *const c_char,
    expected_revision: *const c_char,
    candidate_revision: *const c_char,
    policy_json: *const c_char,
    out_applied: *mut u8,
    out_error: *mut CBoxliteError,
) -> BoxliteErrorCode {
    let result = (|| {
        if out_applied.is_null() {
            return Err(null_pointer_error("out_applied"));
        }
        unsafe {
            *out_applied = 0;
        }
        let network = unsafe { network.as_ref() }.ok_or_else(|| null_pointer_error("network"))?;
        let mut replacement = OutboundReplacement::new(
            unsafe { revision(expected_revision, "expected_revision") }?,
            OutboundSnapshot {
                policy: unsafe { parse_policy(policy_json) }?,
                revision: unsafe { revision(candidate_revision, "candidate_revision") }?,
            },
        )?;
        if !boot_id.is_null() {
            replacement = replacement.with_boot(unsafe { revision(boot_id, "boot_id") }?);
        }
        let outcome = network
            .tokio_rt
            .block_on(outbound_control::replace(&network.handle, replacement))?;
        unsafe {
            *out_applied = u8::from(outcome == OutboundReplaceOutcome::Applied);
        }
        Ok(())
    })();
    policy_result(result, out_error)
}

unsafe fn revision(value: *const c_char, name: &str) -> Result<OutboundRevision, BoxliteError> {
    if value.is_null() {
        return Err(null_pointer_error(name));
    }
    let value = unsafe { CStr::from_ptr(value) }
        .to_str()
        .map_err(|_| BoxliteError::InvalidArgument(format!("{name} must be UTF-8")))?;
    OutboundRevision::parse(value)
}

unsafe fn read_json<T: serde::Serialize>(
    network: *mut CBoxNetworkHandle,
    out_json: *mut *mut c_char,
    out_error: *mut CBoxliteError,
    read: impl FnOnce(&BoxNetworkHandle) -> Result<T, BoxliteError>,
) -> BoxliteErrorCode {
    let result = (|| {
        if out_json.is_null() {
            return Err(null_pointer_error("out_json"));
        }
        unsafe {
            *out_json = ptr::null_mut();
        }
        let network = unsafe { network.as_ref() }.ok_or_else(|| null_pointer_error("network"))?;
        let value = read(network)?;
        let json = serde_json::to_string(&value).map_err(|error| {
            BoxliteError::Internal(format!("serialize outbound response: {error}"))
        })?;
        let json = CString::new(json)
            .map_err(|_| BoxliteError::Internal("outbound response contains NUL".into()))?;
        unsafe {
            *out_json = json.into_raw();
        }
        Ok(())
    })();
    policy_result(result, out_error)
}
