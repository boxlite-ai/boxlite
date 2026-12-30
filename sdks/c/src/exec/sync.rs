//! Owned result of a command run with `CExecOptions.sync` set.

use std::ffi::CString;
use std::os::raw::{c_char, c_int};
use std::ptr;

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

/// Free a `CSyncExecResult` delivered by `boxlite_execution_on_result`. Passing
/// NULL is a no-op.
///
/// # Safety
///
/// `result` must be either NULL or a pointer previously delivered by
/// `boxlite_execution_on_result` that has not already been freed, and whose `stdout_text`/`stdout_len`/`stderr_text`/`stderr_len`/
/// `error_message` fields have not been mutated by the caller.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_free_sync_exec_result(result: *mut CSyncExecResult) {
    unsafe { free_sync_exec_result(result) }
}

#[cfg(test)]
mod tests {
    use std::ffi::CStr;
    use std::sync::atomic::Ordering;

    use super::*;
    use crate::event_queue::OwnedFfiPtr;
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
}
