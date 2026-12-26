package boxlite

import "testing"

func TestBoxMetricsNativeValues(t *testing.T) {
	var sample nativeBoxMetrics
	sample.cpu_percent = 12.5
	sample.memory_bytes = 128
	sample.memory_total_bytes = 512
	sample.disk_used_bytes = 256
	sample.disk_total_bytes = 1024
	got := cBoxMetricsToGo(&sample)
	if got.CPUPercent != 12.5 || got.MemoryBytes != 128 || got.MemoryTotalBytes != 512 ||
		got.DiskUsedBytes != 256 || got.DiskTotalBytes != 1024 {
		t.Fatalf("unexpected metrics: %+v", got)
	}
}
