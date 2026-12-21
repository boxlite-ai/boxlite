package controllers

import (
	"errors"
	"net/http"

	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
	runnerboxlite "github.com/boxlite-ai/runner/pkg/boxlite"
	"github.com/boxlite-ai/runner/pkg/runner"
	"github.com/gin-gonic/gin"
)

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

func buildBoxMetricsResponse(metrics *boxlite.BoxMetrics) BoxMetricsResponse {
	return BoxMetricsResponse{
		CPUPercent:       metrics.CPUPercentPtr(),
		MemoryBytes:      metrics.MemoryBytesPtr(),
		MemoryTotalBytes: metrics.MemoryTotalBytes,
		DiskUsedBytes:    metrics.DiskUsedBytes,
		DiskTotalBytes:   metrics.DiskTotalBytes,
		CommandsExecuted: metrics.CommandsExecuted,
		ExecErrors:       metrics.ExecErrors,
		BytesSent:        metrics.BytesSent,
		BytesReceived:    metrics.BytesReceived,
		CreateDurationMs: metrics.CreateDurationMsPtr(),
		BootDurationMs:   metrics.BootDurationMsPtr(),
		NetworkBytesSent: metrics.NetworkBytesSentPtr(),
		NetworkBytesRecv: metrics.NetworkBytesReceivedPtr(),
		NetworkTCPConns:  metrics.NetworkTCPConnsPtr(),
		NetworkTCPErrors: metrics.NetworkTCPErrorsPtr(),
	}
}

func BoxliteMetrics(ctx *gin.Context) {
	r, err := runner.GetInstance(nil)
	if err != nil {
		ctx.JSON(http.StatusInternalServerError, gin.H{"error": err.Error()})
		return
	}

	boxId := ctx.Param("boxId")

	metrics, err := r.Boxlite.BoxMetrics(ctx.Request.Context(), boxId)
	if err != nil {
		respondMetricsError(ctx, err)
		return
	}

	ctx.JSON(http.StatusOK, buildBoxMetricsResponse(metrics))
}

func respondMetricsError(ctx *gin.Context, err error) {
	if errors.Is(err, runnerboxlite.ErrBoxNotRunning) {
		respondError(ctx, http.StatusConflict, err.Error(), "InvalidStateError", "invalid_state")
		return
	}
	class, message := copyErrorDetails(err)
	respondError(ctx, class.status, message, class.errorType, class.code)
}
