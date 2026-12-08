//! Private request/response ABI for the Go Runner's local cache operations.
use crate::archive::parse_required_string;
use crate::error::{BoxliteErrorCode, error_to_code, write_error};
use crate::{CBoxliteError, CBoxliteRuntime};
use boxlite::{BoxliteError, BoxliteResult, CacheCandidate, RecoveryRef};
use serde::Deserialize;
use std::ffi::{CString, c_char};
use std::path::PathBuf;

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Request {
    Inventory,
    DownloadsDir,
    Inspect {
        scope: String,
        version: String,
    },
    Eligible {
        candidate: CacheCandidate,
    },
    Parent {
        id: String,
        access: boxlite::CacheAccess,
    },
    Finish {
        id: String,
    },
    EvictLocal {
        candidate: CacheCandidate,
        recovery: RecoveryRef,
    },
    RegisterLocal {
        candidate: CacheCandidate,
        recovery: RecoveryRef,
        path: PathBuf,
    },
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_internal_runner_cache(
    runtime: *mut CBoxliteRuntime,
    input: *const c_char,
    reply: *mut *mut c_char,
    err: *mut CBoxliteError,
) -> BoxliteErrorCode {
    let execute = || -> BoxliteResult<()> {
        let rt = unsafe { runtime.as_ref() }
            .ok_or_else(|| BoxliteError::InvalidArgument("Missing runtime".into()))?;
        let reply = unsafe { reply.as_mut() }
            .ok_or_else(|| BoxliteError::InvalidArgument("Missing cache result".into()))?;
        *reply = std::ptr::null_mut();
        let input = unsafe { parse_required_string(input, "cache request")? };
        let request: Request = serde_json::from_str(&input)
            .map_err(|e| BoxliteError::InvalidArgument(e.to_string()))?;
        let value = match request {
            Request::Inspect { scope, version } => {
                serde_json::to_string(&rt.runtime.runner_cache_inspect(scope, version)?)
            }
            Request::Eligible { candidate } => {
                serde_json::to_string(&rt.runtime.runner_cache_eligible(&candidate)?)
            }
            Request::DownloadsDir => {
                serde_json::to_string(&rt.runtime.runner_cache_downloads_dir()?)
            }
            Request::Inventory => serde_json::to_string(&rt.runtime.runner_cache_inventory()?),
            Request::Parent { id, access } => serde_json::to_string(
                &rt.tokio_rt
                    .block_on(rt.runtime.runner_cache_parent(&id, access))?,
            ),
            Request::Finish { id } => serde_json::to_string(&rt.runtime.runner_cache_finish(&id)?),
            Request::EvictLocal {
                candidate,
                recovery,
            } => serde_json::to_string(&rt.runtime.runner_evict_local(&candidate, &recovery)?),
            Request::RegisterLocal {
                candidate,
                recovery,
                path,
            } => serde_json::to_string(
                &rt.runtime
                    .runner_register_local(&candidate, &recovery, &path)?,
            ),
        }
        .map_err(|e| BoxliteError::Internal(e.to_string()))?;
        *reply = CString::new(value)
            .map_err(|e| BoxliteError::Internal(e.to_string()))?
            .into_raw();
        Ok(())
    };
    match execute() {
        Ok(()) => BoxliteErrorCode::Ok,
        Err(error) => {
            let code = error_to_code(&error);
            unsafe { write_error(err, error) };
            code
        }
    }
}
