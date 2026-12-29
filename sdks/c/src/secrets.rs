//! Synchronous organization secret operations on a REST runtime.

use std::collections::BTreeMap;
use std::ffi::{CString, c_char};
use std::ptr;
use std::sync::Arc;

use boxlite::{BoxliteError, BoxliteResult, Secret};
use serde::de::{Deserializer, MapAccess, Visitor};
use tokio::runtime::Runtime as TokioRuntime;

use crate::error::{BoxliteErrorCode, error_to_code, null_pointer_error, write_error};
use crate::runtime::RuntimeLiveness;
use crate::util::{ensure_runtime_live, parse_c_str};
use crate::{CBoxliteError, CBoxliteRuntime};

pub struct CBoxliteSecretHandle {
    core: boxlite::SecretHandle,
    tokio_rt: Arc<TokioRuntime>,
    liveness: Arc<RuntimeLiveness>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SecretInput {
    name: String,
    value: String,
    hosts: Vec<String>,
    #[serde(deserialize_with = "unique_headers")]
    headers: BTreeMap<String, String>,
    placeholder: Option<String>,
}

// An ordinary map would discard exact duplicates before core validation.
fn unique_headers<'de, D: Deserializer<'de>>(d: D) -> Result<BTreeMap<String, String>, D::Error> {
    struct Headers;
    impl<'de> Visitor<'de> for Headers {
        type Value = BTreeMap<String, String>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("unique header names and templates")
        }

        fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
            let mut headers = BTreeMap::new();
            while let Some((key, value)) = map.next_entry()? {
                if headers.insert(key, value).is_some() {
                    return Err(serde::de::Error::custom("duplicate header"));
                }
            }
            Ok(headers)
        }
    }
    d.deserialize_map(Headers)
}

unsafe fn run(
    error: *mut CBoxliteError,
    operation: impl FnOnce() -> BoxliteResult<()>,
) -> BoxliteErrorCode {
    match operation() {
        Ok(()) => BoxliteErrorCode::Ok,
        Err(err) => {
            let code = error_to_code(&err);
            unsafe { write_error(error, err) };
            code
        }
    }
}

unsafe fn clear<T>(out: *mut *mut T) -> BoxliteResult<()> {
    if out.is_null() {
        return Err(null_pointer_error("output"));
    }
    unsafe { out.write(ptr::null_mut()) };
    Ok(())
}

fn live(handle: Option<&CBoxliteSecretHandle>) -> BoxliteResult<&CBoxliteSecretHandle> {
    let handle = handle.ok_or_else(|| null_pointer_error("handle"))?;
    ensure_runtime_live(&handle.liveness, "access organization secrets")?;
    Ok(handle)
}

fn owned_json(value: impl serde::Serialize) -> BoxliteResult<*mut c_char> {
    let failed = || BoxliteError::Internal("cannot encode secret metadata".into());
    let bytes = serde_json::to_vec(&value).map_err(|_| failed())?;
    Ok(CString::new(bytes).map_err(|_| failed())?.into_raw())
}

/// Acquire a hosted secret handle. Free it with boxlite_free_secret_handle.
///
/// # Safety
/// Borrow runtime for the call. Supply writable out_handle and optional error.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_runtime_secrets(
    runtime: *mut CBoxliteRuntime,
    out_handle: *mut *mut CBoxliteSecretHandle,
    error: *mut CBoxliteError,
) -> BoxliteErrorCode {
    unsafe {
        run(error, || {
            clear(out_handle)?;
            let runtime = runtime
                .as_ref()
                .ok_or_else(|| null_pointer_error("runtime"))?;
            ensure_runtime_live(&runtime.liveness, "access organization secrets")?;
            *out_handle = Box::into_raw(Box::new(CBoxliteSecretHandle {
                core: runtime.runtime.secrets()?,
                tokio_rt: runtime.tokio_rt.clone(),
                liveness: runtime.liveness.clone(),
            }));
            Ok(())
        })
    }
}

/// Create from UTF-8 JSON with name, value, hosts, headers and optional placeholder.
/// Success returns owned JSON with id and name. Release with boxlite_free_string.
///
/// # Safety
/// Borrow handle and NUL-terminated spec for the call. Supply writable out_json and optional error.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_secret_create(
    handle: *mut CBoxliteSecretHandle,
    spec: *const c_char,
    out_json: *mut *mut c_char,
    error: *mut CBoxliteError,
) -> BoxliteErrorCode {
    unsafe {
        run(error, || {
            clear(out_json)?;
            let handle = live(handle.as_ref())?;
            // Serde diagnostics can quote input, including the credential itself.
            let input: SecretInput = parse_c_str(spec)
                .and_then(|s| serde_json::from_str(s).ok())
                .ok_or_else(|| BoxliteError::InvalidArgument("invalid secret JSON".into()))?;
            let secret = Secret {
                placeholder: input
                    .placeholder
                    .unwrap_or_else(|| format!("<BOXLITE_SECRET:{}>", input.name)),
                name: input.name,
                value: input.value,
                hosts: input.hosts,
                headers: Some(input.headers),
            };
            *out_json = owned_json(handle.tokio_rt.block_on(handle.core.create(&secret))?)?;
            Ok(())
        })
    }
}

/// Return all pages as an owned JSON array of metadata. Release with boxlite_free_string.
///
/// # Safety
/// Borrow handle for the call. Supply writable out_json and optional error.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_secret_list(
    handle: *mut CBoxliteSecretHandle,
    out_json: *mut *mut c_char,
    error: *mut CBoxliteError,
) -> BoxliteErrorCode {
    unsafe {
        run(error, || {
            clear(out_json)?;
            let handle = live(handle.as_ref())?;
            *out_json = owned_json(handle.tokio_rt.block_on(handle.core.list())?)?;
            Ok(())
        })
    }
}

/// Remove a secret by UUID after destroying every Box that references it.
///
/// # Safety
/// Borrow handle and NUL-terminated id for the call. An optional error must be writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_secret_remove(
    handle: *mut CBoxliteSecretHandle,
    id: *const c_char,
    error: *mut CBoxliteError,
) -> BoxliteErrorCode {
    unsafe {
        run(error, || {
            let handle = live(handle.as_ref())?;
            let id = parse_c_str(id)
                .ok_or_else(|| BoxliteError::InvalidArgument("invalid secret ID".into()))?;
            handle.tokio_rt.block_on(handle.core.remove(id))
        })
    }
}

/// # Safety
/// Pass NULL or an owned handle exactly once, after all operations finish.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_free_secret_handle(handle: *mut CBoxliteSecretHandle) {
    if !handle.is_null() {
        unsafe { drop(Box::from_raw(handle)) };
    }
}
