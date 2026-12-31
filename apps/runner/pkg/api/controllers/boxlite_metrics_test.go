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
