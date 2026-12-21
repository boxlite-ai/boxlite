//go:build boxlite_runner

package boxlite

import (
	"encoding/json"
	"testing"
)

func TestRunnerMetricsResponse(t *testing.T) {
	var sample nativeBoxMetrics
	for _, present := range []bool{false, true} {
		if present {
			sample.valid_mask = ^sample.valid_mask
		}
		data, err := json.Marshal(cBoxMetricsV2ToGo(&sample).RunnerResponse())
		if err != nil {
			t.Fatal(err)
		}
		var fields map[string]any
		if err := json.Unmarshal(data, &fields); err != nil {
			t.Fatal(err)
		}
		var want any
		if present {
			want = float64(0)
		}
		for _, key := range []string{"cpu_percent", "memory_bytes", "memory_total_bytes", "disk_used_bytes", "disk_total_bytes", "network_bytes_sent", "network_bytes_received", "network_tcp_connections", "network_tcp_errors"} {
			if v, ok := fields[key]; !ok || v != want {
				t.Errorf("want %s=%v in %s", key, want, data)
			}
		}
		for _, key := range []string{"create_duration_ms", "boot_duration_ms"} {
			if v, ok := fields[key]; ok != present || v != want {
				t.Errorf("unexpected %s in %s", key, data)
			}
		}
	}
	sample.valid_mask = 1 // CPU only
	sample.cpu_percent = 25
	got := cBoxMetricsV2ToGo(&sample).RunnerResponse()
	if got.CPUPercent == nil || *got.CPUPercent != 25 || got.MemoryBytes != nil {
		t.Fatalf("mixed sample: %+v", got)
	}
}
