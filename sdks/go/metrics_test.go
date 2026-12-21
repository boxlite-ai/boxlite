package boxlite

import "testing"

func TestBoxMetricsNullabilityHelpers(t *testing.T) {
	missing := &BoxMetrics{
		CommandsExecuted: 2,
		ExecErrors:       0,
	}
	if missing.CPUPercentPtr() != nil || missing.MemoryBytesPtr() != nil ||
		missing.NetworkBytesSentPtr() != nil || missing.NetworkBytesReceivedPtr() != nil ||
		missing.NetworkTCPConnsPtr() != nil || missing.NetworkTCPErrorsPtr() != nil ||
		missing.CreateDurationMsPtr() != nil || missing.BootDurationMsPtr() != nil {
		t.Fatalf("missing metrics must yield nil pointers: %+v", missing)
	}
	if missing.MemoryTotalBytes != nil || missing.DiskUsedBytes != nil || missing.DiskTotalBytes != nil {
		t.Fatalf("missing memory_total/disk fields must be nil: %+v", missing)
	}

	zeroU64 := uint64(0)
	zeros := &BoxMetrics{
		CPUPercent:                0,
		CPUPercentValid:           true,
		MemoryBytes:               0,
		MemoryBytesValid:          true,
		CreateDurationMs:          0,
		CreateDurationMsValid:     true,
		BootDurationMs:            0,
		BootDurationMsValid:       true,
		NetworkBytesSent:          0,
		NetworkBytesSentValid:     true,
		NetworkBytesReceived:      0,
		NetworkBytesReceivedValid: true,
		NetworkTCPConns:           0,
		NetworkTCPConnsValid:      true,
		NetworkTCPErrors:          0,
		NetworkTCPErrorsValid:     true,
		MemoryTotalBytes:          &zeroU64,
		DiskUsedBytes:             &zeroU64,
		DiskTotalBytes:            &zeroU64,
	}
	if p := zeros.CPUPercentPtr(); p == nil || *p != 0 {
		t.Fatalf("real zero cpu_percent lost: %v", p)
	}
	if p := zeros.MemoryBytesPtr(); p == nil || *p != 0 {
		t.Fatalf("real zero memory_bytes lost: %v", p)
	}
	if p := zeros.NetworkBytesSentPtr(); p == nil || *p != 0 {
		t.Fatalf("real zero network_bytes_sent lost: %v", p)
	}
	if p := zeros.NetworkBytesReceivedPtr(); p == nil || *p != 0 {
		t.Fatalf("real zero network_bytes_received lost: %v", p)
	}
	if p := zeros.NetworkTCPConnsPtr(); p == nil || *p != 0 {
		t.Fatalf("real zero network_tcp_connections lost: %v", p)
	}
	if p := zeros.NetworkTCPErrorsPtr(); p == nil || *p != 0 {
		t.Fatalf("real zero network_tcp_errors lost: %v", p)
	}
	if zeros.MemoryTotalBytes == nil || *zeros.MemoryTotalBytes != 0 {
		t.Fatalf("real zero memory_total_bytes lost: %v", zeros.MemoryTotalBytes)
	}
	if zeros.DiskUsedBytes == nil || *zeros.DiskUsedBytes != 0 {
		t.Fatalf("real zero disk_used_bytes lost: %v", zeros.DiskUsedBytes)
	}
	if zeros.DiskTotalBytes == nil || *zeros.DiskTotalBytes != 0 {
		t.Fatalf("real zero disk_total_bytes lost: %v", zeros.DiskTotalBytes)
	}
}
