//! Checkpoint management uses the runtime's post-and-drain completion queue.
//! Inputs are copied synchronously; successful callbacks own their metadata or
//! Box handle. Releasing a result handle never removes a native Box.

use std::ffi::CString;
use std::future::Future;
use std::os::raw::{c_char, c_int, c_void};
use std::sync::Arc;

use boxlite::{
    BoxliteError, BoxliteResult, BoxliteRuntime, CheckpointInfo, CheckpointKind, CheckpointOptions,
};
use tokio::runtime::Runtime as TokioRuntime;

use crate::archive::TokioRuntimeDropGuard;
use crate::error::{BoxliteErrorCode, error_to_code, null_pointer_error, write_error};
use crate::event_queue::{
    CBoxRemoveBoxCb, CCheckpointInfoCb, CCheckpointListCb, EventQueue, OwnedFfiPtr, RuntimeEvent,
    push_event,
};
use crate::info::{free_raw_slice, into_raw_slice};
use crate::{CBoxliteError, CBoxliteRuntime};

/// Callback-owned checkpoint metadata. Release with boxlite_free_checkpoint_info.
#[repr(C)]
pub struct CCheckpointInfo {
    pub id: *mut c_char,
    pub name: *mut c_char,
    pub source_box_id: *mut c_char,
    pub created_at: *mut c_char,
    pub size_bytes: u64,
    /// Lowercase creating, ready, failed, or deleting.
    pub state: *mut c_char,
    /// Null unless the server reports a failure reason.
    pub error_reason: *mut c_char,
    /// Archived guest memory size, or zero when absent.
    pub memory_size_bytes: u64,
    /// One when memory_size_bytes is present, including a reported zero.
    pub has_memory_size_bytes: c_int,
    /// Lowercase disk, full, or unknown.
    pub kind: *mut c_char,
}

impl CCheckpointInfo {
    fn new(info: CheckpointInfo) -> BoxliteResult<Self> {
        let reason = info
            .error_reason
            .map(CString::new)
            .transpose()
            .map_err(|_| {
                BoxliteError::Internal("checkpoint failure reason contains a NUL byte".into())
            })?;
        let values = [
            info.id,
            info.name,
            info.source_box_id,
            info.created_at.to_rfc3339(),
            format!("{:?}", info.state).to_lowercase(),
            info.kind.as_str().to_owned(),
        ];
        // Validate every string before transferring any allocation to raw C ownership.
        let mut strings = values
            .into_iter()
            .map(|value| {
                CString::new(value).map_err(|_| {
                    BoxliteError::Internal("checkpoint metadata contains a NUL byte".into())
                })
            })
            .collect::<BoxliteResult<Vec<_>>>()?
            .into_iter();
        Ok(Self {
            id: strings.next().unwrap().into_raw(),
            name: strings.next().unwrap().into_raw(),
            source_box_id: strings.next().unwrap().into_raw(),
            created_at: strings.next().unwrap().into_raw(),
            size_bytes: info.size_bytes,
            state: strings.next().unwrap().into_raw(),
            error_reason: reason.map_or(std::ptr::null_mut(), CString::into_raw),
            memory_size_bytes: info.memory_size_bytes.unwrap_or_default(),
            has_memory_size_bytes: c_int::from(info.memory_size_bytes.is_some()),
            kind: strings.next().unwrap().into_raw(),
        })
    }
}

impl Drop for CCheckpointInfo {
    fn drop(&mut self) {
        for value in [
            self.id,
            self.name,
            self.source_box_id,
            self.created_at,
            self.state,
            self.error_reason,
            self.kind,
        ] {
            if !value.is_null() {
                unsafe {
                    drop(CString::from_raw(value));
                }
            }
        }
    }
}

/// Entries belong to this list; release once with boxlite_free_checkpoint_list.
#[repr(C)]
pub struct CCheckpointList {
    pub items: *mut CCheckpointInfo,
    pub count: c_int,
}

impl Drop for CCheckpointList {
    fn drop(&mut self) {
        unsafe {
            free_raw_slice(self.items, self.count);
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_free_checkpoint_info(info: *mut CCheckpointInfo) {
    if !info.is_null() {
        unsafe {
            drop(Box::from_raw(info));
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_free_checkpoint_list(list: *mut CCheckpointList) {
    if !list.is_null() {
        unsafe {
            drop(Box::from_raw(list));
        }
    }
}

macro_rules! input_or_return {
    ($input:expr, $out_error:expr) => {
        match $input {
            Ok(value) => value,
            Err(error) => {
                let code = error_to_code(&error);
                unsafe {
                    write_error($out_error, error);
                }
                return code;
            }
        }
    };
}

unsafe fn optional(value: *const c_char) -> BoxliteResult<Option<String>> {
    if value.is_null() {
        Ok(None)
    } else {
        unsafe { required(value).map(Some) }
    }
}

unsafe fn required(value: *const c_char) -> BoxliteResult<String> {
    if value.is_null() {
        return Err(null_pointer_error("checkpoint string"));
    }
    unsafe { crate::util::c_str_to_string(value) }
        .map_err(|error| BoxliteError::InvalidArgument(error.to_string()))
}

/// Queue capture; name may be null. Runtime, source and callback must be valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_checkpoint_create(
    runtime: *mut CBoxliteRuntime,
    source: *const c_char,
    name: *const c_char,
    cb: CCheckpointInfoCb,
    user_data: *mut c_void,
    out_error: *mut CBoxliteError,
) -> BoxliteErrorCode {
    unsafe {
        boxlite_checkpoint_create_with_options(
            runtime,
            source,
            name,
            std::ptr::null(),
            cb,
            user_data,
            out_error,
        )
    }
}

/// Queue capture with an optional kind. Null or "disk" selects a disk checkpoint.
/// "full" includes guest memory and VM state.
/// Invalid kinds return InvalidArgument synchronously without invoking the callback.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_checkpoint_create_with_options(
    runtime: *mut CBoxliteRuntime,
    source: *const c_char,
    name: *const c_char,
    kind: *const c_char,
    cb: CCheckpointInfoCb,
    user_data: *mut c_void,
    out_error: *mut CBoxliteError,
) -> BoxliteErrorCode {
    let cb = crate::unwrap_cb_or_return!(cb, out_error);
    let source = input_or_return!(unsafe { required(source) }, out_error);
    let name = input_or_return!(unsafe { optional(name) }, out_error);
    let kind = input_or_return!(
        unsafe { optional(kind) }.and_then(|kind| match kind.as_deref() {
            None => Ok(None),
            Some("disk") => Ok(Some(CheckpointKind::Disk)),
            Some("full") => Ok(Some(CheckpointKind::Full)),
            Some(_) => Err(BoxliteError::InvalidArgument(
                "checkpoint kind must be disk or full".into(),
            )),
        }),
        out_error
    );
    let user_data = user_data as usize;
    unsafe {
        submit(runtime, out_error, move |runtime, _, _| async move {
            let result = runtime
                .checkpoints()
                .create_with_options(&source, name, CheckpointOptions { kind })
                .await
                .and_then(CCheckpointInfo::new)
                .map(|info| OwnedFfiPtr::new(Box::new(info)));
            RuntimeEvent::CheckpointInfo {
                cb,
                user_data,
                result,
            }
        })
    }
}

/// Queue metadata lookup by ID or name. All inputs except out_error are required.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_checkpoint_get(
    runtime: *mut CBoxliteRuntime,
    key: *const c_char,
    cb: CCheckpointInfoCb,
    user_data: *mut c_void,
    out_error: *mut CBoxliteError,
) -> BoxliteErrorCode {
    let cb = crate::unwrap_cb_or_return!(cb, out_error);
    let key = input_or_return!(unsafe { required(key) }, out_error);
    let user_data = user_data as usize;
    unsafe {
        submit(runtime, out_error, move |runtime, _, _| async move {
            let result = runtime
                .checkpoints()
                .get(&key)
                .await
                .and_then(CCheckpointInfo::new)
                .map(|info| OwnedFfiPtr::new(Box::new(info)));
            RuntimeEvent::CheckpointInfo {
                cb,
                user_data,
                result,
            }
        })
    }
}

/// Queue listing. Runtime and callback must be valid; user_data is opaque.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_checkpoint_list(
    runtime: *mut CBoxliteRuntime,
    cb: CCheckpointListCb,
    user_data: *mut c_void,
    out_error: *mut CBoxliteError,
) -> BoxliteErrorCode {
    let cb = crate::unwrap_cb_or_return!(cb, out_error);
    let user_data = user_data as usize;
    unsafe {
        submit(runtime, out_error, move |runtime, _, _| async move {
            let result = runtime.checkpoints().list().await.and_then(|infos| {
                let items = infos
                    .into_iter()
                    .map(CCheckpointInfo::new)
                    .collect::<BoxliteResult<Vec<_>>>()?;
                let (items, count) = into_raw_slice(items);
                Ok(OwnedFfiPtr::new(Box::new(CCheckpointList { items, count })))
            });
            RuntimeEvent::CheckpointList {
                cb,
                user_data,
                result,
            }
        })
    }
}

/// Queue deletion; force only ignores absence. Completion has no owned payload.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_checkpoint_remove(
    runtime: *mut CBoxliteRuntime,
    key: *const c_char,
    force: c_int,
    cb: CBoxRemoveBoxCb,
    user_data: *mut c_void,
    out_error: *mut CBoxliteError,
) -> BoxliteErrorCode {
    let cb = crate::unwrap_cb_or_return!(cb, out_error);
    let key = input_or_return!(unsafe { required(key) }, out_error);
    let user_data = user_data as usize;
    unsafe {
        submit(runtime, out_error, move |runtime, _, _| async move {
            let result = runtime.checkpoints().remove(&key, force != 0).await;
            RuntimeEvent::RemoveBox {
                cb,
                user_data,
                result,
            }
        })
    }
}

unsafe fn submit<F>(
    runtime: *mut CBoxliteRuntime,
    out_error: *mut CBoxliteError,
    build: impl FnOnce(BoxliteRuntime, Arc<TokioRuntime>, Arc<EventQueue>) -> F + Send + 'static,
) -> BoxliteErrorCode
where
    F: Future<Output = RuntimeEvent> + Send + 'static,
{
    if runtime.is_null() {
        unsafe {
            write_error(out_error, null_pointer_error("runtime"));
        }
        return BoxliteErrorCode::InvalidArgument;
    }
    let runtime = unsafe { &*runtime };
    if let Err(error) = crate::util::ensure_runtime_live(&runtime.liveness, "manage checkpoints") {
        let code = error_to_code(&error);
        unsafe {
            write_error(out_error, error);
        }
        return code;
    }
    let core = runtime.runtime.clone();
    let task_runtime = runtime.tokio_rt.clone();
    let queue = runtime.queue.clone();
    runtime.tokio_rt.spawn(async move {
        let _guard = TokioRuntimeDropGuard::new(task_runtime.clone());
        let event = build(core, task_runtime, queue.clone()).await;
        push_event(&queue, event).await;
    });
    BoxliteErrorCode::Ok
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::{RuntimeHandle, RuntimeLiveness, create_tokio_runtime};
    use std::ptr;
    use std::sync::mpsc;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    #[test]
    fn checkpoint_c_metadata_preserves_kind_and_optional_memory_size() {
        for (kind, memory, expected_kind, expected_flag) in [
            (CheckpointKind::Disk, None, c"disk", 0),
            (CheckpointKind::Full, Some(0), c"full", 1),
            (CheckpointKind::Full, Some(4096), c"full", 1),
            (CheckpointKind::Unknown, None, c"unknown", 0),
        ] {
            let info = CCheckpointInfo::new(CheckpointInfo {
                id: "checkpoint-1".into(),
                name: "backup".into(),
                source_box_id: "source-1".into(),
                created_at: "2026-11-06T00:00:00Z".parse().unwrap(),
                size_bytes: 8192,
                state: Default::default(),
                error_reason: None,
                kind,
                memory_size_bytes: memory,
            })
            .unwrap();
            assert_eq!(info.memory_size_bytes, memory.unwrap_or_default());
            assert_eq!(info.has_memory_size_bytes, expected_flag);
            unsafe {
                assert_eq!(std::ffi::CStr::from_ptr(info.kind), expected_kind);
                boxlite_free_checkpoint_info(Box::into_raw(Box::new(info)));
            }
        }
    }

    extern "C" fn list_received(
        list: *mut CCheckpointList,
        error: *mut CBoxliteError,
        data: *mut c_void,
    ) {
        let sender = unsafe {
            &*(data as *const mpsc::Sender<(c_int, BoxliteErrorCode, std::thread::ThreadId)>)
        };
        let count = if list.is_null() {
            -1
        } else {
            unsafe { (*list).count }
        };
        let code = if error.is_null() {
            BoxliteErrorCode::Ok
        } else {
            unsafe { (*error).code }
        };
        let _ = sender.send((count, code, std::thread::current().id()));
        unsafe {
            boxlite_free_checkpoint_list(list);
        }
    }

    #[test]
    fn checkpoint_c_boundary_validates_runtime_callback_and_liveness() {
        let home = std::env::temp_dir().join(format!(
            "boxlite-checkpoint-c-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let core = BoxliteRuntime::new_for_test(boxlite::BoxliteOptions {
            home_dir: home.clone(),
            ..Default::default()
        })
        .unwrap();
        let mut runtime = RuntimeHandle {
            runtime: core,
            tokio_rt: create_tokio_runtime().unwrap(),
            liveness: Arc::new(RuntimeLiveness::new()),
            queue: Arc::new(EventQueue::new()),
        };
        let mut error = crate::error::FFIError::default();
        unsafe {
            assert_eq!(
                boxlite_checkpoint_list(
                    ptr::null_mut(),
                    Some(list_received),
                    ptr::null_mut(),
                    &mut error
                ),
                BoxliteErrorCode::InvalidArgument
            );
            crate::boxlite_error_free(&mut error);
            assert_eq!(
                boxlite_checkpoint_list(&mut runtime, None, ptr::null_mut(), &mut error),
                BoxliteErrorCode::InvalidArgument
            );
            crate::boxlite_error_free(&mut error);
            let (sender, receiver) =
                mpsc::channel::<(c_int, BoxliteErrorCode, std::thread::ThreadId)>();
            let data = &sender as *const _ as *mut c_void;
            assert_eq!(
                boxlite_checkpoint_list(&mut runtime, Some(list_received), data, &mut error),
                BoxliteErrorCode::Ok
            );
            assert!(
                receiver.try_recv().is_err(),
                "callbacks run only when the caller drains"
            );
            crate::boxlite_runtime_drain(&mut runtime, 5000, &mut error);
            let (count, code, thread) = receiver.recv_timeout(Duration::from_secs(1)).unwrap();
            assert_eq!(count, -1);
            assert_eq!(code, BoxliteErrorCode::Unsupported);
            assert_eq!(thread, std::thread::current().id());
            runtime.liveness.mark_closed();
            assert_eq!(
                boxlite_checkpoint_list(&mut runtime, Some(list_received), data, &mut error),
                BoxliteErrorCode::Stopped
            );
            crate::boxlite_error_free(&mut error);
        }
        drop(runtime);
        std::fs::remove_dir_all(home).unwrap();
    }

    extern "C" fn metadata_received(
        info: *mut CCheckpointInfo,
        _: *mut CBoxliteError,
        data: *mut c_void,
    ) {
        let sender = unsafe { &*(data as *const mpsc::Sender<()>) };
        let _ = sender.send(());
        unsafe { boxlite_free_checkpoint_info(info) };
    }

    #[test]
    fn checkpoint_c_boundary_refuses_null_and_non_utf8_strings_before_queueing() {
        let home = std::env::temp_dir().join(format!(
            "boxlite-checkpoint-c-strings-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut runtime = RuntimeHandle {
            runtime: BoxliteRuntime::new_for_test(boxlite::BoxliteOptions {
                home_dir: home.clone(),
                ..Default::default()
            })
            .unwrap(),
            tokio_rt: create_tokio_runtime().unwrap(),
            liveness: Arc::new(RuntimeLiveness::new()),
            queue: Arc::new(EventQueue::new()),
        };
        let (sender, receiver) = mpsc::channel::<()>();
        let data = &sender as *const _ as *mut c_void;
        let mut error = crate::error::FFIError::default();
        let invalid = [255u8, 0];
        for source in [ptr::null(), invalid.as_ptr().cast()] {
            unsafe {
                assert_eq!(
                    boxlite_checkpoint_create(
                        &mut runtime,
                        source,
                        ptr::null(),
                        Some(metadata_received),
                        data,
                        &mut error
                    ),
                    BoxliteErrorCode::InvalidArgument
                );
                crate::boxlite_error_free(&mut error);
                assert_eq!(
                    boxlite_checkpoint_get(
                        &mut runtime,
                        source,
                        Some(metadata_received),
                        data,
                        &mut error
                    ),
                    BoxliteErrorCode::InvalidArgument
                );
                crate::boxlite_error_free(&mut error);
            }
        }
        for kind in [
            c"".as_ptr(),
            c"unknown".as_ptr(),
            c"bogus".as_ptr(),
            invalid.as_ptr().cast(),
        ] {
            unsafe {
                assert_eq!(
                    boxlite_checkpoint_create_with_options(
                        &mut runtime,
                        c"source-1".as_ptr(),
                        ptr::null(),
                        kind,
                        Some(metadata_received),
                        data,
                        &mut error,
                    ),
                    BoxliteErrorCode::InvalidArgument
                );
                assert_eq!(error.code, BoxliteErrorCode::InvalidArgument);
                crate::boxlite_error_free(&mut error);
            }
        }
        unsafe {
            assert_eq!(crate::boxlite_runtime_drain(&mut runtime, 0, &mut error), 0);
        }
        assert!(
            receiver.try_recv().is_err(),
            "invalid input queued a callback"
        );
        drop(runtime);
        std::fs::remove_dir_all(home).unwrap();
    }

    type Reply = (BoxliteErrorCode, String);

    fn reply_code(error: *mut CBoxliteError) -> BoxliteErrorCode {
        if error.is_null() {
            BoxliteErrorCode::Ok
        } else {
            unsafe { (*error).code }
        }
    }

    fn send_reply(data: *mut c_void, error: *mut CBoxliteError, value: String) {
        let sender = unsafe { &*(data as *const mpsc::Sender<Reply>) };
        let _ = sender.send((reply_code(error), value));
    }

    extern "C" fn checkpoint_metadata_reply(
        info: *mut CCheckpointInfo,
        error: *mut CBoxliteError,
        data: *mut c_void,
    ) {
        let value = if info.is_null() {
            String::new()
        } else {
            unsafe {
                let reason = if (*info).error_reason.is_null() {
                    String::new()
                } else {
                    std::ffi::CStr::from_ptr((*info).error_reason)
                        .to_string_lossy()
                        .into_owned()
                };
                format!(
                    "{}:{}:{reason}:{}:{}:{}",
                    std::ffi::CStr::from_ptr((*info).id).to_string_lossy(),
                    std::ffi::CStr::from_ptr((*info).state).to_string_lossy(),
                    std::ffi::CStr::from_ptr((*info).kind).to_string_lossy(),
                    (*info).has_memory_size_bytes,
                    (*info).memory_size_bytes,
                )
            }
        };
        unsafe { boxlite_free_checkpoint_info(info) };
        send_reply(data, error, value);
    }

    extern "C" fn checkpoint_list_reply(
        list: *mut CCheckpointList,
        error: *mut CBoxliteError,
        data: *mut c_void,
    ) {
        let value = if list.is_null() {
            String::new()
        } else {
            unsafe { (*list).count.to_string() }
        };
        unsafe { boxlite_free_checkpoint_list(list) };
        send_reply(data, error, value);
    }

    extern "C" fn checkpoint_box_reply(
        handle: *mut crate::CBoxHandle,
        error: *mut CBoxliteError,
        data: *mut c_void,
    ) {
        let value = if handle.is_null() {
            String::new()
        } else {
            let name = unsafe { crate::box_handle::boxlite_box_name(handle) };
            let name_value = if name.is_null() {
                "<unnamed>".into()
            } else {
                unsafe { std::ffi::CStr::from_ptr(name) }
                    .to_string_lossy()
                    .into_owned()
            };
            unsafe { crate::boxlite_free_string(name) };
            format!("{}:{name_value}", unsafe { &(*handle).box_id })
        };
        unsafe { crate::box_handle::boxlite_box_free(handle) };
        send_reply(data, error, value);
    }

    extern "C" fn checkpoint_remove_reply(error: *mut CBoxliteError, data: *mut c_void) {
        send_reply(data, error, String::new());
    }

    #[test]
    fn checkpoint_c_rest_management_delivers_owned_results_and_errors_through_drain() {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::TcpListener;
        use std::time::Instant;

        let _strings = crate::FREE_STR_LOCK.lock().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        std::thread::scope(|scope| {
            let server = scope.spawn(move || {
                let mut requests = Vec::new();
                let mut memory_checkpoints_enabled = false;
                while requests.len() < 12 {
                    let deadline = Instant::now() + Duration::from_secs(5);
                    let (mut stream, _) = loop {
                        match listener.accept() {
                            Ok(connection) => break connection,
                            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                                assert!(Instant::now() < deadline, "C checkpoint HTTP request timed out");
                                std::thread::sleep(Duration::from_millis(1));
                            }
                            Err(error) => panic!("C checkpoint HTTP server: {error}"),
                        }
                    };
                    stream.set_nonblocking(false).unwrap();
                    stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                    stream.set_write_timeout(Some(Duration::from_secs(2))).unwrap();
                    let mut reader = BufReader::new(&mut stream);
                    let mut first = String::new();
                    reader.read_line(&mut first).unwrap();
                    let mut length = 0;
                    loop {
                        let mut line = String::new();
                        assert_ne!(reader.read_line(&mut line).unwrap(), 0, "incomplete HTTP request");
                        if line == "\r\n" { break; }
                        if let Some((key, value)) = line.split_once(':')
                            && key.eq_ignore_ascii_case("content-length") {
                            length = value.trim().parse::<usize>().unwrap();
                        }
                    }
                    let mut body = vec![0; length];
                    reader.read_exact(&mut body).unwrap();
                    drop(reader);
                    let mut request = first.split_whitespace();
                    let method = request.next().unwrap().to_owned();
                    let path = request.next().unwrap().to_owned();
                    let body = if body.is_empty() { serde_json::Value::Null } else { serde_json::from_slice(&body).unwrap() };
                    let mut info = serde_json::json!({"id":"checkpoint-1","name":"base","source_box_id":"source-1","created_at":"2026-11-06T00:00:00Z","size_bytes":4096,"state":"ready"});
                    if body["kind"] == "full" {
                        info["kind"] = "full".into();
                        info["memory_size_bytes"] = 0.into();
                    }
                    let (status, response) = if path.ends_with("/missing") {
                        (404, serde_json::json!({"message":"Checkpoint not found"}))
                    } else if path == "/v1/boxes" {
                        (200, serde_json::json!({"box_id":"target-1","name":"worker","status":"stopped","created_at":"2026-11-06T00:00:00Z","updated_at":"2026-11-06T00:00:00Z","image":"alpine:latest","cpus":2,"memory_mib":512}))
                    } else if path == "/v1/config" {
                        let response = serde_json::json!({"capabilities":{"memory_checkpoints_enabled":memory_checkpoints_enabled}});
                        memory_checkpoints_enabled = true;
                        (200, response)
                    } else if method == "GET" && path == "/v1/checkpoints" {
                        (200, serde_json::json!({"checkpoints":[info]}))
                    } else if method == "GET" {
                        let mut failed = info;
                        failed["state"] = "failed".into();
                        failed["error_reason"] = "upload failed".into();
                        (200, failed)
                    } else { (200, info) };
                    let response = response.to_string();
                    write!(stream,"HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",response.len()).unwrap();
                    requests.push((method, path, body));
                }
                requests
            });
            let mut runtime = RuntimeHandle {
                runtime: BoxliteRuntime::rest(boxlite::BoxliteRestOptions::new(format!(
                    "http://{address}"
                )))
                .unwrap(),
                tokio_rt: create_tokio_runtime().unwrap(),
                liveness: Arc::new(RuntimeLiveness::new()),
                queue: Arc::new(EventQueue::new()),
            };
            let (sender, receiver) = mpsc::channel::<Reply>();
            let data = &sender as *const _ as *mut c_void;
            let mut error = crate::error::FFIError::default();
            let source = CString::new("source-1").unwrap();
            let key = CString::new("checkpoint-1").unwrap();
            let name = CString::new("worker").unwrap();
            let mut drain = |runtime: &mut RuntimeHandle| {
                let deadline = Instant::now() + Duration::from_secs(5);
                loop {
                    unsafe { crate::boxlite_runtime_drain(runtime, 50, &mut error) };
                    if let Ok(reply) = receiver.try_recv() {
                        break reply;
                    }
                    assert!(
                        Instant::now() < deadline,
                        "checkpoint callback was not delivered"
                    );
                }
            };
            unsafe {
                for supplied_name in [name.as_ptr(), ptr::null()] {
                    assert_eq!(
                        boxlite_checkpoint_create(
                            &mut runtime,
                            source.as_ptr(),
                            supplied_name,
                            Some(checkpoint_metadata_reply),
                            data,
                            ptr::null_mut()
                        ),
                        BoxliteErrorCode::Ok
                    );
                    assert_eq!(
                        drain(&mut runtime),
                        (BoxliteErrorCode::Ok, "checkpoint-1:ready::disk:0:0".into())
                    );
                }
                assert_eq!(
                    boxlite_checkpoint_get(
                        &mut runtime,
                        key.as_ptr(),
                        Some(checkpoint_metadata_reply),
                        data,
                        ptr::null_mut()
                    ),
                    BoxliteErrorCode::Ok
                );
                assert_eq!(
                    drain(&mut runtime),
                    (
                        BoxliteErrorCode::Ok,
                        "checkpoint-1:failed:upload failed:disk:0:0".into()
                    )
                );
                assert_eq!(
                    boxlite_checkpoint_list(
                        &mut runtime,
                        Some(checkpoint_list_reply),
                        data,
                        ptr::null_mut()
                    ),
                    BoxliteErrorCode::Ok
                );
                assert_eq!(drain(&mut runtime), (BoxliteErrorCode::Ok, "1".into()));
                let options = Box::into_raw(Box::new(crate::options::OptionsHandle {
                    options: boxlite::BoxOptions::default().into(),
                    name: None,
                    checkpoint_override: false,
                    checkpoint_selected: false,
                    legacy_outbound_selected: false,
                }));
                crate::options::boxlite_options_set_checkpoint(options, key.as_ptr());
                crate::options::boxlite_options_set_name(options, name.as_ptr());
                assert_eq!(
                    crate::box_handle::boxlite_create_box(
                        &mut runtime,
                        options,
                        Some(checkpoint_box_reply),
                        data,
                        ptr::null_mut()
                    ),
                    BoxliteErrorCode::Ok
                );
                assert_eq!(
                    drain(&mut runtime),
                    (BoxliteErrorCode::Ok, "target-1:worker".into())
                );
                assert_eq!(
                    boxlite_checkpoint_remove(
                        &mut runtime,
                        key.as_ptr(),
                        1,
                        Some(checkpoint_remove_reply),
                        data,
                        ptr::null_mut()
                    ),
                    BoxliteErrorCode::Ok
                );
                assert_eq!(drain(&mut runtime), (BoxliteErrorCode::Ok, String::new()));
                let missing = CString::new("missing").unwrap();
                assert_eq!(
                    boxlite_checkpoint_get(
                        &mut runtime,
                        missing.as_ptr(),
                        Some(checkpoint_metadata_reply),
                        data,
                        ptr::null_mut()
                    ),
                    BoxliteErrorCode::Ok
                );
                assert_eq!(
                    drain(&mut runtime),
                    (BoxliteErrorCode::NotFound, String::new())
                );
                for (kind, code, metadata) in [
                    (
                        ptr::null(),
                        BoxliteErrorCode::Ok,
                        "checkpoint-1:ready::disk:0:0",
                    ),
                    (
                        c"disk".as_ptr(),
                        BoxliteErrorCode::Ok,
                        "checkpoint-1:ready::disk:0:0",
                    ),
                    (c"full".as_ptr(), BoxliteErrorCode::Unsupported, ""),
                    (
                        c"full".as_ptr(),
                        BoxliteErrorCode::Ok,
                        "checkpoint-1:ready::full:1:0",
                    ),
                ] {
                    assert_eq!(
                        boxlite_checkpoint_create_with_options(
                            &mut runtime,
                            source.as_ptr(),
                            ptr::null(),
                            kind,
                            Some(checkpoint_metadata_reply),
                            data,
                            ptr::null_mut(),
                        ),
                        BoxliteErrorCode::Ok
                    );
                    assert_eq!(drain(&mut runtime), (code, metadata.into()));
                }
            }
            let requests = server.join().unwrap();
            assert_eq!(
                requests[0].2,
                serde_json::json!({"source_box_id":"source-1","name":"worker"})
            );
            assert_eq!(
                requests[1].2,
                serde_json::json!({"source_box_id":"source-1"})
            );
            assert_eq!(requests[4].1, "/v1/boxes");
            assert_eq!(
                requests[4].2,
                serde_json::json!({"checkpoint_id":"checkpoint-1","name":"worker"})
            );
            assert_eq!(requests[5].1, "/v1/checkpoints/checkpoint-1?force=true");
            for request in &requests[7..9] {
                assert_eq!(request.0, "POST");
                assert_eq!(request.1, "/v1/checkpoints");
                assert_eq!(request.2, requests[1].2);
            }
            for request in &requests[9..11] {
                assert_eq!(request.0, "GET");
                assert_eq!(request.1, "/v1/config");
            }
            assert_eq!(requests[11].0, "POST");
            assert_eq!(requests[11].1, "/v1/checkpoints");
            assert_eq!(
                requests[11].2,
                serde_json::json!({"source_box_id":"source-1","kind":"full"})
            );
        });
    }
}
