//! Guest SSH control over a box handle.
//!
//! All operations follow the post-and-drain pattern: each spawns a Tokio
//! task that runs the Rust `SshHandle` call and posts one `RuntimeEvent`;
//! callbacks fire later on the thread calling `boxlite_runtime_drain`. Only
//! `configure` may implicitly start the box (core-owned policy); `status`,
//! `enable` and `disable` never start it.

use std::ffi::{CStr, CString, c_char, c_void};
use std::os::raw::c_int;

use boxlite::{BoxliteResult, SshConfig, SshStatus, SshUsageBatch};
use futures::stream::BoxStream;

use crate::CBoxHandle;
use crate::error::{BoxliteErrorCode, FFIError, null_pointer_error, write_error};
use crate::event_queue::{
    CBoxSshConfigureCb, CBoxSshDisableCb, CBoxSshEnableCb, CBoxSshStatusCb, CBoxSshUsageCb,
    OwnedFfiPtr, RuntimeEvent, push_event,
};

/// A rejected configure body reports this constant, mirroring the REST
/// handler: serde's message can quote the caller's key material.
const INVALID_CONFIG: &str = "invalid SSH configuration";

type UsageStream = BoxStream<'static, BoxliteResult<SshUsageBatch>>;

// The Go reader issues one next call at a time and drops the reader on cancellation.
// A pending next owns the stream mutex until its batch has been delivered or aborted.
pub struct RunnerSshUsageReader {
    stream: std::sync::Arc<tokio::sync::Mutex<UsageStream>>,
    pending: Option<tokio::task::AbortHandle>,
}

impl RunnerSshUsageReader {
    pub(crate) fn new(stream: UsageStream) -> Self {
        Self {
            stream: std::sync::Arc::new(tokio::sync::Mutex::new(stream)),
            pending: None,
        }
    }
}

/// Create a lazy private Runner stream. The caller owns the returned reader.
///
/// # Safety
/// The box handle must be live for the duration of the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_internal_runner_ssh_watch(
    handle: *mut CBoxHandle,
) -> *mut RunnerSshUsageReader {
    use futures::{StreamExt, TryStreamExt};
    let Some(handle) = (unsafe { handle.as_ref() }) else {
        return std::ptr::null_mut();
    };
    let ssh = handle.handle.ssh();
    let stream = futures::stream::once(async move { ssh.runner_watch_usage().await })
        .try_flatten()
        .boxed();
    Box::into_raw(Box::new(RunnerSshUsageReader::new(stream)))
}

/// Cancel the pending read, if any, and release the subscription.
///
/// # Safety
/// The reader must be null or uniquely owned and freed exactly once.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_internal_runner_ssh_watch_free(reader: *mut RunnerSshUsageReader) {
    if !reader.is_null() {
        let reader = unsafe { Box::from_raw(reader) };
        if let Some(task) = reader.pending {
            task.abort();
        }
    }
}

/// Read the next batch from an open subscription using the normal drain queue.
///
/// # Safety
/// The reader and box must be live. The sole owner serializes calls and keeps
/// the callback valid as for boxlite_internal_runner_ssh_take_usage.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_internal_runner_ssh_watch_next(
    handle: *mut CBoxHandle,
    reader: *mut RunnerSshUsageReader,
    cb: CBoxSshUsageCb,
    user_data: *mut c_void,
    out_error: *mut FFIError,
) -> BoxliteErrorCode {
    use futures::StreamExt;
    let cb = crate::unwrap_cb_or_return!(cb, out_error);
    let (Some(handle), Some(reader)) = (unsafe { handle.as_ref() }, unsafe { reader.as_mut() })
    else {
        unsafe { write_error(out_error, null_pointer_error("SSH usage reader")) };
        return BoxliteErrorCode::InvalidArgument;
    };
    let stream = reader.stream.clone();
    reader.pending =
        Some(submit_usage_batch(
            handle,
            cb,
            user_data as usize,
            async move {
                stream.lock().await.next().await.unwrap_or_else(|| {
                    Err(boxlite::BoxliteError::Rpc("SSH usage stream ended".into()))
                })
            },
        ));
    BoxliteErrorCode::Ok
}

/// Drain accepted SSH authentication evidence from an existing local guest.
/// Never starts a box or sends analytics. The guest RPC has a one-second budget.
/// REST runtimes and guests without this RPC report Unsupported asynchronously.
///
/// # Safety
///
/// `handle` must be a live box handle and `cb` must be non-null. The callback
/// owns the returned JSON and must free it with `boxlite_free_string`.
/// The error is borrowed during the callback. `user_data` and `cb` must remain
/// valid until dispatch or queue disposal, as for `boxlite_box_ssh_status`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_internal_runner_ssh_take_usage(
    handle: *mut CBoxHandle,
    cb: CBoxSshUsageCb,
    user_data: *mut c_void,
    out_error: *mut FFIError,
) -> BoxliteErrorCode {
    let cb = crate::unwrap_cb_or_return!(cb, out_error);
    if handle.is_null() {
        unsafe { write_error(out_error, null_pointer_error("handle")) };
        return BoxliteErrorCode::InvalidArgument;
    }
    let handle = unsafe { &*handle };
    let lite = handle.handle.clone();
    submit_usage_batch(handle, cb, user_data as usize, async move {
        lite.ssh().runner_take_usage().await
    });
    BoxliteErrorCode::Ok
}

fn submit_usage_batch(
    handle: &CBoxHandle,
    cb: crate::event_queue::CBoxSshUsageFn,
    user_data: usize,
    read: impl std::future::Future<Output = BoxliteResult<SshUsageBatch>> + Send + 'static,
) -> tokio::task::AbortHandle {
    let queue = handle.queue.clone();
    handle
        .tokio_rt
        .spawn(async move {
            let result = read.await.and_then(|batch| {
                let json = serde_json::to_string(&batch).map_err(|_| {
                    boxlite::BoxliteError::Internal("SSH usage serialization failed".into())
                })?;
                CString::new(json).map_err(|_| {
                    boxlite::BoxliteError::Internal("SSH usage serialization failed".into())
                })
            });
            push_event(
                &queue,
                RuntimeEvent::SshUsage {
                    cb,
                    user_data,
                    result,
                },
            )
            .await;
        })
        .abort_handle()
}

/// Guest SSH listener state as observed by one call; carries no credentials.
///
/// The callback that receives it by pointer owns it, nested strings included,
/// and releases it once with `boxlite_free_ssh_status`. `enabled` is non-zero
/// while the guest listener runs. Disabling a running listener preserves its
/// generation; a never-enabled one reports zero, as Configured and Stopped
/// boxes do.
#[repr(C)]
pub struct CSshStatus {
    pub enabled: c_int,
    pub generation: u64,
    pub listen_address: *mut c_char,
    pub host_public_key: *mut c_char,
    pub host_key_fingerprint: *mut c_char,
}

fn to_c_str(s: &str) -> *mut c_char {
    // Guest-produced fields contain no interior NUL; fall back to the empty
    // string rather than panic across the FFI.
    CString::new(s).unwrap_or_default().into_raw()
}

/// Move a status into an owned FFI payload; dropping it without dispatch
/// (closed queue) reclaims the nested strings.
pub(crate) fn owned_ssh_status(status: SshStatus) -> OwnedFfiPtr<CSshStatus> {
    let status = CSshStatus {
        enabled: c_int::from(status.enabled),
        generation: status.generation,
        listen_address: to_c_str(&status.listen_address),
        host_public_key: to_c_str(&status.host_public_key),
        host_key_fingerprint: to_c_str(&status.host_key_fingerprint),
    };
    OwnedFfiPtr::new_with(Box::new(status), free_ssh_status)
}

/// Reclaim a status with its strings.
///
/// # Safety
///
/// `status` must be null or a live `Box::into_raw` pointer to a `CSshStatus`,
/// as built by [`owned_ssh_status`], that is not yet freed, uniquely owned by
/// the caller, and not accessed concurrently; it is invalid after this call.
/// Each of its three string fields must be null or a `CString::into_raw`
/// allocation not previously freed, with its original NUL position preserved;
/// they are reclaimed with it.
pub unsafe fn free_ssh_status(status: *mut CSshStatus) {
    if !status.is_null() {
        unsafe {
            let status = Box::from_raw(status);
            free_str(status.listen_address);
            free_str(status.host_public_key);
            free_str(status.host_key_fingerprint);
        }
    }
}

fn free_str(s: *mut c_char) {
    if !s.is_null() {
        #[cfg(test)]
        crate::FREE_STR_CALLS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        unsafe {
            drop(CString::from_raw(s));
        }
    }
}

/// Queue SSH configuration replacement. The caller's JSON is copied and
/// deserialized into the runtime's `SshConfig` at entry — a malformed or
/// non-UTF-8 body returns `InvalidArgument` with a constant message before
/// anything is queued, so key material never reaches the error. The core
/// applies its own startup policy: with an explicit main command a Configured
/// or Stopped box fails the callback with `InvalidState`.
///
/// # Safety
///
/// `handle`, `config_json`, and `cb` must be non-null; `config_json` must be
/// UTF-8 and only needs to stay valid for this call. A successful callback
/// owns the status and must release it with `boxlite_free_ssh_status`; the
/// error pointer is borrowed for the callback only.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_box_ssh_configure(
    handle: *mut CBoxHandle,
    config_json: *const c_char,
    cb: CBoxSshConfigureCb,
    user_data: *mut c_void,
    out_error: *mut FFIError,
) -> BoxliteErrorCode {
    match unsafe { copy_ssh_config(config_json) } {
        Ok(config) => unsafe { spawn_configure(handle, config, cb, user_data, out_error) },
        Err(error) => {
            unsafe { write_error(out_error, error) };
            BoxliteErrorCode::InvalidArgument
        }
    }
}

/// Queue a read of SSH state. Never starts the VM or its main command: a
/// Configured or Stopped box completes with disabled status, generation zero,
/// and empty fields.
///
/// # Safety
///
/// `handle` and `cb` must be non-null. Ownership is as for
/// [`boxlite_box_ssh_configure`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_box_ssh_status(
    handle: *mut CBoxHandle,
    cb: CBoxSshStatusCb,
    user_data: *mut c_void,
    out_error: *mut FFIError,
) -> BoxliteErrorCode {
    let cb = crate::unwrap_cb_or_return!(cb, out_error);
    spawn_op(handle, SshOp::Status, cb, user_data, out_error)
}

/// Enable saved SSH configuration on a running box without restarting a healthy
/// listener. Requires existing configuration; never starts the box.
/// A valid handle to a configured or stopped box fails the callback with
/// `InvalidState` without changing saved SSH intent.
///
/// # Safety
///
/// As for [`boxlite_box_ssh_status`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_box_ssh_enable(
    handle: *mut CBoxHandle,
    cb: CBoxSshEnableCb,
    user_data: *mut c_void,
    out_error: *mut FFIError,
) -> BoxliteErrorCode {
    let cb = crate::unwrap_cb_or_return!(cb, out_error);
    spawn_op(handle, SshOp::Enable, cb, user_data, out_error)
}

/// Queue SSH shutdown on a running box, disconnecting clients. Repeated calls
/// succeed while running; never starts the box. A valid handle to a configured
/// or stopped box fails the callback with `InvalidState` without changing saved
/// SSH intent.
/// Disable while running to persist the disabled switch.
///
/// # Safety
///
/// As for [`boxlite_box_ssh_status`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_box_ssh_disable(
    handle: *mut CBoxHandle,
    cb: CBoxSshDisableCb,
    user_data: *mut c_void,
    out_error: *mut FFIError,
) -> BoxliteErrorCode {
    let cb = crate::unwrap_cb_or_return!(cb, out_error);
    spawn_op(handle, SshOp::Disable, cb, user_data, out_error)
}

/// Release a status handed to an SSH callback.
///
/// # Safety
///
/// `status` must be null or a pointer from an SSH callback that has not
/// already been freed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_free_ssh_status(status: *mut CSshStatus) {
    unsafe { free_ssh_status(status) }
}

/// The pending operation; `Configure` carries the parsed configuration.
enum SshOp {
    Configure(SshConfig),
    Enable,
    Status,
    Disable,
}

/// Copy and deserialize the caller's JSON; errors use the constant message.
///
/// # Safety
///
/// `config_json` must be null or point to a NUL-terminated string that stays
/// readable and unchanged for this call. The result owns its data, so nothing
/// borrowed from `config_json` outlives the call.
unsafe fn copy_ssh_config(config_json: *const c_char) -> Result<SshConfig, boxlite::BoxliteError> {
    if config_json.is_null() {
        return Err(null_pointer_error("config_json"));
    }
    let text = unsafe { CStr::from_ptr(config_json) }
        .to_str()
        .map_err(|_| invalid_config())?;
    serde_json::from_str(text).map_err(|_| invalid_config())
}

fn invalid_config() -> boxlite::BoxliteError {
    boxlite::BoxliteError::InvalidArgument(INVALID_CONFIG.to_owned())
}

/// Queue a parsed configuration; a null `cb` is refused before `handle` is
/// read.
///
/// # Safety
///
/// As for [`spawn_op`].
unsafe fn spawn_configure(
    handle: *mut CBoxHandle,
    config: SshConfig,
    cb: CBoxSshConfigureCb,
    user_data: *mut c_void,
    out_error: *mut FFIError,
) -> BoxliteErrorCode {
    let cb = crate::unwrap_cb_or_return!(cb, out_error);
    spawn_op(handle, SshOp::Configure(config), cb, user_data, out_error)
}

/// Dispatch-time callback: validated non-null at the FFI boundary. The public
/// typedefs share one ABI, so one alias serves `spawn_op`.
pub(crate) type SshFn = extern "C" fn(*mut CSshStatus, *mut FFIError, *mut c_void);

/// Validate the box handle, then run `op` on the box's Tokio runtime and post
/// one completion event to the box's queue.
///
/// # Safety
///
/// `handle` must be null or point to a live `CBoxHandle` that is not freed
/// during this call; the queued task holds its own clones, so the handle is
/// borrowed for the call only. `out_error` must be null or writable for the
/// duration of this call. `user_data` is never dereferenced here: it is handed
/// back to `cb` on the thread calling `boxlite_runtime_drain`, so it, and `cb`,
/// must stay valid until that callback completes or the event is discarded. A
/// successful callback owns the status and releases it with
/// `boxlite_free_ssh_status`; the error pointer is borrowed only during the
/// callback.
unsafe fn spawn_op(
    handle: *mut CBoxHandle,
    op: SshOp,
    cb: SshFn,
    user_data: *mut c_void,
    out_error: *mut FFIError,
) -> BoxliteErrorCode {
    unsafe {
        if handle.is_null() {
            write_error(out_error, null_pointer_error("handle"));
            return BoxliteErrorCode::InvalidArgument;
        }

        let handle_ref = &*handle;
        let lite = handle_ref.handle.clone();
        let queue = handle_ref.queue.clone();
        let user_data_addr = user_data as usize;

        handle_ref.tokio_rt.spawn(async move {
            let event = match op {
                SshOp::Configure(config) => RuntimeEvent::SshConfigure {
                    cb,
                    user_data: user_data_addr,
                    result: lite.ssh().configure(config).await.map(owned_ssh_status),
                },
                SshOp::Enable => RuntimeEvent::SshEnable {
                    cb,
                    user_data: user_data_addr,
                    result: lite.ssh().enable().await.map(owned_ssh_status),
                },
                SshOp::Status => RuntimeEvent::SshStatus {
                    cb,
                    user_data: user_data_addr,
                    result: lite.ssh().status().await.map(owned_ssh_status),
                },
                SshOp::Disable => RuntimeEvent::SshDisable {
                    cb,
                    user_data: user_data_addr,
                    result: lite.ssh().disable().await.map(owned_ssh_status),
                },
            };
            push_event(&queue, event).await;
        });

        BoxliteErrorCode::Ok
    }
}
