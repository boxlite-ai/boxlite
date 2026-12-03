//! Safe FFI wrappers for libgvproxy-sys
//!
//! This module provides safe, idiomatic Rust wrappers around the raw C FFI
//! functions from libgvproxy-sys. All unsafe operations are encapsulated here.

use std::ffi::{CStr, CString};

use boxlite_shared::errors::{BoxliteError, BoxliteResult};

use super::{ManagedProxyRoute, ManagedRecoveryGateId, config::GvproxyConfig};
use libgvproxy_sys::{
    gvproxy_create, gvproxy_create_managed, gvproxy_destroy, gvproxy_free_string,
    gvproxy_get_stats, gvproxy_get_version,
};

/// Create a new gvproxy instance with full configuration
///
/// # Arguments
/// * `config` - Complete gvproxy configuration
///
/// # Returns
/// Instance ID (handle) or error
pub fn create_instance(
    config: &GvproxyConfig,
    revision: Option<&crate::net::OutboundRevision>,
) -> BoxliteResult<i64> {
    create(config, revision, None, None)
}

pub(super) fn create_managed_instance(
    config: &GvproxyConfig,
    revision: &crate::net::OutboundRevision,
    route: Option<&ManagedProxyRoute>,
    recovery_gate: Option<&ManagedRecoveryGateId>,
    udp: Option<crate::OutboundUdpMode>,
) -> BoxliteResult<i64> {
    let route_json = serde_json::to_vec(&route)
        .ok()
        .and_then(|bytes| CString::new(bytes).ok())
        .ok_or_else(|| BoxliteError::Network("Invalid managed proxy route".into()))?;
    create(
        config,
        Some(revision),
        Some((route_json, recovery_gate)),
        udp,
    )
}

fn create(
    config: &GvproxyConfig,
    revision: Option<&crate::net::OutboundRevision>,
    managed: Option<(CString, Option<&ManagedRecoveryGateId>)>,
    outbound_udp: Option<crate::runtime::options::OutboundUdpMode>,
) -> BoxliteResult<i64> {
    let json = serialize_config(
        config,
        revision,
        managed.as_ref().and_then(|(_, gate)| *gate),
        outbound_udp,
    )?;

    let c_json = CString::new(json)
        .map_err(|e| BoxliteError::Network(format!("Invalid JSON string: {}", e)))?;

    // Call CGO function with full config. `err_ptr` receives the underlying
    // Go-side error string on failure so we can include it in the user-visible
    // message (e.g. "listen tcp 0.0.0.0:27380: bind: address already in use"
    // instead of an opaque "gvproxy_create failed").
    let mut err_ptr: *mut std::os::raw::c_char = std::ptr::null_mut();
    let id = if let Some((route_json, _)) = &managed {
        // SAFETY: Both strings live through the synchronous FFI call, which copies them.
        unsafe { gvproxy_create_managed(c_json.as_ptr(), route_json.as_ptr(), &mut err_ptr) }
    } else {
        // SAFETY: c_json lives through the synchronous FFI call, which copies it.
        unsafe { gvproxy_create(c_json.as_ptr(), &mut err_ptr) }
    };

    if id < 0 {
        let detail = if err_ptr.is_null() {
            "unknown".to_string()
        } else {
            // SAFETY: err_ptr points to a C string allocated by gvproxy on
            // failure; we read it then hand it back for the Go-side free.
            let s = unsafe { CStr::from_ptr(err_ptr) }
                .to_string_lossy()
                .into_owned();
            unsafe { gvproxy_free_string(err_ptr) };
            s
        };
        return Err(BoxliteError::Network(if managed.is_some() {
            "Managed gvproxy startup failed".into()
        } else {
            format!("gvproxy_create failed: {detail}")
        }));
    }

    tracing::info!(id, "Created gvproxy instance via FFI");

    Ok(id)
}

fn serialize_config(
    config: &GvproxyConfig,
    revision: Option<&crate::net::OutboundRevision>,
    recovery_gate: Option<&ManagedRecoveryGateId>,
    outbound_udp: Option<crate::runtime::options::OutboundUdpMode>,
) -> BoxliteResult<String> {
    #[derive(serde::Serialize)]
    struct Startup<'a> {
        #[serde(flatten)]
        config: &'a GvproxyConfig,
        #[serde(skip_serializing_if = "Option::is_none")]
        outbound_revision: Option<&'a crate::net::OutboundRevision>,
        #[serde(skip_serializing_if = "Option::is_none")]
        recovery_gate: Option<&'a ManagedRecoveryGateId>,
        #[serde(skip_serializing_if = "Option::is_none")]
        outbound_udp: Option<crate::runtime::options::OutboundUdpMode>,
    }
    serde_json::to_string(&Startup {
        config,
        outbound_revision: revision,
        recovery_gate,
        outbound_udp,
    })
    .map_err(|e| BoxliteError::Network(format!("Failed to serialize config: {e}")))
}

/// Destroy a gvproxy instance and free resources
///
/// # Arguments
/// * `id` - Instance ID to destroy
///
/// # Returns
/// Ok(()) on success, error otherwise
pub fn destroy_instance(id: i64) -> BoxliteResult<()> {
    let result = unsafe { gvproxy_destroy(id) };

    if result != 0 {
        return Err(BoxliteError::Network(format!(
            "gvproxy_destroy failed for instance {}: code {}",
            id, result
        )));
    }

    tracing::info!(id, "Destroyed gvproxy instance via FFI");

    Ok(())
}

/// Get the gvproxy version string
///
/// # Returns
/// Version string or error
pub fn get_version() -> BoxliteResult<String> {
    let c_str = unsafe { gvproxy_get_version() };

    if c_str.is_null() {
        return Err(BoxliteError::Network(
            "gvproxy_get_version returned NULL".to_string(),
        ));
    }

    let version = unsafe { CStr::from_ptr(c_str) }
        .to_str()
        .map_err(|e| BoxliteError::Network(format!("Invalid UTF-8 in version string: {}", e)))?
        .to_string();

    Ok(version)
}

/// Get network statistics for a gvproxy instance
///
/// # Arguments
/// * `id` - Instance ID returned from `create_instance`
///
/// # Returns
/// JSON string containing stats, or error if:
/// - Instance doesn't exist
/// - VirtualNetwork not initialized yet
/// - Stats collection or serialization failed
pub fn get_stats_json(id: i64) -> BoxliteResult<String> {
    let c_str = unsafe { gvproxy_get_stats(id) };

    if c_str.is_null() {
        return Err(BoxliteError::Network(format!(
            "gvproxy_get_stats failed for instance {} (not found or not initialized)",
            id
        )));
    }

    let json_str = unsafe { CStr::from_ptr(c_str) }
        .to_str()
        .map_err(|e| BoxliteError::Network(format!("Invalid UTF-8 in stats JSON: {}", e)))?
        .to_string();

    // Free the string returned by CGO
    unsafe { gvproxy_free_string(c_str) };

    Ok(json_str)
}

#[cfg(test)]
#[path = "tests/bootstrap.rs"]
mod bootstrap_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore] // Requires libgvproxy.dylib to be available
    fn test_ffi_version() {
        let version = get_version().unwrap();
        assert!(!version.is_empty());
        assert!(version.contains("gvproxy-bridge"));
    }

    #[test]
    #[ignore] // Requires libgvproxy.dylib to be available
    fn test_ffi_create_destroy() {
        use std::path::PathBuf;
        let socket_path = PathBuf::from("/tmp/test-gvproxy-ffi.sock");
        let config = GvproxyConfig::new(socket_path);
        let id = create_instance(&config, None).unwrap();

        // Destroy instance
        destroy_instance(id).unwrap();
    }
}
