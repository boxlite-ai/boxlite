package controllers

import (
	"errors"
	"net/http"

	runnerboxlite "github.com/boxlite-ai/runner/pkg/boxlite"
	"github.com/boxlite-ai/runner/pkg/runner"
	"github.com/gin-gonic/gin"
)

type BoxMetricsResponse struct {
	CPUPercent                  float64 `json:"cpu_percent"`
	MemoryBytes                 int64   `json:"memory_bytes"`
	MemoryTotalBytes            int64   `json:"memory_total_bytes"`
	DiskUsedBytes               int64   `json:"disk_used_bytes"`
	DiskTotalBytes              int64   `json:"disk_total_bytes"`
	CommandsExecuted            int     `json:"commands_executed_total"`
	ExecErrors                  int     `json:"exec_errors_total"`
	BytesSent                   int64   `json:"bytes_sent_total"`
	BytesReceived               int64   `json:"bytes_received_total"`
	CreateDurationMs            int64   `json:"create_duration_ms,omitempty"`
	BootDurationMs              int64   `json:"boot_duration_ms,omitempty"`
	NetworkBytesSent            int64   `json:"network_bytes_sent"`
	NetworkBytesRecv            int64   `json:"network_bytes_received"`
	NetworkTCPConns             int     `json:"network_tcp_connections"`
	NetworkTCPErrors            int     `json:"network_tcp_errors"`
	NetworkTxThrottledEvents    *uint64 `json:"network_tx_throttled_events"`
	NetworkTxThrottledMs        *uint64 `json:"network_tx_throttled_ms"`
	NetworkRxThrottledEvents    *uint64 `json:"network_rx_throttled_events"`
	NetworkRxThrottledMs        *uint64 `json:"network_rx_throttled_ms"`
	NetworkRxDroppedFrames      *uint64 `json:"network_rx_dropped_frames"`
	NetworkRxDroppedBytes       *uint64 `json:"network_rx_dropped_bytes"`
	NetworkRxDeliveredBytes     *uint64 `json:"network_rx_delivered_bytes"`
	NetworkActiveTcpConnections *uint64 `json:"network_active_tcp_connections"`
	NetworkActiveUdpFlows       *uint64 `json:"network_active_udp_flows"`
	NetworkConnRejectedActive   *uint64 `json:"network_conn_rejected_active"`
	NetworkConnRejectedCps      *uint64 `json:"network_conn_rejected_cps"`
}

func BoxliteMetrics(ctx *gin.Context) {
	r, err := runner.GetInstance(nil)
	if err != nil {
		ctx.JSON(http.StatusInternalServerError, gin.H{"error": err.Error()})
		return
	}

	boxId := ctx.Param("boxId")

	metrics, throttle, err := r.Boxlite.BoxMetricsWithThrottle(ctx.Request.Context(), boxId)
	if err != nil {
		respondMetricsError(ctx, err)
		return
	}

	resp := BoxMetricsResponse{
		CPUPercent:       metrics.CPUPercent,
		MemoryBytes:      metrics.MemoryBytes,
		MemoryTotalBytes: metrics.MemoryTotalBytes,
		DiskUsedBytes:    metrics.DiskUsedBytes,
		DiskTotalBytes:   metrics.DiskTotalBytes,
		CommandsExecuted: metrics.CommandsExecuted,
		ExecErrors:       metrics.ExecErrors,
		BytesSent:        metrics.BytesSent,
		BytesReceived:    metrics.BytesReceived,
		CreateDurationMs: metrics.CreateDurationMs,
		BootDurationMs:   metrics.BootDurationMs,
		NetworkBytesSent: metrics.NetworkBytesSent,
		NetworkBytesRecv: metrics.NetworkBytesReceived,
		NetworkTCPConns:  metrics.NetworkTCPConns,
		NetworkTCPErrors: metrics.NetworkTCPErrors,
	}
	if throttle != nil {
		resp.NetworkTxThrottledEvents = throttle.NetworkTxThrottledEvents
		resp.NetworkTxThrottledMs = throttle.NetworkTxThrottledMs
		resp.NetworkRxThrottledEvents = throttle.NetworkRxThrottledEvents
		resp.NetworkRxThrottledMs = throttle.NetworkRxThrottledMs
		resp.NetworkRxDroppedFrames = throttle.NetworkRxDroppedFrames
		resp.NetworkRxDroppedBytes = throttle.NetworkRxDroppedBytes
		resp.NetworkRxDeliveredBytes = throttle.NetworkRxDeliveredBytes
		resp.NetworkActiveTcpConnections = throttle.NetworkActiveTcpConnections
		resp.NetworkActiveUdpFlows = throttle.NetworkActiveUdpFlows
		resp.NetworkConnRejectedActive = throttle.NetworkConnRejectedActive
		resp.NetworkConnRejectedCps = throttle.NetworkConnRejectedCps
	}

	ctx.JSON(http.StatusOK, resp)
}

func respondMetricsError(ctx *gin.Context, err error) {
	if errors.Is(err, runnerboxlite.ErrBoxNotRunning) {
		respondError(ctx, http.StatusConflict, err.Error(), "InvalidStateError", "invalid_state")
		return
	}
	class, message := copyErrorDetails(err)
	respondError(ctx, class.status, message, class.errorType, class.code)
}
