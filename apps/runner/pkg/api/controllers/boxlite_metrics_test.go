package controllers

import (
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"testing"

	runnerboxlite "github.com/boxlite-ai/runner/pkg/boxlite"
	"github.com/gin-gonic/gin"
)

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

func TestBoxMetricsResponseSerializesZeroNetworkCounters(t *testing.T) {
	cases := []struct {
		name string
		resp BoxMetricsResponse
	}{
		{
			name: "both directions zero",
			resp: BoxMetricsResponse{
				NetworkBytesSent: 0,
				NetworkBytesRecv: 0,
				NetworkTCPConns:  0,
				NetworkTCPErrors: 0,
			},
		},
		{
			name: "sent zero and received non-zero",
			resp: BoxMetricsResponse{
				NetworkBytesSent: 0,
				NetworkBytesRecv: 516,
				NetworkTCPConns:  0,
				NetworkTCPErrors: 0,
			},
		},
		{
			name: "sent non-zero and received zero",
			resp: BoxMetricsResponse{
				NetworkBytesSent: 516,
				NetworkBytesRecv: 0,
				NetworkTCPConns:  0,
				NetworkTCPErrors: 0,
			},
		},
		{
			name: "both directions non-zero",
			resp: BoxMetricsResponse{
				NetworkBytesSent: 9601,
				NetworkBytesRecv: 2691,
				NetworkTCPConns:  2,
				NetworkTCPErrors: 1,
				CreateDurationMs: 120,
				BootDurationMs:   45,
			},
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			raw, err := json.Marshal(tc.resp)
			if err != nil {
				t.Fatalf("marshal BoxMetricsResponse: %v", err)
			}

			var decoded map[string]any
			if err := json.Unmarshal(raw, &decoded); err != nil {
				t.Fatalf("unmarshal BoxMetricsResponse: %v", err)
			}

			wantNumbers := map[string]float64{
				"network_bytes_sent":      float64(tc.resp.NetworkBytesSent),
				"network_bytes_received":  float64(tc.resp.NetworkBytesRecv),
				"network_tcp_connections": float64(tc.resp.NetworkTCPConns),
				"network_tcp_errors":      float64(tc.resp.NetworkTCPErrors),
			}
			for key, want := range wantNumbers {
				got, ok := decoded[key]
				if !ok {
					t.Fatalf("missing key %q in %s", key, string(raw))
				}
				if got != want {
					t.Fatalf("%s = %v, want %v (json=%s)", key, got, want, string(raw))
				}
			}

			for key, val := range map[string]int64{
				"create_duration_ms": tc.resp.CreateDurationMs,
				"boot_duration_ms":   tc.resp.BootDurationMs,
			} {
				got, ok := decoded[key]
				if val == 0 {
					if ok {
						t.Fatalf("expected %q to be omitted when zero, got %v (json=%s)", key, got, string(raw))
					}
				} else if !ok || got != float64(val) {
					t.Fatalf("%s = %v (present=%v), want %d (json=%s)", key, got, ok, val, string(raw))
				}
			}
		})
	}
}

func uint64Ptr(v uint64) *uint64 { return &v }

func TestBoxMetricsResponseDistinguishesZeroAndNullThrottleMetrics(t *testing.T) {
	throttleKeys := []string{
		"network_tx_throttled_events",
		"network_tx_throttled_ms",
		"network_rx_throttled_events",
		"network_rx_throttled_ms",
		"network_rx_dropped_frames",
		"network_rx_dropped_bytes",
		"network_rx_delivered_bytes",
		"network_active_tcp_connections",
		"network_active_udp_flows",
		"network_conn_rejected_active",
		"network_conn_rejected_cps",
	}

	t.Run("nil pointers emit JSON null", func(t *testing.T) {
		raw, err := json.Marshal(BoxMetricsResponse{})
		if err != nil {
			t.Fatalf("marshal: %v", err)
		}
		var decoded map[string]any
		if err := json.Unmarshal(raw, &decoded); err != nil {
			t.Fatalf("unmarshal: %v", err)
		}
		for _, key := range throttleKeys {
			val, ok := decoded[key]
			if !ok {
				t.Fatalf("expected key %q to be present as null in %s", key, string(raw))
			}
			if val != nil {
				t.Fatalf("%s = %v, want nil (json=%s)", key, val, string(raw))
			}
		}
	})

	t.Run("zero pointers emit JSON 0", func(t *testing.T) {
		resp := BoxMetricsResponse{
			NetworkTxThrottledEvents:    uint64Ptr(0),
			NetworkTxThrottledMs:        uint64Ptr(0),
			NetworkRxThrottledEvents:    uint64Ptr(0),
			NetworkRxThrottledMs:        uint64Ptr(0),
			NetworkRxDroppedFrames:      uint64Ptr(0),
			NetworkRxDroppedBytes:       uint64Ptr(0),
			NetworkRxDeliveredBytes:     uint64Ptr(0),
			NetworkActiveTcpConnections: uint64Ptr(0),
			NetworkActiveUdpFlows:       uint64Ptr(0),
			NetworkConnRejectedActive:   uint64Ptr(0),
			NetworkConnRejectedCps:      uint64Ptr(0),
		}
		raw, err := json.Marshal(resp)
		if err != nil {
			t.Fatalf("marshal: %v", err)
		}
		var decoded map[string]any
		if err := json.Unmarshal(raw, &decoded); err != nil {
			t.Fatalf("unmarshal: %v", err)
		}
		for _, key := range throttleKeys {
			val, ok := decoded[key]
			if !ok || val != float64(0) {
				t.Fatalf("%s = %v (present=%v), want 0 (json=%s)", key, val, ok, string(raw))
			}
		}
	})

	t.Run("non-zero pointers emit exact integers", func(t *testing.T) {
		resp := BoxMetricsResponse{
			NetworkTxThrottledEvents:    uint64Ptr(4),
			NetworkTxThrottledMs:        uint64Ptr(25),
			NetworkRxThrottledEvents:    uint64Ptr(7),
			NetworkRxThrottledMs:        uint64Ptr(12),
			NetworkRxDroppedFrames:      uint64Ptr(2),
			NetworkRxDroppedBytes:       uint64Ptr(3000),
			NetworkRxDeliveredBytes:     uint64Ptr(99000),
			NetworkActiveTcpConnections: uint64Ptr(15),
			NetworkActiveUdpFlows:       uint64Ptr(3),
			NetworkConnRejectedActive:   uint64Ptr(9),
			NetworkConnRejectedCps:      uint64Ptr(11),
		}
		raw, err := json.Marshal(resp)
		if err != nil {
			t.Fatalf("marshal: %v", err)
		}
		var decoded map[string]any
		if err := json.Unmarshal(raw, &decoded); err != nil {
			t.Fatalf("unmarshal: %v", err)
		}
		want := map[string]float64{
			"network_tx_throttled_events":    4,
			"network_tx_throttled_ms":        25,
			"network_rx_throttled_events":    7,
			"network_rx_throttled_ms":        12,
			"network_rx_dropped_frames":      2,
			"network_rx_dropped_bytes":       3000,
			"network_rx_delivered_bytes":     99000,
			"network_active_tcp_connections": 15,
			"network_active_udp_flows":       3,
			"network_conn_rejected_active":   9,
			"network_conn_rejected_cps":      11,
		}
		for key, wantVal := range want {
			if decoded[key] != wantVal {
				t.Fatalf("%s = %v, want %v (json=%s)", key, decoded[key], wantVal, string(raw))
			}
		}
	})
}
