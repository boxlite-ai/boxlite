package main

import (
	"sort"
	"testing"
	"time"

	"github.com/containers/gvisor-tap-vsock/pkg/types"
)

// gvproxy_create constructs the network synchronously before returning an ID.
// We assert the MEDIAN over several runs (not a single sample) so one-off GC
// or scheduler pauses don't flake the test, with a 0.5ms budget that leaves
// healthy headroom over the observed ~150µs for the normal (no-forwards)
// config.
func TestVirtualNetworkNewWithinLatencyBudget(t *testing.T) {
	const (
		iters  = 11
		budget = 500 * time.Microsecond
	)

	// Warm up once: the first construction pays one-time lazy-init costs
	// that are not representative of the steady-state per-box cost.
	if vn, err := newVirtualNetwork(buildTapConfig(testGvproxyConfig(), types.QemuProtocol)); err != nil {
		t.Fatalf("warmup newVirtualNetwork failed: %v", err)
	} else {
		_ = vn.Close()
	}

	samples := make([]time.Duration, 0, iters)
	for i := 0; i < iters; i++ {
		cfg := buildTapConfig(testGvproxyConfig(), types.QemuProtocol)
		start := time.Now()
		vn, err := newVirtualNetwork(cfg)
		elapsed := time.Since(start)
		if err != nil {
			t.Fatalf("iter %d: newVirtualNetwork failed: %v", i, err)
		}
		_ = vn.Close()
		samples = append(samples, elapsed)
	}

	sort.Slice(samples, func(i, j int) bool { return samples[i] < samples[j] })
	median := samples[len(samples)/2]
	t.Logf("newVirtualNetwork median=%v budget=%v samples=%v", median, budget, samples)

	if median > budget {
		t.Fatalf(
			"newVirtualNetwork median %v exceeds %v budget — synchronous gvproxy_create regressed",
			median, budget,
		)
	}
}
