package controllers

import (
	"encoding/json"
	"testing"

	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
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
		"disk_used_bytes",
		"disk_available_bytes",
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
		DiskUsedBytes:             &zero,
		DiskAvailableBytes:        &zero,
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
		"disk_used_bytes",
		"disk_available_bytes",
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
