//! Metrics types and operations for the BoxLite C SDK (async + callback).

use std::os::raw::{c_int, c_void};

use crate::box_handle::BoxHandle;
use crate::error::{BoxliteErrorCode, FFIError, null_pointer_error, write_error};
use crate::event_queue::{
    CBoxMetricsCb, CBoxMetricsV2Cb, CRuntimeMetricsCb, RuntimeEvent, push_event,
};
use crate::runtime::RuntimeHandle;
use crate::{CBoxHandle, CBoxliteError, CBoxliteRuntime};

pub const CBOX_METRICS_VALID_CPU_PERCENT: u64 = 1u64 << 0;
pub const CBOX_METRICS_VALID_MEMORY_BYTES: u64 = 1u64 << 1;
pub const CBOX_METRICS_VALID_MEMORY_TOTAL_BYTES: u64 = 1u64 << 2;
pub const CBOX_METRICS_VALID_DISK_USED_BYTES: u64 = 1u64 << 3;
pub const CBOX_METRICS_VALID_DISK_TOTAL_BYTES: u64 = 1u64 << 4;
pub const CBOX_METRICS_VALID_CREATE_DURATION_MS: u64 = 1u64 << 5;
pub const CBOX_METRICS_VALID_BOOT_DURATION_MS: u64 = 1u64 << 6;
pub const CBOX_METRICS_VALID_NETWORK_BYTES_SENT: u64 = 1u64 << 7;
pub const CBOX_METRICS_VALID_NETWORK_BYTES_RECEIVED: u64 = 1u64 << 8;
pub const CBOX_METRICS_VALID_NETWORK_TCP_CONNECTIONS: u64 = 1u64 << 9;
pub const CBOX_METRICS_VALID_NETWORK_TCP_ERRORS: u64 = 1u64 << 10;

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
}

/// Versioned per-box metrics struct that distinguishes missing (`N/A`) values
/// from real zero readings via `valid_mask` (`CBOX_METRICS_VALID_*` bits).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CBoxMetricsV2 {
    pub valid_mask: u64,
    pub cpu_percent: f64,
    pub memory_bytes: u64,
    pub memory_total_bytes: u64,
    pub disk_used_bytes: u64,
    pub disk_total_bytes: u64,
    pub commands_executed: u64,
    pub exec_errors: u64,
    pub bytes_sent: u64,
    pub bytes_received: u64,
    pub create_duration_ms: u64,
    pub boot_duration_ms: u64,
    pub network_bytes_sent: u64,
    pub network_bytes_received: u64,
    pub network_tcp_connections: u64,
    pub network_tcp_errors: u64,
}

impl From<&boxlite::metrics::BoxMetrics> for CBoxMetricsV2 {
    fn from(m: &boxlite::metrics::BoxMetrics) -> Self {
        let mut valid_mask = 0u64;
        let cpu_percent = match m.cpu_percent {
            Some(v) => {
                valid_mask |= CBOX_METRICS_VALID_CPU_PERCENT;
                v as f64
            }
            None => 0.0,
        };
        let memory_bytes = match m.memory_bytes {
            Some(v) => {
                valid_mask |= CBOX_METRICS_VALID_MEMORY_BYTES;
                v
            }
            None => 0,
        };
        let memory_total_bytes = match m.memory_total_bytes {
            Some(v) => {
                valid_mask |= CBOX_METRICS_VALID_MEMORY_TOTAL_BYTES;
                v
            }
            None => 0,
        };
        let disk_used_bytes = match m.disk_used_bytes {
            Some(v) => {
                valid_mask |= CBOX_METRICS_VALID_DISK_USED_BYTES;
                v
            }
            None => 0,
        };
        let disk_total_bytes = match m.disk_total_bytes {
            Some(v) => {
                valid_mask |= CBOX_METRICS_VALID_DISK_TOTAL_BYTES;
                v
            }
            None => 0,
        };
        let create_duration_ms = match m.total_create_duration_ms {
            Some(v) => {
                valid_mask |= CBOX_METRICS_VALID_CREATE_DURATION_MS;
                v as u64
            }
            None => 0,
        };
        let boot_duration_ms = match m.guest_boot_duration_ms {
            Some(v) => {
                valid_mask |= CBOX_METRICS_VALID_BOOT_DURATION_MS;
                v as u64
            }
            None => 0,
        };
        let network_bytes_sent = match m.network_bytes_sent {
            Some(v) => {
                valid_mask |= CBOX_METRICS_VALID_NETWORK_BYTES_SENT;
                v
            }
            None => 0,
        };
        let network_bytes_received = match m.network_bytes_received {
            Some(v) => {
                valid_mask |= CBOX_METRICS_VALID_NETWORK_BYTES_RECEIVED;
                v
            }
            None => 0,
        };
        let network_tcp_connections = match m.network_tcp_connections {
            Some(v) => {
                valid_mask |= CBOX_METRICS_VALID_NETWORK_TCP_CONNECTIONS;
                v
            }
            None => 0,
        };
        let network_tcp_errors = match m.network_tcp_errors {
            Some(v) => {
                valid_mask |= CBOX_METRICS_VALID_NETWORK_TCP_ERRORS;
                v
            }
            None => 0,
        };

        Self {
            valid_mask,
            cpu_percent,
            memory_bytes,
            memory_total_bytes,
            disk_used_bytes,
            disk_total_bytes,
            commands_executed: m.commands_executed_total,
            exec_errors: m.exec_errors_total,
            bytes_sent: m.bytes_sent_total,
            bytes_received: m.bytes_received_total,
            create_duration_ms,
            boot_duration_ms,
            network_bytes_sent,
            network_bytes_received,
            network_tcp_connections,
            network_tcp_errors,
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
pub unsafe extern "C" fn boxlite_box_metrics_v2(
    handle: *mut CBoxHandle,
    cb: CBoxMetricsV2Cb,
    user_data: *mut c_void,
    out_error: *mut CBoxliteError,
) -> BoxliteErrorCode {
    box_metrics_v2(handle, cb, user_data, out_error)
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
            let result = lite.metrics().await.map(|m| CBoxMetrics {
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
            });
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

unsafe fn box_metrics_v2(
    handle: *mut BoxHandle,
    cb: CBoxMetricsV2Cb,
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
            let result = lite.metrics().await.map(|m| CBoxMetricsV2::from(&m));
            push_event(
                &queue,
                RuntimeEvent::MetricsV2 {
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

    fn sample_metrics(
        cpu_percent: Option<f32>,
        memory_bytes: Option<u64>,
        disk: Option<(u64, u64)>,
        net: Option<(u64, u64, u64, u64)>,
    ) -> BoxMetrics {
        BoxMetrics {
            commands_executed_total: 4,
            exec_errors_total: 1,
            bytes_sent_total: 10,
            bytes_received_total: 20,
            total_create_duration_ms: Some(0),
            guest_boot_duration_ms: None,
            cpu_percent,
            memory_bytes,
            memory_total_bytes: memory_bytes.map(|v| v.saturating_mul(2)),
            disk_used_bytes: disk.map(|d| d.0),
            disk_total_bytes: disk.map(|d| d.1),
            network_bytes_sent: net.map(|n| n.0),
            network_bytes_received: net.map(|n| n.1),
            network_tcp_connections: net.map(|n| n.2),
            network_tcp_errors: net.map(|n| n.3),
            stage_filesystem_setup_ms: None,
            stage_image_prepare_ms: None,
            stage_guest_rootfs_ms: None,
            stage_box_config_ms: None,
            stage_box_spawn_ms: None,
            stage_container_init_ms: None,
        }
    }

    #[test]
    fn metrics_v2_distinguishes_missing_zero_and_positive_values() {
        let missing = CBoxMetricsV2::from(&sample_metrics(None, None, None, None));
        assert_eq!(missing.valid_mask, CBOX_METRICS_VALID_CREATE_DURATION_MS);
        assert_eq!(missing.commands_executed, 4);
        assert_eq!(missing.exec_errors, 1);

        let zeros = CBoxMetricsV2::from(&sample_metrics(
            Some(0.0),
            Some(0),
            Some((0, 0)),
            Some((0, 0, 0, 0)),
        ));
        let expected_mask = CBOX_METRICS_VALID_CPU_PERCENT
            | CBOX_METRICS_VALID_MEMORY_BYTES
            | CBOX_METRICS_VALID_MEMORY_TOTAL_BYTES
            | CBOX_METRICS_VALID_DISK_USED_BYTES
            | CBOX_METRICS_VALID_DISK_TOTAL_BYTES
            | CBOX_METRICS_VALID_CREATE_DURATION_MS
            | CBOX_METRICS_VALID_NETWORK_BYTES_SENT
            | CBOX_METRICS_VALID_NETWORK_BYTES_RECEIVED
            | CBOX_METRICS_VALID_NETWORK_TCP_CONNECTIONS
            | CBOX_METRICS_VALID_NETWORK_TCP_ERRORS;
        assert_eq!(zeros.valid_mask, expected_mask);
        assert_eq!(zeros.cpu_percent, 0.0);
        assert_eq!(zeros.memory_bytes, 0);
        assert_eq!(zeros.memory_total_bytes, 0);
        assert_eq!(zeros.disk_used_bytes, 0);
        assert_eq!(zeros.network_bytes_sent, 0);
        assert_eq!(zeros.network_tcp_errors, 0);

        let populated = CBoxMetricsV2::from(&sample_metrics(
            Some(42.5),
            Some(1024),
            Some((100, 1000)),
            Some((11, 22, 3, 4)),
        ));
        assert_eq!(populated.valid_mask, expected_mask);
        assert!((populated.cpu_percent - 42.5).abs() < 1e-6);
        assert_eq!(populated.memory_bytes, 1024);
        assert_eq!(populated.memory_total_bytes, 2048);
        assert_eq!(populated.disk_used_bytes, 100);
        assert_eq!(populated.disk_total_bytes, 1000);
        assert_eq!(populated.network_bytes_sent, 11);
        assert_eq!(populated.network_bytes_received, 22);
        assert_eq!(populated.network_tcp_connections, 3);
        assert_eq!(populated.network_tcp_errors, 4);
    }

    #[test]
    fn boxlite_box_metrics_v2_rejects_null_handle() {
        let mut err = CBoxliteError::default();
        let code = unsafe {
            boxlite_box_metrics_v2(std::ptr::null_mut(), None, std::ptr::null_mut(), &mut err)
        };
        assert_eq!(code, BoxliteErrorCode::InvalidArgument);
    }
}
