//! Metrics types and operations for the BoxLite C SDK (async + callback).

use std::ffi::CString;
use std::os::raw::{c_int, c_void};

use crate::box_handle::BoxHandle;
use crate::error::{BoxliteErrorCode, FFIError, null_pointer_error, write_error};
use crate::event_queue::{
    CBoxMetricsCb, CBoxNetworkThrottleMetricsCb, CRuntimeMetricsCb, RuntimeEvent, push_event,
};
use crate::runtime::RuntimeHandle;
use crate::{CBoxHandle, CBoxliteError, CBoxliteRuntime};

#[repr(C)]
#[derive(Clone, Copy)]
pub struct CBoxMetrics {
    pub cpu_percent: f64,
    pub memory_bytes: i64,
    pub commands_executed: c_int,
    pub exec_errors: c_int,
    pub bytes_sent: i64,
    pub bytes_received: i64,
    pub create_duration_ms: i64,
    pub boot_duration_ms: i64,
    pub network_bytes_sent: i64,
    pub network_bytes_received: i64,
    pub network_tcp_connections: c_int,
    pub network_tcp_errors: c_int,
    pub memory_total_bytes: i64,
    pub disk_used_bytes: i64,
    pub disk_total_bytes: i64,
}

/// Unavailable readings are reported as zero.
impl From<&boxlite::metrics::BoxMetrics> for CBoxMetrics {
    fn from(m: &boxlite::metrics::BoxMetrics) -> Self {
        Self {
            cpu_percent: m.cpu_percent.unwrap_or(0.0) as f64,
            memory_bytes: m.memory_bytes.unwrap_or(0) as i64,
            commands_executed: m.commands_executed_total as c_int,
            exec_errors: m.exec_errors_total as c_int,
            bytes_sent: m.bytes_sent_total as i64,
            bytes_received: m.bytes_received_total as i64,
            create_duration_ms: m.total_create_duration_ms.unwrap_or(0) as i64,
            boot_duration_ms: m.guest_boot_duration_ms.unwrap_or(0) as i64,
            network_bytes_sent: m.network_bytes_sent.unwrap_or(0) as i64,
            network_bytes_received: m.network_bytes_received.unwrap_or(0) as i64,
            network_tcp_connections: m.network_tcp_connections.unwrap_or(0) as c_int,
            network_tcp_errors: m.network_tcp_errors.unwrap_or(0) as c_int,
            memory_total_bytes: m.memory_total_bytes.unwrap_or(0) as i64,
            disk_used_bytes: m.disk_used_bytes.unwrap_or(0) as i64,
            disk_total_bytes: m.disk_total_bytes.unwrap_or(0) as i64,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct CRuntimeMetrics {
    pub boxes_created_total: c_int,
    pub boxes_failed_total: c_int,
    pub num_running_boxes: c_int,
    pub total_commands_executed: c_int,
    pub total_exec_errors: c_int,
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_box_metrics(
    handle: *mut CBoxHandle,
    cb: CBoxMetricsCb,
    user_data: *mut c_void,
    out_error: *mut CBoxliteError,
) -> BoxliteErrorCode {
    box_metrics(handle, cb, user_data, out_error)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_runtime_metrics(
    runtime: *mut CBoxliteRuntime,
    cb: CRuntimeMetricsCb,
    user_data: *mut c_void,
    out_error: *mut CBoxliteError,
) -> BoxliteErrorCode {
    runtime_metrics(runtime, cb, user_data, out_error)
}

/// Read internal per-box network shaper throttle metrics as JSON for Runner.
///
/// Excluded from `boxlite.h` via `cbindgen.toml`; not part of the public C SDK.
/// The callback owns the returned JSON string and must free it with
/// `boxlite_free_string`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_internal_runner_box_network_throttle_metrics(
    handle: *mut CBoxHandle,
    cb: CBoxNetworkThrottleMetricsCb,
    user_data: *mut c_void,
    out_error: *mut CBoxliteError,
) -> BoxliteErrorCode {
    if handle.is_null() {
        write_error(out_error, null_pointer_error("handle"));
        return BoxliteErrorCode::InvalidArgument;
    }
    let cb = crate::unwrap_cb_or_return!(cb, out_error);

    let handle_ref = &*handle;
    let lite = handle_ref.handle.clone();
    let queue = handle_ref.queue.clone();
    let user_data_addr = user_data as usize;

    handle_ref.tokio_rt.spawn(async move {
        let result = lite
            .runner_network_throttle_metrics()
            .await
            .and_then(|metrics| {
                let json = serde_json::to_string(&metrics).map_err(|_| {
                    boxlite::BoxliteError::Internal(
                        "network throttle metrics serialization failed".into(),
                    )
                })?;
                CString::new(json).map_err(|_| {
                    boxlite::BoxliteError::Internal(
                        "network throttle metrics serialization failed".into(),
                    )
                })
            });
        push_event(
            &queue,
            RuntimeEvent::NetworkThrottleMetrics {
                cb,
                user_data: user_data_addr,
                result,
            },
        )
        .await;
    });

    BoxliteErrorCode::Ok
}

unsafe fn box_metrics(
    handle: *mut BoxHandle,
    cb: CBoxMetricsCb,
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

        handle_ref.tokio_rt.spawn(async move {
            let result = lite.metrics().await.map(|m| CBoxMetrics::from(&m));
            push_event(
                &queue,
                RuntimeEvent::Metrics {
                    cb,
                    user_data: user_data_addr,
                    result,
                },
            )
            .await;
        });

        BoxliteErrorCode::Ok
    }
}

unsafe fn runtime_metrics(
    runtime: *mut RuntimeHandle,
    cb: CRuntimeMetricsCb,
    user_data: *mut c_void,
    out_error: *mut FFIError,
) -> BoxliteErrorCode {
    unsafe {
        if runtime.is_null() {
            write_error(out_error, null_pointer_error("runtime"));
            return BoxliteErrorCode::InvalidArgument;
        }
        let cb = crate::unwrap_cb_or_return!(cb, out_error);

        let runtime_ref = &*runtime;
        let runtime_clone = runtime_ref.runtime.clone();
        let queue = runtime_ref.queue.clone();
        let user_data_addr = user_data as usize;

        runtime_ref.tokio_rt.spawn(async move {
            let result = runtime_clone.metrics().await.map(|m| CRuntimeMetrics {
                boxes_created_total: m.boxes_created_total() as c_int,
                boxes_failed_total: m.boxes_failed_total() as c_int,
                num_running_boxes: m.num_running_boxes() as c_int,
                total_commands_executed: m.total_commands_executed() as c_int,
                total_exec_errors: m.total_exec_errors() as c_int,
            });
            push_event(
                &queue,
                RuntimeEvent::RtMetrics {
                    cb,
                    user_data: user_data_addr,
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
    use super::*;
    use boxlite::metrics::BoxMetrics;

    fn sample(guest: Option<u64>) -> BoxMetrics {
        BoxMetrics {
            commands_executed_total: 4,
            exec_errors_total: 1,
            bytes_sent_total: 10,
            bytes_received_total: 20,
            total_create_duration_ms: None,
            guest_boot_duration_ms: None,
            cpu_percent: None,
            memory_bytes: guest,
            memory_total_bytes: guest.map(|v| v * 2),
            disk_used_bytes: guest.map(|v| v * 3),
            disk_total_bytes: guest.map(|v| v * 4),
            network_bytes_sent: None,
            network_bytes_received: None,
            network_tcp_connections: None,
            network_tcp_errors: None,
            stage_filesystem_setup_ms: None,
            stage_image_prepare_ms: None,
            stage_guest_rootfs_ms: None,
            stage_box_config_ms: None,
            stage_box_spawn_ms: None,
            stage_container_init_ms: None,
        }
    }

    #[test]
    fn metrics_copies_guest_capacity_and_zeroes_missing_values() {
        let populated = CBoxMetrics::from(&sample(Some(100)));
        assert_eq!(populated.memory_bytes, 100);
        assert_eq!(populated.memory_total_bytes, 200);
        assert_eq!(populated.disk_used_bytes, 300);
        assert_eq!(populated.disk_total_bytes, 400);
        assert_eq!(populated.commands_executed, 4);

        let missing = CBoxMetrics::from(&sample(None));
        assert_eq!(missing.memory_total_bytes, 0);
        assert_eq!(missing.disk_used_bytes, 0);
        assert_eq!(missing.disk_total_bytes, 0);
        assert_eq!(missing.cpu_percent, 0.0);
    }

    #[test]
    fn boxlite_box_metrics_rejects_null_handle() {
        let mut err = CBoxliteError::default();
        let code = unsafe {
            boxlite_box_metrics(std::ptr::null_mut(), None, std::ptr::null_mut(), &mut err)
        };
        assert_eq!(code, BoxliteErrorCode::InvalidArgument);
    }

    #[test]
    fn runner_network_throttle_metrics_rejects_null_handle_and_preserves_zero_vs_null_json() {
        let mut err = CBoxliteError::default();
        let code = unsafe {
            boxlite_internal_runner_box_network_throttle_metrics(
                std::ptr::null_mut(),
                None,
                std::ptr::null_mut(),
                &mut err,
            )
        };
        assert_eq!(code, BoxliteErrorCode::InvalidArgument);

        let absent = serde_json::to_value(boxlite::metrics::NetworkThrottleMetrics::default())
            .expect("serialize absent throttle metrics");
        assert_eq!(
            absent["network_tx_throttled_events"],
            serde_json::Value::Null
        );
        assert_eq!(
            absent["network_rx_delivered_bytes"],
            serde_json::Value::Null
        );
        assert_eq!(
            absent["network_active_tcp_connections"],
            serde_json::Value::Null
        );
        assert_eq!(absent["network_conn_rejected_cps"], serde_json::Value::Null);

        let zero = serde_json::to_value(boxlite::metrics::NetworkThrottleMetrics {
            network_tx_throttled_events: Some(0),
            network_tx_throttled_ms: Some(0),
            network_rx_throttled_events: Some(0),
            network_rx_throttled_ms: Some(0),
            network_rx_dropped_frames: Some(0),
            network_rx_dropped_bytes: Some(0),
            network_rx_delivered_bytes: Some(0),
            network_active_tcp_connections: Some(0),
            network_active_udp_flows: Some(0),
            network_conn_rejected_active: Some(0),
            network_conn_rejected_cps: Some(0),
        })
        .expect("serialize zero throttle metrics");
        assert_eq!(zero["network_tx_throttled_events"], serde_json::json!(0));
        assert_eq!(zero["network_rx_delivered_bytes"], serde_json::json!(0));
        assert_eq!(zero["network_active_tcp_connections"], serde_json::json!(0));
        assert_eq!(zero["network_active_udp_flows"], serde_json::json!(0));
        assert_eq!(zero["network_conn_rejected_active"], serde_json::json!(0));
        assert_eq!(zero["network_conn_rejected_cps"], serde_json::json!(0));
    }
}
