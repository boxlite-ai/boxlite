//go:build boxlite_runner

package boxlite

// #include "bridge.h"
import "C"

// BoxMetricsResponse preserves missing readings in the Runner HTTP API.
type BoxMetricsResponse struct {
	CPUPercent       *float64 `json:"cpu_percent"`
	MemoryBytes      *uint64  `json:"memory_bytes"`
	MemoryTotalBytes *uint64  `json:"memory_total_bytes"`
	DiskUsedBytes    *uint64  `json:"disk_used_bytes"`
	DiskTotalBytes   *uint64  `json:"disk_total_bytes"`
	CommandsExecuted int      `json:"commands_executed_total"`
	ExecErrors       int      `json:"exec_errors_total"`
	BytesSent        int64    `json:"bytes_sent_total"`
	BytesReceived    int64    `json:"bytes_received_total"`
	CreateDurationMs *uint64  `json:"create_duration_ms,omitempty"`
	BootDurationMs   *uint64  `json:"boot_duration_ms,omitempty"`
	NetworkBytesSent *uint64  `json:"network_bytes_sent"`
	NetworkBytesRecv *uint64  `json:"network_bytes_received"`
	NetworkTCPConns  *uint64  `json:"network_tcp_connections"`
	NetworkTCPErrors *uint64  `json:"network_tcp_errors"`
}

func (metrics BoxMetrics) RunnerResponse() BoxMetricsResponse {
	return BoxMetricsResponse{
		CPUPercent:       metricValue(metrics.validMask, C.CBOX_METRICS_VALID_CPU_PERCENT, metrics.CPUPercent),
		MemoryBytes:      metricValue(metrics.validMask, C.CBOX_METRICS_VALID_MEMORY_BYTES, uint64(metrics.MemoryBytes)),
		MemoryTotalBytes: metrics.MemoryTotalBytes,
		DiskUsedBytes:    metrics.DiskUsedBytes,
		DiskTotalBytes:   metrics.DiskTotalBytes,
		CommandsExecuted: metrics.CommandsExecuted,
		ExecErrors:       metrics.ExecErrors,
		BytesSent:        metrics.BytesSent,
		BytesReceived:    metrics.BytesReceived,
		CreateDurationMs: metricValue(metrics.validMask, C.CBOX_METRICS_VALID_CREATE_DURATION_MS, uint64(metrics.CreateDurationMs)),
		BootDurationMs:   metricValue(metrics.validMask, C.CBOX_METRICS_VALID_BOOT_DURATION_MS, uint64(metrics.BootDurationMs)),
		NetworkBytesSent: metricValue(metrics.validMask, C.CBOX_METRICS_VALID_NETWORK_BYTES_SENT, uint64(metrics.NetworkBytesSent)),
		NetworkBytesRecv: metricValue(metrics.validMask, C.CBOX_METRICS_VALID_NETWORK_BYTES_RECEIVED, uint64(metrics.NetworkBytesReceived)),
		NetworkTCPConns:  metricValue(metrics.validMask, C.CBOX_METRICS_VALID_NETWORK_TCP_CONNECTIONS, uint64(metrics.NetworkTCPConns)),
		NetworkTCPErrors: metricValue(metrics.validMask, C.CBOX_METRICS_VALID_NETWORK_TCP_ERRORS, uint64(metrics.NetworkTCPErrors)),
	}
}
