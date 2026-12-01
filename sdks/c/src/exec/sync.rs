//! Synchronous non-interactive command execution for the BoxLite C SDK.

use std::ffi::CString;
use std::os::raw::{c_char, c_int, c_void};
use std::ptr;

use boxlite::BoxliteError;

use super::command::{BoxliteCommand, parse_boxlite_command_with_name};
use crate::error::{BoxliteErrorCode, error_to_code, null_pointer_error, write_error};
use crate::event_queue::{CBoxSyncExecCb, OwnedFfiPtr, RuntimeEvent, push_event};
use crate::{CBoxHandle, CBoxliteError};

/// Exit status and bounded output of a synchronous non-interactive execution.
///
/// `stdout_text` and `stderr_text` are always non-NULL and NUL-terminated
/// (`len + 1` bytes allocated), while `stdout_len` and `stderr_len` record the
/// exact byte length (preserving any interior NULs for binary-aware callers).
/// `error_message` is NULL when no error message is present.
///
/// Release with `boxlite_free_sync_exec_result`.
#[repr(C)]
pub struct CSyncExecResult {
    pub exit_code: c_int,
    pub stdout_text: *mut c_char,
    pub stdout_len: usize,
    pub stderr_text: *mut c_char,
    pub stderr_len: usize,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    pub error_message: *mut c_char,
}

fn alloc_bytes_with_nul(bytes: &[u8]) -> (*mut c_char, usize) {
    let len = bytes.len();
    let mut buf = Vec::with_capacity(len + 1);
    buf.extend_from_slice(bytes);
    buf.push(0);
    let boxed = buf.into_boxed_slice();
    (Box::into_raw(boxed).cast::<c_char>(), len)
}

unsafe fn free_bytes_with_nul(ptr: *mut c_char, len: usize) {
    if !ptr.is_null() {
        #[cfg(test)]
        crate::FREE_STR_CALLS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        unsafe {
            let slice_ptr = ptr::slice_from_raw_parts_mut(ptr.cast::<u8>(), len + 1);
            drop(Box::from_raw(slice_ptr));
        }
    }
}

fn alloc_error_message(msg: Option<String>) -> *mut c_char {
    match msg {
        Some(s) => {
            let sanitized = if s.as_bytes().contains(&0) {
                s.replace('\0', "\u{FFFD}")
            } else {
                s
            };
            CString::new(sanitized)
                .expect("sanitized error message contains no NUL")
                .into_raw()
        }
        None => ptr::null_mut(),
    }
}

unsafe fn free_c_str(ptr: *mut c_char) {
    if !ptr.is_null() {
        #[cfg(test)]
        crate::FREE_STR_CALLS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        unsafe {
            drop(CString::from_raw(ptr));
        }
    }
}

impl CSyncExecResult {
    pub(crate) fn from_result(res: boxlite::SyncExecResult) -> Self {
        let (stdout_text, stdout_len) = alloc_bytes_with_nul(res.stdout.as_bytes());
        let (stderr_text, stderr_len) = alloc_bytes_with_nul(res.stderr.as_bytes());
        let error_message = alloc_error_message(res.error_message);
        Self {
            exit_code: res.exit_code as c_int,
            stdout_text,
            stdout_len,
            stderr_text,
            stderr_len,
            stdout_truncated: res.stdout_truncated,
            stderr_truncated: res.stderr_truncated,
            error_message,
        }
    }
}

pub(crate) unsafe fn free_sync_exec_result(result: *mut CSyncExecResult) {
    if result.is_null() {
        return;
    }
    unsafe {
        let res = Box::from_raw(result);
        free_bytes_with_nul(res.stdout_text, res.stdout_len);
        free_bytes_with_nul(res.stderr_text, res.stderr_len);
        free_c_str(res.error_message);
    }
}

/// Free a `CSyncExecResult` allocated by `boxlite_box_exec_sync` or
/// `boxlite_simple_exec_sync`. Passing NULL is a no-op.
///
/// # Safety
///
/// `result` must be either NULL or a pointer previously returned by
/// `boxlite_box_exec_sync` / `boxlite_simple_exec_sync` that has not already
/// been freed, and whose `stdout_text`/`stdout_len`/`stderr_text`/`stderr_len`/
/// `error_message` fields have not been mutated by the caller.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_free_sync_exec_result(result: *mut CSyncExecResult) {
    unsafe { free_sync_exec_result(result) }
}

pub(super) unsafe fn parse_sync_exec_command(
    cmd: *const BoxliteCommand,
    max_output_bytes: usize,
) -> Result<(boxlite::BoxCommand, Option<usize>), BoxliteError> {
    if cmd.is_null() {
        return Err(null_pointer_error("cmd"));
    }
    let cmd_ref = unsafe { &*cmd };
    let (box_cmd, cmd_str) = unsafe { parse_boxlite_command_with_name(cmd_ref)? };
    let timeout_opt = (cmd_ref.timeout_secs != 0.0).then_some(cmd_ref.timeout_secs);
    let max_output_opt = (max_output_bytes != 0).then_some(max_output_bytes);
    boxlite::validate_sync_exec(&cmd_str, cmd_ref.tty != 0, timeout_opt, max_output_opt)?;
    Ok((box_cmd, max_output_opt))
}

/// Execute a non-interactive command synchronously to completion and deliver
/// the result via the runtime event queue (`boxlite_runtime_drain`).
///
/// `cmd->timeout_secs == 0.0` uses the default 30-second timeout (not no timeout).
/// `max_output_bytes == 0` uses the runtime default (1 MiB).
/// On success, the callback receives an owned `CSyncExecResult*` that must be
/// freed with `boxlite_free_sync_exec_result`.
///
/// # Safety
///
/// - If non-NULL, `handle` must point to a valid live `CBoxHandle`.
/// - If non-NULL, `cmd` must point to a valid `BoxliteCommand` whose non-NULL
///   string and array pointers remain valid for the duration of this call
///   (they are copied before returning and need not outlive submission).
/// - `user_data` is forwarded verbatim to `cb` on completion dispatch. After
///   this call returns `Ok`, `user_data` must remain valid until `cb` has
///   finished running, or — if the caller stops draining — until
///   `boxlite_runtime_free` has returned and all in-flight
///   `boxlite_runtime_drain` calls have exited.
/// - If non-NULL, `out_error` must point to writable `CBoxliteError` storage.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_box_exec_sync(
    handle: *mut CBoxHandle,
    cmd: *const BoxliteCommand,
    max_output_bytes: usize,
    cb: CBoxSyncExecCb,
    user_data: *mut c_void,
    out_error: *mut CBoxliteError,
) -> BoxliteErrorCode {
    unsafe {
        if handle.is_null() {
            write_error(out_error, null_pointer_error("handle"));
            return BoxliteErrorCode::InvalidArgument;
        }
        let cb = crate::unwrap_cb_or_return!(cb, out_error);
        let (box_cmd, max_output_opt) = match parse_sync_exec_command(cmd, max_output_bytes) {
            Ok(parsed) => parsed,
            Err(e) => {
                let code = error_to_code(&e);
                write_error(out_error, e);
                return code;
            }
        };

        let handle_ref = &*handle;
        if !handle_ref.liveness.is_alive() || handle_ref.queue.is_closed() {
            let err = crate::util::stopped_runtime_error("execute command");
            let code = error_to_code(&err);
            write_error(out_error, err);
            return code;
        }
        let lite = handle_ref.handle.clone();
        let queue = handle_ref.queue.clone();
        let user_data = user_data as usize;

        handle_ref.tokio_rt.spawn(async move {
            let res = match max_output_opt {
                Some(limit) => lite.exec_sync_with_limit(box_cmd, limit).await,
                None => lite.exec_sync(box_cmd).await,
            };
            let result = res.map(|r| {
                OwnedFfiPtr::new_with(
                    Box::new(CSyncExecResult::from_result(r)),
                    free_sync_exec_result,
                )
            });
            push_event(
                &queue,
                RuntimeEvent::SyncExec {
                    cb,
                    user_data,
                    result,
                },
            )
            .await;
        });

        BoxliteErrorCode::Ok
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::CStr;
    use std::sync::atomic::Ordering;

    use super::*;
    use crate::{FREE_STR_CALLS, FREE_STR_LOCK};

    #[test]
    fn from_result_preserves_interior_nul_and_terminates() {
        let _lock = FREE_STR_LOCK.lock().unwrap();
        let res = boxlite::SyncExecResult {
            exit_code: 42,
            stdout: "ab\0cd".to_string(),
            stderr: String::new(),
            stdout_truncated: true,
            stderr_truncated: false,
            error_message: Some("err\0msg".to_string()),
        };

        let c_res = CSyncExecResult::from_result(res);
        assert_eq!(c_res.exit_code, 42);
        assert_eq!(c_res.stdout_len, 5);
        assert_eq!(c_res.stderr_len, 0);
        assert!(c_res.stdout_truncated);
        assert!(!c_res.stderr_truncated);
        assert!(!c_res.stdout_text.is_null());
        assert!(!c_res.stderr_text.is_null());
        assert!(!c_res.error_message.is_null());

        unsafe {
            let stdout_slice = std::slice::from_raw_parts(c_res.stdout_text.cast::<u8>(), 6);
            assert_eq!(stdout_slice, b"ab\0cd\0");
            let stderr_slice = std::slice::from_raw_parts(c_res.stderr_text.cast::<u8>(), 1);
            assert_eq!(stderr_slice, b"\0");
            let err_cstr = CStr::from_ptr(c_res.error_message)
                .to_str()
                .expect("valid utf-8");
            assert_eq!(err_cstr, "err\u{FFFD}msg");

            let before = FREE_STR_CALLS.load(Ordering::SeqCst);
            boxlite_free_sync_exec_result(Box::into_raw(Box::new(c_res)));
            let freed = FREE_STR_CALLS.load(Ordering::SeqCst) - before;
            assert_eq!(freed, 3);
        }
    }

    #[test]
    fn owned_ffi_ptr_drop_reclaims_nested_allocations() {
        let _lock = FREE_STR_LOCK.lock().unwrap();
        let res = boxlite::SyncExecResult {
            exit_code: 0,
            stdout: "hello".to_string(),
            stderr: "warn".to_string(),
            stdout_truncated: false,
            stderr_truncated: false,
            error_message: None,
        };
        let owned = OwnedFfiPtr::new_with(
            Box::new(CSyncExecResult::from_result(res)),
            free_sync_exec_result,
        );

        let before = FREE_STR_CALLS.load(Ordering::SeqCst);
        drop(owned);
        let freed = FREE_STR_CALLS.load(Ordering::SeqCst) - before;
        assert_eq!(freed, 2);
    }

    #[test]
    fn parse_sync_exec_command_validates_inputs() {
        let empty_cmd = CString::new("").unwrap();
        let valid_cmd = CString::new("echo").unwrap();

        unsafe {
            let err = parse_sync_exec_command(ptr::null(), 0).expect_err("null cmd");
            assert!(matches!(err, BoxliteError::InvalidArgument(_)));

            let mut cmd = BoxliteCommand {
                command: ptr::null(),
                args: ptr::null(),
                argc: 0,
                env_pairs: ptr::null(),
                env_count: 0,
                workdir: ptr::null(),
                user: ptr::null(),
                timeout_secs: 0.0,
                tty: 0,
            };
            let err = parse_sync_exec_command(&cmd, 0).expect_err("null cmd->command");
            assert!(matches!(err, BoxliteError::InvalidArgument(_)));

            cmd.command = empty_cmd.as_ptr();
            let err = parse_sync_exec_command(&cmd, 0).expect_err("empty command");
            assert!(matches!(err, BoxliteError::InvalidArgument(_)));

            cmd.command = valid_cmd.as_ptr();
            cmd.tty = 1;
            let err = parse_sync_exec_command(&cmd, 0).expect_err("tty != 0");
            assert!(matches!(err, BoxliteError::InvalidArgument(_)));

            cmd.tty = 0;
            cmd.timeout_secs = 301.0;
            let err = parse_sync_exec_command(&cmd, 0).expect_err("timeout > 300");
            assert!(matches!(err, BoxliteError::InvalidArgument(_)));

            cmd.timeout_secs = 0.05;
            let err = parse_sync_exec_command(&cmd, 0).expect_err("timeout < 0.1");
            assert!(matches!(err, BoxliteError::InvalidArgument(_)));

            cmd.timeout_secs = 5.0;
            let err = parse_sync_exec_command(&cmd, 100).expect_err("max_output_bytes < 1024");
            assert!(matches!(err, BoxliteError::InvalidArgument(_)));

            let err = parse_sync_exec_command(&cmd, 11 * 1024 * 1024)
                .expect_err("max_output_bytes > 10 MiB");
            assert!(matches!(err, BoxliteError::InvalidArgument(_)));

            let (_, limit) = parse_sync_exec_command(&cmd, 0).expect("valid default limit");
            assert_eq!(limit, None);

            let (_, limit) = parse_sync_exec_command(&cmd, 4096).expect("valid explicit limit");
            assert_eq!(limit, Some(4096));
        }
    }

    extern "C" fn dummy_cb(_res: *mut CSyncExecResult, _err: *mut CBoxliteError, _ud: *mut c_void) {
    }

    #[test]
    fn box_exec_sync_rejects_null_handle_and_cb() {
        let valid_cmd = CString::new("echo").unwrap();
        let cmd = BoxliteCommand {
            command: valid_cmd.as_ptr(),
            args: ptr::null(),
            argc: 0,
            env_pairs: ptr::null(),
            env_count: 0,
            workdir: ptr::null(),
            user: ptr::null(),
            timeout_secs: 0.0,
            tty: 0,
        };
        let mut err = CBoxliteError::default();
        unsafe {
            let code = boxlite_box_exec_sync(
                ptr::null_mut(),
                &cmd,
                0,
                Some(dummy_cb),
                ptr::null_mut(),
                &mut err,
            );
            assert_eq!(code, BoxliteErrorCode::InvalidArgument);
            crate::boxlite_error_free(&mut err);

            let dummy_handle = ptr::NonNull::<CBoxHandle>::dangling().as_ptr();
            let mut err_cb = CBoxliteError::default();
            let code =
                boxlite_box_exec_sync(dummy_handle, &cmd, 0, None, ptr::null_mut(), &mut err_cb);
            assert_eq!(code, BoxliteErrorCode::InvalidArgument);
            crate::boxlite_error_free(&mut err_cb);
        }
    }

    extern "C" fn record_box_cb(
        box_handle: *mut CBoxHandle,
        error: *mut CBoxliteError,
        user_data: *mut c_void,
    ) {
        let slot = unsafe { &mut *(user_data as *mut Option<*mut CBoxHandle>) };
        if !error.is_null() && unsafe { (*error).code } == BoxliteErrorCode::Ok {
            *slot = Some(box_handle);
        } else {
            *slot = Some(ptr::null_mut());
        }
    }

    extern "C" fn noop_shutdown_cb(_error: *mut CBoxliteError, _user_data: *mut c_void) {}

    #[test]
    fn box_exec_sync_rejects_stopped_runtime() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf);
            let body = r#"{"box_id":"b1","name":"b1","status":"Running","created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-01T00:00:00Z","pid":1,"image":"alpine:3.19","cpus":1,"memory_mib":256}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes());
        });

        let url = CString::new(format!("http://127.0.0.1:{port}")).unwrap();
        let mut rest_opts: *mut crate::CBoxliteRestOptions = ptr::null_mut();
        let mut runtime: *mut crate::CBoxliteRuntime = ptr::null_mut();
        let mut err = CBoxliteError::default();

        unsafe {
            assert_eq!(
                crate::boxlite_rest_options_new(url.as_ptr(), &mut rest_opts, &mut err),
                BoxliteErrorCode::Ok
            );
            assert_eq!(
                crate::boxlite_rest_runtime_new_with_options(rest_opts, &mut runtime, &mut err),
                BoxliteErrorCode::Ok
            );
            crate::boxlite_rest_options_free(rest_opts);

            let box_id = CString::new("b1").unwrap();
            let mut box_slot: Option<*mut CBoxHandle> = None;
            assert_eq!(
                crate::box_handle::boxlite_get(
                    runtime,
                    box_id.as_ptr(),
                    Some(record_box_cb),
                    (&mut box_slot as *mut Option<*mut CBoxHandle>).cast::<c_void>(),
                    &mut err,
                ),
                BoxliteErrorCode::Ok
            );
            for _ in 0..20 {
                if box_slot.is_some() {
                    break;
                }
                let _ = crate::boxlite_runtime_drain(runtime, 500, &mut err);
            }
            let box_handle = box_slot.expect("box handle");
            assert!(!box_handle.is_null());

            let valid_cmd = CString::new("echo").unwrap();
            let cmd = BoxliteCommand {
                command: valid_cmd.as_ptr(),
                args: ptr::null(),
                argc: 0,
                env_pairs: ptr::null(),
                env_count: 0,
                workdir: ptr::null(),
                user: ptr::null(),
                timeout_secs: 0.0,
                tty: 0,
            };

            // 1. Shut down without freeing: event queue is still open, so liveness rejects submission.
            assert_eq!(
                crate::boxlite_runtime_shutdown(
                    runtime,
                    0,
                    Some(noop_shutdown_cb),
                    ptr::null_mut(),
                    &mut err,
                ),
                BoxliteErrorCode::Ok
            );
            assert!(!(*box_handle).queue.is_closed());
            let mut shutdown_exec_err = CBoxliteError::default();
            let code = boxlite_box_exec_sync(
                box_handle,
                &cmd,
                0,
                Some(dummy_cb),
                ptr::null_mut(),
                &mut shutdown_exec_err,
            );
            assert_eq!(code, BoxliteErrorCode::Stopped);
            crate::boxlite_error_free(&mut shutdown_exec_err);

            // 2. Freeing the runtime closes the queue too; submission still returns Stopped.
            crate::boxlite_runtime_free(runtime);
            assert!((*box_handle).queue.is_closed());

            let mut free_exec_err = CBoxliteError::default();
            let code = boxlite_box_exec_sync(
                box_handle,
                &cmd,
                0,
                Some(dummy_cb),
                ptr::null_mut(),
                &mut free_exec_err,
            );
            assert_eq!(code, BoxliteErrorCode::Stopped);
            crate::boxlite_error_free(&mut free_exec_err);
            crate::boxlite_box_free(box_handle);
        }
        server.join().expect("server thread");
    }
}
