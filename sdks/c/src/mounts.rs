use std::ffi::{CString, c_char, c_void};
use std::ptr;
use std::sync::Arc;

use boxlite::{BoxliteError, MountOptions};
use serde::Serialize;

use crate::archive::{TokioRuntimeDropGuard, parse_required_string};
use crate::error::{
    BoxliteErrorCode, error_to_c_error, error_to_code, null_pointer_error, write_error,
};
use crate::event_queue::{RuntimeEvent, push_event};
use crate::{CBoxHandle, CBoxliteError};

pub(crate) type MountsFn = extern "C" fn(*const c_char, *const CBoxliteError, *mut c_void);

/// Mount completion on the drain thread. Both pointers are borrowed for the
/// duration of the callback. Copy the JSON to keep it beyond that call.
pub type CBoxMountCb = Option<extern "C" fn(*const c_char, *const CBoxliteError, *mut c_void)>;

/// Resize completion on the drain thread. Both pointers are borrowed for the
/// duration of the callback. Copy the JSON to keep it beyond that call.
pub type CBoxResizeCb = Option<extern "C" fn(*const c_char, *const CBoxliteError, *mut c_void)>;

enum MountOp {
    Add(MountOptions),
    Remove(String),
    List,
    Export,
    Get(String),
    Resize {
        options: boxlite::ResizeOptions,
        require_running: bool,
    },
}

fn json(value: impl Serialize) -> Result<CString, BoxliteError> {
    let bytes =
        serde_json::to_vec(&value).map_err(|err| BoxliteError::Internal(err.to_string()))?;
    CString::new(bytes).map_err(|err| BoxliteError::Internal(err.to_string()))
}

pub(crate) unsafe fn dispatch_mounts(
    result: Result<CString, BoxliteError>,
    cb: MountsFn,
    user_data: usize,
) {
    match result {
        Ok(json) => cb(json.as_ptr(), ptr::null(), user_data as *mut c_void),
        Err(error) => {
            let mut error = error_to_c_error(error);
            cb(ptr::null(), &error, user_data as *mut c_void);
            unsafe { crate::boxlite_error_free(&mut error) };
        }
    }
}

unsafe fn schedule(
    handle: *mut CBoxHandle,
    op: Result<MountOp, BoxliteError>,
    cb: CBoxMountCb,
    user_data: *mut c_void,
    out_error: *mut CBoxliteError,
) -> BoxliteErrorCode {
    let refuse = |error: BoxliteError| {
        let code = error_to_code(&error);
        unsafe { write_error(out_error, error) };
        code
    };
    let cb = crate::unwrap_cb_or_return!(cb, out_error);
    let Some(handle) = (unsafe { handle.as_ref() }) else {
        return refuse(null_pointer_error("handle"));
    };
    let op = match op {
        Ok(op) => op,
        Err(error) => return refuse(error),
    };
    if let Err(error) = crate::util::ensure_runtime_live(&handle.liveness, "access mounts") {
        return refuse(error);
    }
    let mount = handle.handle.mount();
    let handle_box = Arc::clone(&handle.handle);
    let queue = Arc::clone(&handle.queue);
    let runtime = Arc::clone(&handle.tokio_rt);
    let user_data = user_data as usize;
    handle.tokio_rt.spawn(async move {
        // The operation can outlive the caller's box and runtime handles.
        let _runtime = TokioRuntimeDropGuard::new(runtime);
        let result = match op {
            MountOp::Add(request) => mount.add(request).await.and_then(json),
            MountOp::Remove(target) => mount.remove(target).await.and_then(json),
            MountOp::List => mount.list().await.and_then(json),
            MountOp::Export => mount.runner_export_mounts().await.and_then(json),
            MountOp::Get(target) => mount.get(target).await.and_then(json),
            MountOp::Resize {
                options,
                require_running,
            } => {
                let resize = if require_running {
                    handle_box.resize_running(options).await
                } else {
                    handle_box.resize(options).await
                };
                resize.and_then(|res| {
                    #[derive(serde::Serialize)]
                    struct CBoxResources {
                        disk_size_gb: u64,
                        #[serde(skip_serializing_if = "Option::is_none")]
                        cpus: Option<f64>,
                        #[serde(skip_serializing_if = "Option::is_none")]
                        memory_mib: Option<u32>,
                        #[serde(skip_serializing_if = "Option::is_none")]
                        requested_memory_mib: Option<u32>,
                        #[serde(skip_serializing_if = "Option::is_none")]
                        plugged_hotplug_memory_mib: Option<u32>,
                        #[serde(skip_serializing_if = "Option::is_none")]
                        boot_memory_mib: Option<u32>,
                        #[serde(skip_serializing_if = "Option::is_none")]
                        pending_memory_mib: Option<u32>,
                    }
                    json(CBoxResources {
                        disk_size_gb: res.disk_size_gb,
                        cpus: res.cpus.map(|c| c.cores()),
                        memory_mib: res.memory_mib,
                        requested_memory_mib: res.requested_memory_mib,
                        plugged_hotplug_memory_mib: res.plugged_hotplug_memory_mib,
                        boot_memory_mib: res.boot_memory_mib,
                        pending_memory_mib: res.pending_memory_mib,
                    })
                })
            }
        };
        push_event(
            &queue,
            RuntimeEvent::Mounts {
                cb,
                user_data,
                result,
            },
        )
        .await;
    });
    BoxliteErrorCode::Ok
}

/// Deliver a host directory to a Box. The callback receives the resulting
/// mount as JSON with source, target, read_only and state fields. A running
/// Box reports `mounted`; a stopped one saves the mount and reports
/// `configured` for its next start. The Box is never started.
/// Input strings are required and copied before returning.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_box_mount_add(
    handle: *mut CBoxHandle,
    source: *const c_char,
    target: *const c_char,
    read_only: bool,
    cb: CBoxMountCb,
    user_data: *mut c_void,
    out_error: *mut CBoxliteError,
) -> BoxliteErrorCode {
    let op = unsafe { parse_required_string(source, "source") }.and_then(|source| {
        Ok(MountOp::Add(MountOptions {
            source: source.into(),
            target: unsafe { parse_required_string(target, "target") }?.into(),
            read_only,
            managed_volume: None,
            sub_path: None,
        }))
    });
    unsafe { schedule(handle, op, cb, user_data, out_error) }
}

/// Deliver a host directory (optionally a safe relative `sub_path` beneath it)
/// to a Box. When `sub_path` is NULL, behaves identically to
/// `boxlite_box_mount_add`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_box_mount_add_with_subpath(
    handle: *mut CBoxHandle,
    source: *const c_char,
    sub_path: *const c_char,
    target: *const c_char,
    read_only: bool,
    cb: CBoxMountCb,
    user_data: *mut c_void,
    out_error: *mut CBoxliteError,
) -> BoxliteErrorCode {
    let sub_path = if sub_path.is_null() {
        Ok(None)
    } else {
        unsafe { parse_required_string(sub_path, "sub_path") }.map(Some)
    };
    let op = sub_path.and_then(|sub_path| {
        unsafe { parse_required_string(source, "source") }.and_then(|source| {
            Ok(MountOp::Add(MountOptions {
                source: source.into(),
                target: unsafe { parse_required_string(target, "target") }?.into(),
                read_only,
                managed_volume: None,
                sub_path,
            }))
        })
    });
    unsafe { schedule(handle, op, cb, user_data, out_error) }
}

/// Resize CPU, memory, and/or root disk of a Box (or query current resources
/// when `options_json` is NULL or `"{}"`). The callback receives the resulting
/// `BoxResources` JSON on the drain thread.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_box_resize(
    handle: *mut CBoxHandle,
    options_json: *const c_char,
    cb: CBoxResizeCb,
    user_data: *mut c_void,
    out_error: *mut CBoxliteError,
) -> BoxliteErrorCode {
    let op = if options_json.is_null() {
        Ok(MountOp::Resize {
            options: boxlite::ResizeOptions::default(),
            require_running: false,
        })
    } else {
        unsafe { crate::util::c_str_to_string(options_json) }.and_then(|raw| {
            serde_json::from_str::<boxlite::ResizeOptions>(&raw)
                .map(|options| MountOp::Resize {
                    options,
                    require_running: false,
                })
                .map_err(|err| {
                    BoxliteError::InvalidArgument(format!("invalid resize options JSON: {err}"))
                })
        })
    };
    unsafe { schedule(handle, op, cb, user_data, out_error) }
}

/// Resize a Box only when its native state is still Running. This is the
/// Runner-only admission path for guest memory resize requests.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_box_resize_running(
    handle: *mut CBoxHandle,
    options_json: *const c_char,
    cb: CBoxResizeCb,
    user_data: *mut c_void,
    out_error: *mut CBoxliteError,
) -> BoxliteErrorCode {
    let op = if options_json.is_null() {
        Ok(MountOp::Resize {
            options: boxlite::ResizeOptions::default(),
            require_running: true,
        })
    } else {
        unsafe { crate::util::c_str_to_string(options_json) }.and_then(|raw| {
            serde_json::from_str::<boxlite::ResizeOptions>(&raw)
                .map(|options| MountOp::Resize {
                    options,
                    require_running: true,
                })
                .map_err(|err| {
                    BoxliteError::InvalidArgument(format!("invalid resize options JSON: {err}"))
                })
        })
    };
    unsafe { schedule(handle, op, cb, user_data, out_error) }
}

/// Deliver a local managed volume, selected by id or name, to a Box. The
/// callback receives JSON with source (empty), target, read_only, state,
/// managed_volume (the volume id), and sub_path (when the mount delivers one
/// directory of the volume). A running Box reports `mounted`; a stopped one
/// saves the mount and reports `configured` for its next start. The Box is
/// never started.
///
/// `sub_path` selects an existing directory inside the volume; NULL delivers
/// the whole volume. `managed_volume` and `target` are required; the input
/// strings are copied before returning.
///
/// # Safety
///
/// `handle` must be NULL or a handle this runtime issued and has not yet
/// freed. Every non-NULL string must point to readable, NUL-terminated storage
/// for the call; it is copied before the function returns. `cb` must be NULL
/// or a valid function of this signature. `user_data` is passed to `cb` and
/// must stay valid until then. A non-NULL `out_error` must be writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_box_mount_add_managed_volume(
    handle: *mut CBoxHandle,
    managed_volume: *const c_char,
    sub_path: *const c_char,
    target: *const c_char,
    read_only: bool,
    cb: CBoxMountCb,
    user_data: *mut c_void,
    out_error: *mut CBoxliteError,
) -> BoxliteErrorCode {
    // A NULL sub_path delivers the whole volume; any other pointer must read.
    let sub_path = if sub_path.is_null() {
        Ok(None)
    } else {
        unsafe { parse_required_string(sub_path, "sub_path") }.map(Some)
    };
    let op = sub_path.and_then(|sub_path| {
        unsafe { parse_required_string(managed_volume, "managed_volume") }.and_then(|volume| {
            Ok(MountOp::Add(MountOptions {
                source: Default::default(),
                target: unsafe { parse_required_string(target, "target") }?.into(),
                read_only,
                managed_volume: Some(volume),
                sub_path,
            }))
        })
    });
    unsafe { schedule(handle, op, cb, user_data, out_error) }
}

/// Lazily detach the mount at target, or discard one a stopped Box saved as
/// `configured`. On success the callback receives JSON null. The Box is never
/// started.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_box_mount_remove(
    handle: *mut CBoxHandle,
    target: *const c_char,
    cb: CBoxMountCb,
    user_data: *mut c_void,
    out_error: *mut CBoxliteError,
) -> BoxliteErrorCode {
    let op = unsafe { parse_required_string(target, "target") }.map(MountOp::Remove);
    unsafe { schedule(handle, op, cb, user_data, out_error) }
}

/// Read the mounts of the Box as a JSON array, including any saved as
/// `configured` for its next start. Each entry has source, target, read_only
/// and state. Volume entries have an empty source and managed_volume (id),
/// plus sub_path for a mount that delivers one directory of the volume.
/// The Box is never started.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_box_mount_list(
    handle: *mut CBoxHandle,
    cb: CBoxMountCb,
    user_data: *mut c_void,
    out_error: *mut CBoxliteError,
) -> BoxliteErrorCode {
    unsafe { schedule(handle, Ok(MountOp::List), cb, user_data, out_error) }
}

/// Read local export mount declarations for Runner migration admission.
///
/// # Safety
///
/// The handle must be live. The callback and its data must stay valid through
/// dispatch under the same borrowing rules as `boxlite_box_mount_list`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_internal_runner_export_mounts(
    handle: *mut CBoxHandle,
    cb: CBoxMountCb,
    user_data: *mut c_void,
    out_error: *mut CBoxliteError,
) -> BoxliteErrorCode {
    unsafe { schedule(handle, Ok(MountOp::Export), cb, user_data, out_error) }
}

/// Read the mount at target as JSON. An absent target returns JSON null.
/// Fields match list entries: source, target, read_only, state, and for
/// volumes an empty source, managed_volume (id), and optional sub_path.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_box_mount_get(
    handle: *mut CBoxHandle,
    target: *const c_char,
    cb: CBoxMountCb,
    user_data: *mut c_void,
    out_error: *mut CBoxliteError,
) -> BoxliteErrorCode {
    let op = unsafe { parse_required_string(target, "target") }.map(MountOp::Get);
    unsafe { schedule(handle, op, cb, user_data, out_error) }
}
