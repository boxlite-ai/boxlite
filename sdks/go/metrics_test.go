package boxlite

import "testing"

func TestBoxMetricsNativeValues(t *testing.T) {
	missing := cBoxMetricsV2ToGo(&nativeBoxMetrics{})
	if missing.MemoryTotalBytes != nil || missing.DiskUsedBytes != nil || missing.DiskTotalBytes != nil {
		t.Fatal("unavailable guest values must be nil")
	}

	var sample nativeBoxMetrics
	sample.valid_mask = ^sample.valid_mask
	sample.cpu_percent = 12.5
	sample.memory_bytes = 128
	sample.memory_total_bytes = 512
	sample.disk_total_bytes = 1024
	got := cBoxMetricsV2ToGo(&sample)
	if got.CPUPercent != 12.5 || got.MemoryBytes != 128 || got.MemoryTotalBytes == nil || *got.MemoryTotalBytes != 512 ||
		got.DiskUsedBytes == nil || *got.DiskUsedBytes != 0 || got.DiskTotalBytes == nil || *got.DiskTotalBytes != 1024 {
		t.Fatalf("unexpected metrics: %+v", got)
	}
}
