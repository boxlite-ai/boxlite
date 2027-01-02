//! Box handle operations for the BoxLite C SDK.
//!
//! All async lifecycle operations follow the post-and-drain pattern: each C
//! function spawns a Tokio task that performs the underlying async Rust call
//! and pushes a typed `RuntimeEvent` to the runtime's queue. Callbacks fire
//! later from `boxlite_runtime_drain` on the user's thread.

use std::any::Any;
use std::ffi::CString;
use std::future::Future;
use std::os::raw::{c_char, c_int, c_void};
use std::panic::AssertUnwindSafe;
use std::ptr;
use std::sync::Arc;

use futures::FutureExt;
use tokio::runtime::Runtime as TokioRuntime;

use boxlite::BoxID;
use boxlite::BoxliteError;
use boxlite::litebox::LiteBox;

use crate::error::{BoxliteErrorCode, FFIError, null_pointer_error, write_error};
use crate::event_queue::{
    CBoxCreateBoxCb, CBoxGetBoxCb, CBoxGetOrCreateBoxCb, CBoxRemoveBoxCb, CBoxStartBoxCb,
    CBoxStopBoxCb, EventQueue, RuntimeEvent, push_event,
};
use crate::options::OptionsHandle;
use crate::runtime::{RuntimeHandle, RuntimeLiveness};
use crate::util::c_str_to_string;
use crate::{CBoxHandle, CBoxliteError, CBoxliteOptions, CBoxliteRuntime};

/// Opaque handle to a running box.
///
/// `handle` is wrapped in `Arc` so it can be cloned into Tokio tasks for
/// async lifecycle ops.
pub struct BoxHandle {
    pub handle: Arc<LiteBox>,
    #[allow(dead_code)]
    pub box_id: BoxID,
    pub tokio_rt: Arc<TokioRuntime>,
    pub queue: Arc<EventQueue>,
    pub liveness: Arc<RuntimeLiveness>,
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_create_box(
    runtime: *mut CBoxliteRuntime,
    opts: *mut CBoxliteOptions,
    cb: CBoxCreateBoxCb,
    user_data: *mut c_void,
    out_error: *mut CBoxliteError,
) -> BoxliteErrorCode {
    create_box(runtime, opts, None, cb, user_data, out_error)
}

/// # Safety
/// Same contract as boxlite_create_box, with a valid NUL-terminated Runner key.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_internal_runner_create(
    runtime: *mut CBoxliteRuntime,
    opts: *mut CBoxliteOptions,
    key: *const c_char,
    cb: CBoxCreateBoxCb,
    user_data: *mut c_void,
    out_error: *mut CBoxliteError,
) -> BoxliteErrorCode {
    let key = match unsafe { crate::archive::runner_key(key, out_error) } {
        Ok(key) => key,
        Err(code) => return code,
    };
    unsafe { create_box(runtime, opts, Some(key), cb, user_data, out_error) }
}

/// Get an existing box by name, or create a new one if it does not exist.
///
/// When a box with the given name already exists it returns that box instead
/// of failing with "already exists". The callback receives an extra `created`
/// flag: `true` when a new box was created, `false` when an existing box was
/// adopted — letting callers distinguish the two (e.g. skip re-initialization
/// for an adopted box).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_get_or_create_box(
    runtime: *mut CBoxliteRuntime,
    opts: *mut CBoxliteOptions,
    cb: CBoxGetOrCreateBoxCb,
    user_data: *mut c_void,
    out_error: *mut CBoxliteError,
) -> BoxliteErrorCode {
    get_or_create_box(runtime, opts, cb, user_data, out_error)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_stop_box(
    handle: *mut CBoxHandle,
    cb: CBoxStopBoxCb,
    user_data: *mut c_void,
    out_error: *mut CBoxliteError,
) -> BoxliteErrorCode {
    stop_box(handle, cb, user_data, out_error)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_get(
    runtime: *mut CBoxliteRuntime,
    id_or_name: *const c_char,
    cb: CBoxGetBoxCb,
    user_data: *mut c_void,
    out_error: *mut CBoxliteError,
) -> BoxliteErrorCode {
    attach_box(runtime, id_or_name, cb, user_data, out_error)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_remove(
    runtime: *mut CBoxliteRuntime,
    id_or_name: *const c_char,
    force: c_int,
    cb: CBoxRemoveBoxCb,
    user_data: *mut c_void,
    out_error: *mut CBoxliteError,
) -> BoxliteErrorCode {
    remove_box(runtime, id_or_name, force != 0, cb, user_data, out_error)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_start_box(
    handle: *mut CBoxHandle,
    cb: CBoxStartBoxCb,
    user_data: *mut c_void,
    out_error: *mut CBoxliteError,
) -> BoxliteErrorCode {
    start_box(handle, None, cb, user_data, out_error)
}

/// # Safety
/// Same handle and callback contract as boxlite_start_box.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_internal_runner_start(
    handle: *mut CBoxHandle,
    cpus: u8,
    memory_mib: u32,
    cb: CBoxStartBoxCb,
    user_data: *mut c_void,
    out_error: *mut CBoxliteError,
) -> BoxliteErrorCode {
    start_box(handle, Some((cpus, memory_mib)), cb, user_data, out_error)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_box_id(handle: *mut CBoxHandle) -> *mut c_char {
    box_id(handle)
}

/// Return an owned name string, or null for an unnamed/invalid handle.
/// Release the returned string with boxlite_free_string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_box_name(handle: *mut CBoxHandle) -> *mut c_char {
    if handle.is_null() {
        return ptr::null_mut();
    }
    unsafe { &*handle }
        .handle
        .name()
        .and_then(|name| CString::new(name).ok())
        .map_or(ptr::null_mut(), CString::into_raw)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_box_free(handle: *mut CBoxHandle) {
    box_free(handle)
}

/// Validate caller options before transferring ownership to asynchronous create.
unsafe fn create_box(
    runtime: *mut RuntimeHandle,
    opts: *mut OptionsHandle,
    key: Option<String>,
    cb: CBoxCreateBoxCb,
    user_data: *mut c_void,
    out_error: *mut FFIError,
) -> BoxliteErrorCode {
    unsafe {
        if runtime.is_null() {
            write_error(out_error, null_pointer_error("runtime"));
            return BoxliteErrorCode::InvalidArgument;
        }
        if opts.is_null() {
            write_error(out_error, null_pointer_error("opts"));
            return BoxliteErrorCode::InvalidArgument;
        }
        let cb = crate::unwrap_cb_or_return!(cb, out_error);
        if let Err(error) = (*opts).validate_checkpoint() {
            write_error(out_error, error);
            return BoxliteErrorCode::InvalidArgument;
        }

        if let Some(selection) = &(*opts).proxy {
            if selection.is_err() || key.is_some() {
                write_error(
                    out_error,
                    BoxliteError::InvalidArgument("invalid proxy selection for create".into()),
                );
                return BoxliteErrorCode::InvalidArgument;
            }
            if let Err(e) =
                crate::util::ensure_runtime_live(&(*runtime).liveness, "create with proxy")
            {
                write_error(out_error, e);
                return BoxliteErrorCode::Stopped;
            }
        }

        // Security is applied to the options object directly by the
        // enable/disable setters (two-state, nothing to validate), so there is
        // no deferred preset to resolve here.
        let runtime_ref = &*runtime;
        let mut opts_handle = Box::from_raw(opts);
        let runtime_clone = runtime_ref.runtime.clone();
        let tokio_rt = runtime_ref.tokio_rt.clone();
        let queue = runtime_ref.queue.clone();
        let liveness = Arc::clone(&runtime_ref.liveness);
        let user_data_addr = user_data as usize;
        let task_tokio_rt = tokio_rt.clone();
        let task_queue = queue.clone();

        let own = move |handle: LiteBox| {
            let box_id = handle.id().clone();
            crate::event_queue::OwnedFfiPtr::new(Box::new(BoxHandle {
                handle: Arc::new(handle),
                box_id,
                tokio_rt: task_tokio_rt,
                queue: task_queue,
                liveness,
            }))
        };
        if let Some(Ok(selection)) = opts_handle.proxy.take() {
            spawn_managed_create(&tokio_rt, queue, cb, user_data_addr, async move {
                runtime_clone
                    .create_with_proxy_preference(
                        opts_handle.options,
                        opts_handle.name,
                        selection.name.as_deref(),
                        selection.udp,
                    )
                    .await
                    .map(own)
            });
            return BoxliteErrorCode::Ok;
        }
        spawn_box_op(
            &tokio_rt,
            queue,
            "create",
            async move {
                match key {
                    Some(key) => {
                        runtime_clone
                            .create_for_runner(opts_handle.options, opts_handle.name, key)
                            .await
                    }
                    None => {
                        runtime_clone
                            .create(opts_handle.options, opts_handle.name)
                            .await
                    }
                }
                .map(own)
            },
            move |result| RuntimeEvent::CreateBox {
                cb,
                user_data: user_data_addr,
                result,
            },
        );

        BoxliteErrorCode::Ok
    }
}

/// Refuse checkpoint overrides before adopting a named Box or transferring options.
unsafe fn get_or_create_box(
    runtime: *mut RuntimeHandle,
    opts: *mut OptionsHandle,
    cb: CBoxGetOrCreateBoxCb,
    user_data: *mut c_void,
    out_error: *mut FFIError,
) -> BoxliteErrorCode {
    unsafe {
        if runtime.is_null() {
            write_error(out_error, null_pointer_error("runtime"));
            return BoxliteErrorCode::InvalidArgument;
        }
        if opts.is_null() {
            write_error(out_error, null_pointer_error("opts"));
            return BoxliteErrorCode::InvalidArgument;
        }
        if (*opts).proxy.is_some() {
            write_error(
                out_error,
                BoxliteError::InvalidArgument("proxy selection requires create".into()),
            );
            return BoxliteErrorCode::InvalidArgument;
        }
        let cb = crate::unwrap_cb_or_return!(cb, out_error);
        if let Err(error) = (*opts).validate_checkpoint() {
            write_error(out_error, error);
            return BoxliteErrorCode::InvalidArgument;
        }

        let runtime_ref = &*runtime;
        let opts_handle = Box::from_raw(opts);
        let runtime_clone = runtime_ref.runtime.clone();
        let tokio_rt = runtime_ref.tokio_rt.clone();
        let queue = runtime_ref.queue.clone();
        let liveness = Arc::clone(&runtime_ref.liveness);
        let user_data_addr = user_data as usize;
        let task_tokio_rt = tokio_rt.clone();
        let task_queue = queue.clone();

        spawn_box_op(
            &tokio_rt,
            queue,
            "get_or_create",
            async move {
                runtime_clone
                    .get_or_create(opts_handle.options, opts_handle.name)
                    .await
                    .map(|(handle, created)| {
                        let box_id = handle.id().clone();
                        let boxed = Box::new(BoxHandle {
                            handle: Arc::new(handle),
                            box_id,
                            tokio_rt: task_tokio_rt,
                            queue: task_queue,
                            liveness,
                        });
                        (crate::event_queue::OwnedFfiPtr::new(boxed), created)
                    })
            },
            move |result| RuntimeEvent::GetOrCreateBox {
                cb,
                user_data: user_data_addr,
                result,
            },
        );

        BoxliteErrorCode::Ok
    }
}

unsafe fn stop_box(
    handle: *mut BoxHandle,
    cb: CBoxStopBoxCb,
    user_data: *mut c_void,
    out_error: *mut FFIError,
) -> BoxliteErrorCode {
    unsafe {
        if handle.is_null() {
            write_error(out_error, null_pointer_error("handle"));
            return BoxliteErrorCode::InvalidArgument;
        }
        let cb = crate::unwrap_cb_or_return!(cb, out_error);

        let handle_ref = &*handle;
        let lite = handle_ref.handle.clone();
        let queue = handle_ref.queue.clone();
        let user_data_addr = user_data as usize;

        spawn_box_op(
            &handle_ref.tokio_rt,
            queue,
            "stop",
            async move { lite.stop().await },
            move |result| RuntimeEvent::StopBox {
                cb,
                user_data: user_data_addr,
                result,
            },
        );

        BoxliteErrorCode::Ok
    }
}

unsafe fn attach_box(
    runtime: *mut RuntimeHandle,
    id_or_name: *const c_char,
    cb: CBoxGetBoxCb,
    user_data: *mut c_void,
    out_error: *mut FFIError,
) -> BoxliteErrorCode {
    unsafe {
        if runtime.is_null() {
            write_error(out_error, null_pointer_error("runtime"));
            return BoxliteErrorCode::InvalidArgument;
        }

        let id_str = match c_str_to_string(id_or_name) {
            Ok(s) => s,
            Err(e) => {
                write_error(out_error, e);
                return BoxliteErrorCode::InvalidArgument;
            }
        };
        let cb = crate::unwrap_cb_or_return!(cb, out_error);

        let runtime_ref = &*runtime;
        let runtime_clone = runtime_ref.runtime.clone();
        let tokio_rt = runtime_ref.tokio_rt.clone();
        let queue = runtime_ref.queue.clone();
        let liveness = Arc::clone(&runtime_ref.liveness);
        let user_data_addr = user_data as usize;
        let task_tokio_rt = tokio_rt.clone();
        let task_queue = queue.clone();

        spawn_box_op(
            &tokio_rt,
            queue,
            "get",
            async move {
                match runtime_clone.get(&id_str).await {
                    Ok(Some(handle)) => {
                        let box_id = handle.id().clone();
                        let boxed = Box::new(BoxHandle {
                            handle: Arc::new(handle),
                            box_id,
                            tokio_rt: task_tokio_rt,
                            queue: task_queue,
                            liveness,
                        });
                        Ok(crate::event_queue::OwnedFfiPtr::new(boxed))
                    }
                    Ok(None) => Err(BoxliteError::NotFound(format!("Box not found: {id_str}"))),
                    Err(e) => Err(e),
                }
            },
            move |result| RuntimeEvent::GetBox {
                cb,
                user_data: user_data_addr,
                result,
            },
        );

        BoxliteErrorCode::Ok
    }
}

unsafe fn remove_box(
    runtime: *mut RuntimeHandle,
    id_or_name: *const c_char,
    force: bool,
    cb: CBoxRemoveBoxCb,
    user_data: *mut c_void,
    out_error: *mut FFIError,
) -> BoxliteErrorCode {
    unsafe {
        if runtime.is_null() {
            write_error(out_error, null_pointer_error("runtime"));
            return BoxliteErrorCode::InvalidArgument;
        }

        let id_str = match c_str_to_string(id_or_name) {
            Ok(s) => s,
            Err(e) => {
                write_error(out_error, e);
                return BoxliteErrorCode::InvalidArgument;
            }
        };
        let cb = crate::unwrap_cb_or_return!(cb, out_error);

        let runtime_ref = &*runtime;
        let runtime_clone = runtime_ref.runtime.clone();
        let queue = runtime_ref.queue.clone();
        let user_data_addr = user_data as usize;

        spawn_box_op(
            &runtime_ref.tokio_rt,
            queue,
            "remove",
            async move { runtime_clone.remove(&id_str, force).await.map(|_| ()) },
            move |result| RuntimeEvent::RemoveBox {
                cb,
                user_data: user_data_addr,
                result,
            },
        );

        BoxliteErrorCode::Ok
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_internal_go_remove_created(
    runtime: *mut CBoxliteRuntime,
    handle: *mut CBoxHandle,
    cb: CBoxRemoveBoxCb,
    user_data: *mut c_void,
    out_error: *mut FFIError,
) -> BoxliteErrorCode {
    let (Some(runtime), Some(handle)) = (unsafe { runtime.as_ref() }, unsafe { handle.as_ref() })
    else {
        return BoxliteErrorCode::InvalidArgument;
    };
    let cb = crate::unwrap_cb_or_return!(cb, out_error);
    if !Arc::ptr_eq(&runtime.liveness, &handle.liveness) || !runtime.liveness.is_alive() {
        return BoxliteErrorCode::Stopped;
    }
    let id = handle.box_id.clone();
    let rt = runtime.runtime.clone();
    let user_data = user_data as usize;
    spawn_box_op(
        &runtime.tokio_rt,
        runtime.queue.clone(),
        "remove created",
        async move { rt.remove_created_box(&id).await },
        move |result| RuntimeEvent::RemoveBox {
            cb,
            user_data,
            result,
        },
    );
    BoxliteErrorCode::Ok
}

unsafe fn start_box(
    handle: *mut BoxHandle,
    limits: Option<(u8, u32)>,
    cb: CBoxStartBoxCb,
    user_data: *mut c_void,
    out_error: *mut FFIError,
) -> BoxliteErrorCode {
    unsafe {
        if handle.is_null() {
            write_error(out_error, null_pointer_error("handle"));
            return BoxliteErrorCode::InvalidArgument;
        }
        let cb = crate::unwrap_cb_or_return!(cb, out_error);

        let handle_ref = &*handle;
        let lite = handle_ref.handle.clone();
        let queue = handle_ref.queue.clone();
        let user_data_addr = user_data as usize;

        spawn_box_op(
            &handle_ref.tokio_rt,
            queue,
            "start",
            async move {
                match limits {
                    Some((cpus, memory_mib)) => lite.start_with_limits(cpus, memory_mib).await,
                    None => lite.start().await,
                }
            },
            move |result| RuntimeEvent::StartBox {
                cb,
                user_data: user_data_addr,
                result,
            },
        );

        BoxliteErrorCode::Ok
    }
}

unsafe fn box_id(handle: *mut BoxHandle) -> *mut c_char {
    unsafe {
        if handle.is_null() {
            return ptr::null_mut();
        }

        let handle_ref = &*handle;
        let id_str = handle_ref.handle.id().to_string();

        match CString::new(id_str) {
            Ok(s) => s.into_raw(),
            Err(_) => ptr::null_mut(),
        }
    }
}

unsafe fn box_free(handle: *mut BoxHandle) {
    if !handle.is_null() {
        unsafe {
            drop(Box::from_raw(handle));
        }
    }
}

// Managed failures must never pass a peer's panic payload to the generic logger.
pub(crate) fn spawn_managed_create(
    tokio_rt: &TokioRuntime,
    queue: Arc<EventQueue>,
    cb: crate::event_queue::CBoxCreateBoxFn,
    user_data: usize,
    create: impl Future<
        Output = Result<crate::event_queue::OwnedFfiPtr<CBoxHandle>, boxlite::ManagedCreateError>,
    > + Send
    + 'static,
) {
    spawn_box_op(
        tokio_rt,
        queue,
        "create",
        async move {
            AssertUnwindSafe(create)
                .catch_unwind()
                .await
                .map_err(|_| BoxliteError::Internal("managed creation interrupted".into()))
        },
        move |result| RuntimeEvent::ManagedCreate {
            cb,
            user_data,
            result: result.unwrap_or_else(|source| {
                Err(boxlite::ManagedCreateError {
                    admission: boxlite::ManagedCreateAdmission::Unknown,
                    http_status: None,
                    box_id: None,
                    source,
                })
            }),
        },
    );
}

fn panic_message(payload: Box<dyn Any + Send>) -> String {
    if let Some(msg) = payload.downcast_ref::<&str>() {
        (*msg).to_string()
    } else if let Some(msg) = payload.downcast_ref::<String>() {
        msg.clone()
    } else {
        "unknown panic".to_string()
    }
}

/// Spawn a box lifecycle operation on `tokio_rt`, converting any panic into an
/// internal error event so the caller's callback is never silently lost.
fn spawn_box_op<T, Fut, MakeEvent>(
    tokio_rt: &TokioRuntime,
    queue: Arc<EventQueue>,
    op: &'static str,
    fut: Fut,
    make_event: MakeEvent,
) where
    T: Send + 'static,
    Fut: Future<Output = Result<T, BoxliteError>> + Send + 'static,
    MakeEvent: FnOnce(Result<T, BoxliteError>) -> RuntimeEvent + Send + 'static,
{
    tokio_rt.spawn(async move {
        let result = match AssertUnwindSafe(fut).catch_unwind().await {
            Ok(result) => result,
            Err(payload) => {
                let msg = panic_message(payload);
                tracing::error!(op, panic = %msg, "C SDK box task panicked");
                Err(BoxliteError::Internal(format!("box {op} panicked: {msg}")))
            }
        };
        push_event(&queue, make_event(result)).await;
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    extern "C" fn noop_start_cb(_error: *mut CBoxliteError, _user_data: *mut c_void) {}

    fn wait_for_event(queue: &EventQueue, timeout: Duration) -> Option<RuntimeEvent> {
        let deadline = Instant::now() + timeout;
        let mut guard = queue.inner.lock().unwrap();
        while guard.is_empty() {
            let remaining = deadline.checked_duration_since(Instant::now())?;
            let (next_guard, wait_res) = queue.cv.wait_timeout(guard, remaining).unwrap();
            guard = next_guard;
            if wait_res.timed_out() && guard.is_empty() {
                return None;
            }
        }
        guard.pop_front()
    }

    #[test]
    fn spawn_box_op_converts_panic_into_error_event() {
        let rt = TokioRuntime::new().expect("create tokio runtime");
        let queue = Arc::new(EventQueue::new());

        // String panic payload (same type as UTF-8 char-boundary slice panics)
        spawn_box_op::<(), _, _>(
            &rt,
            Arc::clone(&queue),
            "start",
            async move {
                let detail = "char boundary";
                panic!("simulated start panic: {detail}");
            },
            |result| RuntimeEvent::StartBox {
                cb: noop_start_cb,
                user_data: 0x1234,
                result,
            },
        );

        let event = wait_for_event(&queue, Duration::from_secs(1))
            .expect("panicking box op must enqueue an error event instead of hanging");
        match event {
            RuntimeEvent::StartBox {
                user_data,
                result: Err(BoxliteError::Internal(msg)),
                ..
            } => {
                assert_eq!(user_data, 0x1234);
                assert!(msg.contains("start"), "expected op name in message: {msg}");
                assert!(
                    msg.contains("simulated start panic: char boundary"),
                    "expected panic detail in message: {msg}"
                );
            }
            other => panic!(
                "expected StartBox Internal error, got different event: {:?}",
                std::mem::discriminant(&other)
            ),
        }

        // &'static str panic payload
        spawn_box_op::<(), _, _>(
            &rt,
            Arc::clone(&queue),
            "stop",
            async move {
                panic!("static panic message");
            },
            |result| RuntimeEvent::StopBox {
                cb: noop_start_cb,
                user_data: 0x5678,
                result,
            },
        );

        let event = wait_for_event(&queue, Duration::from_secs(1))
            .expect("panicking box op must enqueue an error event instead of hanging");
        match event {
            RuntimeEvent::StopBox {
                user_data,
                result: Err(BoxliteError::Internal(msg)),
                ..
            } => {
                assert_eq!(user_data, 0x5678);
                assert!(msg.contains("stop"), "expected op name in message: {msg}");
                assert!(
                    msg.contains("static panic message"),
                    "expected panic detail in message: {msg}"
                );
            }
            other => panic!(
                "expected StopBox Internal error, got different event: {:?}",
                std::mem::discriminant(&other)
            ),
        }
    }

    #[test]
    fn spawn_box_op_forwards_ok_and_err_results() {
        let rt = TokioRuntime::new().expect("create tokio runtime");
        let queue = Arc::new(EventQueue::new());

        spawn_box_op::<(), _, _>(
            &rt,
            Arc::clone(&queue),
            "start",
            async { Ok(()) },
            |result| RuntimeEvent::StartBox {
                cb: noop_start_cb,
                user_data: 1,
                result,
            },
        );
        match wait_for_event(&queue, Duration::from_secs(1)).expect("expected Ok event") {
            RuntimeEvent::StartBox {
                user_data: 1,
                result: Ok(()),
                ..
            } => {}
            _ => panic!("expected StartBox Ok(())"),
        }

        spawn_box_op::<(), _, _>(
            &rt,
            Arc::clone(&queue),
            "remove",
            async { Err(BoxliteError::NotFound("missing".into())) },
            |result| RuntimeEvent::RemoveBox {
                cb: noop_start_cb,
                user_data: 2,
                result,
            },
        );
        match wait_for_event(&queue, Duration::from_secs(1)).expect("expected Err event") {
            RuntimeEvent::RemoveBox {
                user_data: 2,
                result: Err(BoxliteError::NotFound(msg)),
                ..
            } => assert_eq!(msg, "missing"),
            _ => panic!("expected RemoveBox NotFound error"),
        }
    }
}
