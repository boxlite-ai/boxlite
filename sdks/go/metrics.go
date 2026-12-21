package boxlite

/*
#include "bridge.h"
*/
import "C"
import (
	"context"
	"runtime/cgo"
)

// RuntimeMetrics holds aggregate runtime metrics.
type RuntimeMetrics struct {
	BoxesCreatedTotal     int
	BoxesFailedTotal      int
	RunningBoxes          int
	TotalCommandsExecuted int
	TotalExecErrors       int
}

// BoxMetrics holds per-box metrics.
//
// Existing value fields are preserved for source compatibility. Optional
// metrics carry matching `*Valid` flags (and pointer helpers) so callers can
// distinguish missing (`N/A`) metrics from genuine zero readings.
type BoxMetrics struct {
	CPUPercent           float64
	MemoryBytes          int64
	CommandsExecuted     int
	ExecErrors           int
	BytesSent            int64
	BytesReceived        int64
	CreateDurationMs     int64
	BootDurationMs       int64
	NetworkBytesSent     int64
	NetworkBytesReceived int64
	NetworkTCPConns      int
	NetworkTCPErrors     int

	// Validity flags for optional metrics above.
	CPUPercentValid           bool
	MemoryBytesValid          bool
	CreateDurationMsValid     bool
	BootDurationMsValid       bool
	NetworkBytesSentValid     bool
	NetworkBytesReceivedValid bool
	NetworkTCPConnsValid      bool
	NetworkTCPErrorsValid     bool

	// Guest total memory in bytes (MemTotal from /proc/meminfo; nil when unavailable).
	MemoryTotalBytes *uint64

	// Container root disk metrics (Disk rootfs strategy only; nil when unavailable).
	DiskUsedBytes  *uint64
	DiskTotalBytes *uint64
}

// CPUPercentPtr returns a pointer to CPUPercent when present, or nil when unavailable.
func (m *BoxMetrics) CPUPercentPtr() *float64 {
	if m == nil || !m.CPUPercentValid {
		return nil
	}
	v := m.CPUPercent
	return &v
}

// MemoryBytesPtr returns a pointer to MemoryBytes when present, or nil when unavailable.
func (m *BoxMetrics) MemoryBytesPtr() *uint64 {
	if m == nil || !m.MemoryBytesValid {
		return nil
	}
	v := uint64(m.MemoryBytes)
	return &v
}

// CreateDurationMsPtr returns a pointer to CreateDurationMs when present, or nil when unavailable.
func (m *BoxMetrics) CreateDurationMsPtr() *uint64 {
	if m == nil || !m.CreateDurationMsValid {
		return nil
	}
	v := uint64(m.CreateDurationMs)
	return &v
}

// BootDurationMsPtr returns a pointer to BootDurationMs when present, or nil when unavailable.
func (m *BoxMetrics) BootDurationMsPtr() *uint64 {
	if m == nil || !m.BootDurationMsValid {
		return nil
	}
	v := uint64(m.BootDurationMs)
	return &v
}

// NetworkBytesSentPtr returns a pointer to NetworkBytesSent (host -> guest; Box RX) when present.
func (m *BoxMetrics) NetworkBytesSentPtr() *uint64 {
	if m == nil || !m.NetworkBytesSentValid {
		return nil
	}
	v := uint64(m.NetworkBytesSent)
	return &v
}

// NetworkBytesReceivedPtr returns a pointer to NetworkBytesReceived (guest -> host; Box TX) when present.
func (m *BoxMetrics) NetworkBytesReceivedPtr() *uint64 {
	if m == nil || !m.NetworkBytesReceivedValid {
		return nil
	}
	v := uint64(m.NetworkBytesReceived)
	return &v
}

// NetworkTCPConnsPtr returns a pointer to NetworkTCPConns when present, or nil when unavailable.
func (m *BoxMetrics) NetworkTCPConnsPtr() *uint64 {
	if m == nil || !m.NetworkTCPConnsValid {
		return nil
	}
	v := uint64(m.NetworkTCPConns)
	return &v
}

// NetworkTCPErrorsPtr returns a pointer to NetworkTCPErrors when present, or nil when unavailable.
func (m *BoxMetrics) NetworkTCPErrorsPtr() *uint64 {
	if m == nil || !m.NetworkTCPErrorsValid {
		return nil
	}
	v := uint64(m.NetworkTCPErrors)
	return &v
}

// Metrics returns aggregate runtime metrics.
func (r *Runtime) Metrics(ctx context.Context) (*RuntimeMetrics, error) {
	r.ensureDrainRunning()

	ch := make(chan runtimeMetricsResult, 1)
	h := registerHandleForDispatch(cgo.NewHandle(ch))

	var cerr C.CBoxliteError
	code := C.boxlite_runtime_metrics(r.handle, C.cbRuntimeMetrics(), handleToPtr(h), &cerr)
	if code != C.Ok {
		deleteHandleForDispatch(h)
		return nil, freeError(&cerr)
	}

	select {
	case res := <-ch:
		if res.err != nil {
			return nil, res.err
		}
		return res.value, nil
	case <-ctx.Done():
		drainAndDelete(ch, h, r.closing)
		return nil, ctx.Err()
	case <-r.closing:
		drainAndDelete(ch, h, r.closing)
		return nil, ErrRuntimeClosed
	}
}

// Metrics returns real-time metrics for this box.
func (b *Box) Metrics(ctx context.Context) (*BoxMetrics, error) {
	handle, unlock, err := b.acquire()
	if err != nil {
		return nil, err
	}

	b.runtime.ensureDrainRunning()

	ch := make(chan boxMetricsResult, 1)
	h := registerHandleForDispatch(cgo.NewHandle(ch))

	var cerr C.CBoxliteError
	code := C.boxlite_box_metrics_v2(handle, C.cbBoxMetricsV2(), handleToPtr(h), &cerr)
	unlock()
	if code != C.Ok {
		deleteHandleForDispatch(h)
		return nil, freeError(&cerr)
	}

	select {
	case res := <-ch:
		if res.err != nil {
			return nil, res.err
		}
		return res.value, nil
	case <-ctx.Done():
		drainAndDelete(ch, h, b.runtime.closing)
		return nil, ctx.Err()
	case <-b.runtime.closing:
		drainAndDelete(ch, h, b.runtime.closing)
		return nil, ErrRuntimeClosed
	}
}

// cBoxMetricsToGo converts the legacy C struct to its Go counterpart.
func cBoxMetricsToGo(cm *C.CBoxMetrics) BoxMetrics {
	return BoxMetrics{
		CPUPercent:           float64(cm.cpu_percent),
		MemoryBytes:          int64(cm.memory_bytes),
		CommandsExecuted:     int(cm.commands_executed),
		ExecErrors:           int(cm.exec_errors),
		BytesSent:            int64(cm.bytes_sent),
		BytesReceived:        int64(cm.bytes_received),
		CreateDurationMs:     int64(cm.create_duration_ms),
		BootDurationMs:       int64(cm.boot_duration_ms),
		NetworkBytesSent:     int64(cm.network_bytes_sent),
		NetworkBytesReceived: int64(cm.network_bytes_received),
		NetworkTCPConns:      int(cm.network_tcp_connections),
		NetworkTCPErrors:     int(cm.network_tcp_errors),
	}
}

// cBoxMetricsV2ToGo converts the versioned C struct with explicit validity bits.
func cBoxMetricsV2ToGo(cm *C.CBoxMetricsV2) BoxMetrics {
	mask := uint64(cm.valid_mask)
	has := func(bit uint64) bool { return (mask & bit) != 0 }

	out := BoxMetrics{
		CommandsExecuted:          int(cm.commands_executed),
		ExecErrors:                int(cm.exec_errors),
		BytesSent:                 int64(cm.bytes_sent),
		BytesReceived:             int64(cm.bytes_received),
		CPUPercentValid:           has(uint64(C.CBOX_METRICS_VALID_CPU_PERCENT)),
		MemoryBytesValid:          has(uint64(C.CBOX_METRICS_VALID_MEMORY_BYTES)),
		CreateDurationMsValid:     has(uint64(C.CBOX_METRICS_VALID_CREATE_DURATION_MS)),
		BootDurationMsValid:       has(uint64(C.CBOX_METRICS_VALID_BOOT_DURATION_MS)),
		NetworkBytesSentValid:     has(uint64(C.CBOX_METRICS_VALID_NETWORK_BYTES_SENT)),
		NetworkBytesReceivedValid: has(uint64(C.CBOX_METRICS_VALID_NETWORK_BYTES_RECEIVED)),
		NetworkTCPConnsValid:      has(uint64(C.CBOX_METRICS_VALID_NETWORK_TCP_CONNECTIONS)),
		NetworkTCPErrorsValid:     has(uint64(C.CBOX_METRICS_VALID_NETWORK_TCP_ERRORS)),
	}
	if out.CPUPercentValid {
		out.CPUPercent = float64(cm.cpu_percent)
	}
	if out.MemoryBytesValid {
		out.MemoryBytes = int64(cm.memory_bytes)
	}
	if out.CreateDurationMsValid {
		out.CreateDurationMs = int64(cm.create_duration_ms)
	}
	if out.BootDurationMsValid {
		out.BootDurationMs = int64(cm.boot_duration_ms)
	}
	if out.NetworkBytesSentValid {
		out.NetworkBytesSent = int64(cm.network_bytes_sent)
	}
	if out.NetworkBytesReceivedValid {
		out.NetworkBytesReceived = int64(cm.network_bytes_received)
	}
	if out.NetworkTCPConnsValid {
		out.NetworkTCPConns = int(cm.network_tcp_connections)
	}
	if out.NetworkTCPErrorsValid {
		out.NetworkTCPErrors = int(cm.network_tcp_errors)
	}
	if has(uint64(C.CBOX_METRICS_VALID_MEMORY_TOTAL_BYTES)) {
		v := uint64(cm.memory_total_bytes)
		out.MemoryTotalBytes = &v
	}
	if has(uint64(C.CBOX_METRICS_VALID_DISK_USED_BYTES)) {
		v := uint64(cm.disk_used_bytes)
		out.DiskUsedBytes = &v
	}
	if has(uint64(C.CBOX_METRICS_VALID_DISK_TOTAL_BYTES)) {
		v := uint64(cm.disk_total_bytes)
		out.DiskTotalBytes = &v
	}
	return out
}

// cRuntimeMetricsToGo converts the C struct to its Go counterpart.
func cRuntimeMetricsToGo(cm *C.CRuntimeMetrics) RuntimeMetrics {
	return RuntimeMetrics{
		BoxesCreatedTotal:     int(cm.boxes_created_total),
		BoxesFailedTotal:      int(cm.boxes_failed_total),
		RunningBoxes:          int(cm.num_running_boxes),
		TotalCommandsExecuted: int(cm.total_commands_executed),
		TotalExecErrors:       int(cm.total_exec_errors),
	}
}
