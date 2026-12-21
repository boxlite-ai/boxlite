package controllers

import (
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"testing"

	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
	runnerboxlite "github.com/boxlite-ai/runner/pkg/boxlite"
	"github.com/gin-gonic/gin"
)

func TestBuildBoxMetricsResponseDistinguishesNullZeroAndPositive(t *testing.T) {
	// Missing optional metrics must serialize as JSON null, never 0.
	missingRaw, err := json.Marshal(buildBoxMetricsResponse(&boxlite.BoxMetrics{
		CommandsExecuted: 3,
	}))
	if err != nil {
		t.Fatalf("marshal missing: %v", err)
	}
	var missing map[string]any
	if err := json.Unmarshal(missingRaw, &missing); err != nil {
		t.Fatalf("unmarshal missing: %v", err)
	}
	for _, field := range []string{
		"cpu_percent",
		"memory_bytes",
		"memory_total_bytes",
		"disk_used_bytes",
		"disk_total_bytes",
		"network_bytes_sent",
		"network_bytes_received",
		"network_tcp_connections",
		"network_tcp_errors",
	} {
		val, exists := missing[field]
		if !exists || val != nil {
			t.Fatalf("missing %s: exists=%v val=%v (json=%s)", field, exists, val, missingRaw)
		}
	}

	// Real zero readings must serialize explicitly as 0, never omitted or null.
	zero := uint64(0)
	zeroRaw, err := json.Marshal(buildBoxMetricsResponse(&boxlite.BoxMetrics{
		CPUPercent:                0,
		CPUPercentValid:           true,
		MemoryBytes:               0,
		MemoryBytesValid:          true,
		MemoryTotalBytes:          &zero,
		DiskUsedBytes:             &zero,
		DiskTotalBytes:            &zero,
		NetworkBytesSent:          0,
		NetworkBytesSentValid:     true,
		NetworkBytesReceived:      0,
		NetworkBytesReceivedValid: true,
		NetworkTCPConns:           0,
		NetworkTCPConnsValid:      true,
		NetworkTCPErrors:          0,
		NetworkTCPErrorsValid:     true,
	}))
	if err != nil {
		t.Fatalf("marshal zero: %v", err)
	}
	var zeros map[string]any
	if err := json.Unmarshal(zeroRaw, &zeros); err != nil {
		t.Fatalf("unmarshal zero: %v", err)
	}
	for _, field := range []string{
		"cpu_percent",
		"memory_bytes",
		"memory_total_bytes",
		"disk_used_bytes",
		"disk_total_bytes",
		"network_bytes_sent",
		"network_bytes_received",
		"network_tcp_connections",
		"network_tcp_errors",
	} {
		val, exists := zeros[field]
		if !exists || val != float64(0) {
			t.Fatalf("zero %s: exists=%v val=%v (json=%s)", field, exists, val, zeroRaw)
		}
	}
}

func TestRespondMetricsErrorMapsNotRunningToConflict(t *testing.T) {
	gin.SetMode(gin.TestMode)
	w := httptest.NewRecorder()
	ctx, _ := gin.CreateTestContext(w)

	respondMetricsError(ctx, fmt.Errorf("%w: box-1 is stopped", runnerboxlite.ErrBoxNotRunning))

	if w.Code != http.StatusConflict {
		t.Fatalf("status = %d, want 409 (body=%s)", w.Code, w.Body.String())
	}
	var payload struct {
		Error struct {
			Code string `json:"code"`
			Type string `json:"type"`
		} `json:"error"`
	}
	if err := json.Unmarshal(w.Body.Bytes(), &payload); err != nil {
		t.Fatalf("unmarshal error body: %v", err)
	}
	if payload.Error.Code != "invalid_state" || payload.Error.Type != "InvalidStateError" {
		t.Fatalf("unexpected error envelope: %+v", payload)
	}
}
