//! Additive revision control ABI; existing policy setters and error codes stay stable.
use super::*;
use boxlite::net::{
    CompleteOutboundPolicy, HostedOutboundCommand, OutboundPolicyError, OutboundReplaceOutcome,
    OutboundReplacement, OutboundRevision, OutboundSnapshot,
};

#[cfg(test)]
#[path = "../tests/outbound_revision.rs"]
mod tests;

/// Read assigned host bindings as a JSON array or null when unknown.
/// On success, release *out_json with boxlite_free_string. On error it is NULL.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_network_published_ports(
    network: *mut CBoxNetworkHandle,
    out_json: *mut *mut c_char,
    out_error: *mut CBoxliteError,
) -> BoxliteErrorCode {
    unsafe {
        read_json(network, out_json, out_error, |network| {
            network.tokio_rt.block_on(network.handle.published_ports())
        })
    }
}

/// Read persisted policy and revision as JSON, without claiming live confirmation.
/// On success, release *out_json with boxlite_free_string. On error it is NULL.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_network_outbound_snapshot(
    network: *mut CBoxNetworkHandle,
    out_json: *mut *mut c_char,
    out_error: *mut CBoxliteError,
) -> BoxliteErrorCode {
    unsafe {
        read_json(network, out_json, out_error, |network| {
            network
                .tokio_rt
                .block_on(network.handle.outbound_snapshot())
        })
    }
}

/// Read durable/live status and pending evidence without changing policy or booting a VM.
/// On success, release *out_json with boxlite_free_string. On error it is NULL.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_network_outbound_status(
    network: *mut CBoxNetworkHandle,
    out_json: *mut *mut c_char,
    out_error: *mut CBoxliteError,
) -> BoxliteErrorCode {
    unsafe {
        read_json(network, out_json, out_error, |network| {
            network.tokio_rt.block_on(network.handle.outbound_status())
        })
    }
}

/// Read the private recovery snapshot and boot identity as JSON.
/// On success, release *out_json with boxlite_free_string. On error it is NULL.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_network_outbound_recovery_status(
    network: *mut CBoxNetworkHandle,
    out_json: *mut *mut c_char,
    out_error: *mut CBoxliteError,
) -> BoxliteErrorCode {
    unsafe {
        read_json(network, out_json, out_error, |network| {
            network
                .tokio_rt
                .block_on(network.handle.outbound_recovery_status())
        })
    }
}

/// Read a complete persisted snapshot, including deny rules and admission mode.
/// Release a successful response with boxlite_free_string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_network_complete_outbound_snapshot(
    network: *mut CBoxNetworkHandle,
    out_json: *mut *mut c_char,
    out_error: *mut CBoxliteError,
) -> BoxliteErrorCode {
    unsafe {
        read_json(network, out_json, out_error, |network| {
            network
                .tokio_rt
                .block_on(network.handle.complete_outbound_snapshot())
        })
    }
}

/// Read complete durable and live observations without applying a policy.
/// Release a successful response with boxlite_free_string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_network_complete_outbound_status(
    network: *mut CBoxNetworkHandle,
    out_json: *mut *mut c_char,
    out_error: *mut CBoxliteError,
) -> BoxliteErrorCode {
    unsafe {
        read_json(network, out_json, out_error, |network| {
            network
                .tokio_rt
                .block_on(network.handle.complete_outbound_status())
        })
    }
}

/// Read complete status, including nullable Cloud snapshots and Runner persistence.
/// Free a successful response with boxlite_free_string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_network_outbound_policy_status(
    network: *mut CBoxNetworkHandle,
    out_json: *mut *mut c_char,
    out_error: *mut CBoxliteError,
) -> BoxliteErrorCode {
    unsafe {
        read_json(network, out_json, out_error, |network| {
            network
                .tokio_rt
                .block_on(network.handle.outbound_policy_status())
        })
    }
}

/// Replace complete policy and return current status. Native replacement enforces the
/// supplied or current revision atomically. Cloud checks a supplied revision before
/// sending the write. Free a successful readback with boxlite_free_string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_network_replace_outbound_policy(
    network: *mut CBoxNetworkHandle,
    expected_revision: *const c_char,
    policy_json: *const c_char,
    out_json: *mut *mut c_char,
    out_error: *mut CBoxliteError,
) -> BoxliteErrorCode {
    unsafe {
        json_result::<_, OutboundPolicyError>(out_json, out_error, || {
            let network = network
                .as_ref()
                .ok_or_else(|| null_pointer_error("network"))?;
            let expected = (!expected_revision.is_null())
                .then(|| revision(expected_revision, "expected_revision"))
                .transpose()?;
            let policy = parse_policy::<CompleteOutboundPolicy>(policy_json)?;
            network.tokio_rt.block_on(
                network
                    .handle
                    .replace_verified_outbound_policy(policy, expected),
            )
        })
    }
}

/// Execute a private hosted control-plane command. Free the receipt with boxlite_free_string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_network_hosted_outbound(
    network: *mut CBoxNetworkHandle,
    command_json: *const c_char,
    out_json: *mut *mut c_char,
    out_error: *mut CBoxliteError,
) -> BoxliteErrorCode {
    unsafe {
        read_json(network, out_json, out_error, |network| {
            let command = parse_policy::<HostedOutboundCommand>(command_json)?;
            network
                .tokio_rt
                .block_on(network.handle.hosted_outbound(command))
        })
    }
}

/// Prepare a hosted create snapshot without provisioning a Box.
/// Revision and policy inputs are borrowed UTF-8. Free the result with boxlite_free_string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_runtime_prepare_outbound_create(
    runtime: *mut crate::CBoxliteRuntime,
    candidate_revision: *const c_char,
    policy_json: *const c_char,
    out_json: *mut *mut c_char,
    out_error: *mut CBoxliteError,
) -> BoxliteErrorCode {
    unsafe {
        json_result(out_json, out_error, || {
            let runtime = runtime
                .as_ref()
                .ok_or_else(|| null_pointer_error("runtime"))?;
            let revision = revision(candidate_revision, "candidate_revision")?;
            let policy = parse_policy::<CompleteOutboundPolicy>(policy_json)?;
            runtime.tokio_rt.block_on(
                runtime
                    .runtime
                    .prepare_hosted_outbound_create(policy, revision),
            )
        })
    }
}

/// Identify the selected packaged hosted shim as a JSON SHA-256 string.
/// Free the result with boxlite_free_string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_runtime_hosted_outbound_artifact(
    out_json: *mut *mut c_char,
    out_error: *mut CBoxliteError,
) -> BoxliteErrorCode {
    unsafe {
        json_result(
            out_json,
            out_error,
            boxlite::BoxliteRuntime::hosted_outbound_artifact,
        )
    }
}

/// Apply a trusted coordinator's complete policy and fresh candidate revision.
/// Inputs are borrowed UTF-8 strings for the call; revisions are outside policy JSON.
/// Ok with *out_applied=1 means applied; Ok with 0 means the precondition failed.
/// *out_applied is initialized to 0 before input validation. No legacy fallback occurs.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_network_replace_outbound_snapshot(
    network: *mut CBoxNetworkHandle,
    expected_revision: *const c_char,
    candidate_revision: *const c_char,
    policy_json: *const c_char,
    out_applied: *mut u8,
    out_error: *mut CBoxliteError,
) -> BoxliteErrorCode {
    unsafe {
        write_snapshot(
            network,
            None,
            expected_revision,
            candidate_revision,
            policy_json,
            out_applied,
            out_error,
        )
    }
}

/// Recover a trusted reservation against the supplied boot and live revision.
/// The expected revision remains fixed across retries. *out_applied follows the snapshot ABI.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_network_recover_outbound_snapshot(
    network: *mut CBoxNetworkHandle,
    boot_id: *const c_char,
    expected_revision: *const c_char,
    candidate_revision: *const c_char,
    policy_json: *const c_char,
    out_applied: *mut u8,
    out_error: *mut CBoxliteError,
) -> BoxliteErrorCode {
    unsafe {
        write_snapshot(
            network,
            Some(boot_id),
            expected_revision,
            candidate_revision,
            policy_json,
            out_applied,
            out_error,
        )
    }
}

unsafe fn write_snapshot(
    network: *mut CBoxNetworkHandle,
    boot_id: Option<*const c_char>,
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
        let replacement = OutboundReplacement::new(
            unsafe { revision(expected_revision, "expected_revision") }?,
            OutboundSnapshot {
                policy: unsafe { parse_policy(policy_json) }?,
                revision: unsafe { revision(candidate_revision, "candidate_revision") }?,
            },
        )?;
        let outcome = if let Some(boot_id) = boot_id {
            let boot_id = unsafe { revision(boot_id, "boot_id") }?;
            network.tokio_rt.block_on(
                network
                    .handle
                    .recover_outbound_snapshot(boot_id.as_str(), replacement),
            )?
        } else {
            network
                .tokio_rt
                .block_on(network.handle.replace_outbound_snapshot(replacement))?
        };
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
    unsafe {
        json_result(out_json, out_error, || {
            let network = network
                .as_ref()
                .ok_or_else(|| null_pointer_error("network"))?;
            read(network)
        })
    }
}

unsafe fn json_result<T: serde::Serialize, E: From<BoxliteError> + Into<CBoxliteError>>(
    out_json: *mut *mut c_char,
    out_error: *mut CBoxliteError,
    read: impl FnOnce() -> Result<T, E>,
) -> BoxliteErrorCode {
    let result = (|| {
        if out_json.is_null() {
            return Err(E::from(null_pointer_error("out_json")));
        }
        unsafe {
            *out_json = ptr::null_mut();
        }
        let value = read()?;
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
    match result {
        Ok(()) => BoxliteErrorCode::Ok,
        Err(error) => {
            let mut failure = error.into();
            let code = failure.code;
            unsafe {
                if let Some(out_error) = out_error.as_mut() {
                    *out_error = failure;
                } else {
                    crate::boxlite_error_free(&mut failure);
                }
            }
            code
        }
    }
}
