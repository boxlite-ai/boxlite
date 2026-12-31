//! Runner-private runtime logs bridge over `LiteBox::configure_runtime_logs`.
//!
//! Consumes `RuntimeLogs` directly on Tokio, runs pre-assembly byte rate
//! limiting, line assembly, and truncation in Rust, and exposes a low-frequency
//! batched pull reader excluded from public `boxlite.h`.

pub mod processor;

use std::ffi::{CStr, CString, c_char, c_void};
use std::sync::Arc;
use std::time::Instant;

use boxlite::litebox::logs::RuntimeLogs;
use tokio::sync::{Mutex as TokioMutex, mpsc};
use tokio::task::AbortHandle;

use crate::CBoxHandle;
use crate::error::{BoxliteErrorCode, FFIError, null_pointer_error, write_error};
use crate::event_queue::{
    CBoxRunnerLogsBatchCb, CBoxRunnerLogsConfigureCb, OwnedFfiPtr, RuntimeEvent, push_event,
};
use processor::{LogProcessor, RunnerLogBatch, RunnerLogConfig, now_unix_ns};

/// Bounded batch channel between the Rust consumer task and Go pull loop.
const BATCH_CHANNEL_CAPACITY: usize = 8;
/// Yield periodically during bursts to preserve host CPU scheduling fairness.
const FRAMES_PER_YIELD: usize = 32;

/// Opaque runner-private handle owning the Rust consumer task and bounded batch receiver.
pub struct RunnerRuntimeLogsReader {
    rx: Arc<TokioMutex<mpsc::Receiver<RunnerLogBatch>>>,
    consumer_abort: AbortHandle,
    pending_next: Option<AbortHandle>,
}

impl std::fmt::Debug for RunnerRuntimeLogsReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunnerRuntimeLogsReader")
            .field("has_pending_next", &self.pending_next.is_some())
            .finish()
    }
}

impl Drop for RunnerRuntimeLogsReader {
    fn drop(&mut self) {
        if let Some(pending) = self.pending_next.take() {
            pending.abort();
        }
        self.consumer_abort.abort();
    }
}

fn spawn_consumer(
    tokio_rt: &tokio::runtime::Runtime,
    mut logs: RuntimeLogs,
    cfg: RunnerLogConfig,
) -> RunnerRuntimeLogsReader {
    let (tx, rx) = mpsc::channel(BATCH_CHANNEL_CAPACITY);
    let consumer = tokio_rt.spawn(async move {
        let mut processor = LogProcessor::new(cfg, Instant::now());
        let mut ticker = tokio::time::interval(processor.batch_flush_interval());
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut since_yield = 0usize;

        loop {
            tokio::select! {
                biased;
                item = logs.recv() => {
                    let now = Instant::now();
                    let now_ns = now_unix_ns();
                    match item {
                        Some(ev) => {
                            processor.handle_item(ev, now, now_ns);
                            while processor.should_flush_batch(now) {
                                let Some(batch) = processor.take_batch() else {
                                    break;
                                };
                                if tx.send(batch).await.is_err() {
                                    return;
                                }
                            }
                            since_yield += 1;
                            if since_yield >= FRAMES_PER_YIELD {
                                since_yield = 0;
                                tokio::task::yield_now().await;
                            }
                        }
                        None => {
                            processor.finish(now, now_ns);
                            while let Some(batch) = processor.take_batch() {
                                if tx.send(batch).await.is_err() {
                                    return;
                                }
                            }
                            return;
                        }
                    }
                }
                _ = ticker.tick() => {
                    let now = Instant::now();
                    while processor.should_flush_batch(now) {
                        let Some(batch) = processor.take_batch() else {
                            break;
                        };
                        if tx.send(batch).await.is_err() {
                            return;
                        }
                    }
                }
            }
        }
    });

    RunnerRuntimeLogsReader {
        rx: Arc::new(TokioMutex::new(rx)),
        consumer_abort: consumer.abort_handle(),
        pending_next: None,
    }
}

/// Arm runtime log collection before boot and return a private batched reader.
///
/// If `enabled` is false, clears any pending subscription and delivers a null
/// reader with no error.
///
/// # Safety
/// `handle`, `config_json`, and `cb` must be valid for the call; callback owns
/// any non-null `*mut RunnerRuntimeLogsReader` and frees it with
/// `boxlite_internal_runner_logs_free`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_internal_runner_logs_configure(
    handle: *mut CBoxHandle,
    config_json: *const c_char,
    cb: CBoxRunnerLogsConfigureCb,
    user_data: *mut c_void,
    out_error: *mut FFIError,
) -> BoxliteErrorCode {
    let cb = crate::unwrap_cb_or_return!(cb, out_error);
    let Some(handle) = (unsafe { handle.as_ref() }) else {
        unsafe { write_error(out_error, null_pointer_error("handle")) };
        return BoxliteErrorCode::InvalidArgument;
    };
    let cfg: RunnerLogConfig = if config_json.is_null() {
        RunnerLogConfig::default()
    } else {
        let raw = match unsafe { CStr::from_ptr(config_json) }.to_str() {
            Ok(s) => s,
            Err(_) => {
                unsafe {
                    write_error(
                        out_error,
                        boxlite::BoxliteError::InvalidArgument("invalid UTF-8 log config".into()),
                    )
                };
                return BoxliteErrorCode::InvalidArgument;
            }
        };
        match serde_json::from_str(raw) {
            Ok(cfg) => cfg,
            Err(err) => {
                unsafe {
                    write_error(
                        out_error,
                        boxlite::BoxliteError::InvalidArgument(format!(
                            "invalid log config JSON: {err}"
                        )),
                    )
                };
                return BoxliteErrorCode::InvalidArgument;
            }
        }
    };

    let lite = handle.handle.clone();
    let tokio_rt = handle.tokio_rt.clone();
    let queue = handle.queue.clone();
    let ud = user_data as usize;

    handle.tokio_rt.spawn(async move {
        let result = lite.configure_runtime_logs(cfg.enabled).await.map(|opt| {
            opt.map(|logs| OwnedFfiPtr::new(Box::new(spawn_consumer(&tokio_rt, logs, cfg))))
        });
        push_event(
            &queue,
            RuntimeEvent::RunnerLogsConfigure {
                cb,
                user_data: ud,
                result,
            },
        )
        .await;
    });
    BoxliteErrorCode::Ok
}

/// Pull the next processed batch as JSON. Delivers null JSON with null error on clean EOF.
///
/// # Safety
/// `handle` and `reader` must be live; caller serializes calls and frees non-null JSON
/// strings with `boxlite_free_string`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_internal_runner_logs_next_batch(
    handle: *mut CBoxHandle,
    reader: *mut RunnerRuntimeLogsReader,
    cb: CBoxRunnerLogsBatchCb,
    user_data: *mut c_void,
    out_error: *mut FFIError,
) -> BoxliteErrorCode {
    let cb = crate::unwrap_cb_or_return!(cb, out_error);
    let (Some(handle), Some(reader)) = (unsafe { handle.as_ref() }, unsafe { reader.as_mut() })
    else {
        unsafe { write_error(out_error, null_pointer_error("runtime logs reader")) };
        return BoxliteErrorCode::InvalidArgument;
    };

    let rx = reader.rx.clone();
    let queue = handle.queue.clone();
    let ud = user_data as usize;
    let next_handle = handle
        .tokio_rt
        .spawn(async move {
            let batch_opt = rx.lock().await.recv().await;
            let result = match batch_opt {
                None => Ok(None),
                Some(batch) => serde_json::to_string(&batch)
                    .map_err(|_| {
                        boxlite::BoxliteError::Internal("log batch serialization failed".into())
                    })
                    .and_then(|json| {
                        CString::new(json).map(Some).map_err(|_| {
                            boxlite::BoxliteError::Internal(
                                "log batch contains interior NUL".into(),
                            )
                        })
                    }),
            };
            push_event(
                &queue,
                RuntimeEvent::RunnerLogsBatch {
                    cb,
                    user_data: ud,
                    result,
                },
            )
            .await;
        })
        .abort_handle();
    if let Some(prev) = reader.pending_next.replace(next_handle) {
        prev.abort();
    }
    BoxliteErrorCode::Ok
}

/// Abort the Rust consumer and pending read, dropping `RuntimeLogs` immediately.
///
/// # Safety
/// `reader` must be null or uniquely owned and freed at most once.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_internal_runner_logs_free(reader: *mut RunnerRuntimeLogsReader) {
    if !reader.is_null() {
        drop(unsafe { Box::from_raw(reader) });
    }
}
