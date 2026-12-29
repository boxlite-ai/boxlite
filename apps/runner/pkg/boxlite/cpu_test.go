package boxlite

import (
	"context"
	"log/slog"
	"net/http"
	"testing"

	"github.com/boxlite-ai/runner/pkg/api/dto"
	"github.com/containerd/errdefs"
)

func cpuQuota(cores float64) *float64 { return &cores }

func TestFractionalCPUInvalidBeforeRuntime(t *testing.T) {
	// An uninitialized runtime would panic if either operation proceeded to
	// mounts, destruction or creation before validating this request.
	client := &Client{logger: slog.Default()}
	for _, n := range []float64{0, -1, 0.124, 0.1251} {
		_, _, err := client.Create(context.Background(), dto.CreateBoxDTO{CpuQuota: cpuQuota(n)})
		if !errdefs.IsInvalidArgument(err) {
			t.Fatalf("Create(%v): %v", n, err)
		}
		err = client.RecoverBox(context.Background(), "existing", dto.RecoverBoxDTO{CpuQuota: cpuQuota(n)})
		if !errdefs.IsInvalidArgument(err) {
			t.Fatalf("Recover(%v): %v", n, err)
		}
	}
}

func TestRecoverRejectsCPUAboveRuntimeLimitBeforeDestroy(t *testing.T) {
	client := checkpointRESTClient(t, func(w http.ResponseWriter, r *http.Request) {
		t.Errorf("invalid CPU quota reached runtime: %s %s", r.Method, r.URL.Path)
		w.WriteHeader(http.StatusBadRequest)
	})
	err := client.RecoverBox(t.Context(), "existing", dto.RecoverBoxDTO{
		CpuQuota: cpuQuota(256), OutboundEnabled: new(bool),
	})
	if !errdefs.IsInvalidArgument(err) {
		t.Fatalf("RecoverBox(256) = %v, want invalid argument", err)
	}
}

func TestBootReservationSaturatesAtSDKWidth(t *testing.T) {
	for _, tc := range []struct {
		cpus, mib uint64
		wantCPU   uint8
		wantMiB   uint32
	}{
		{0, 0, 0, 0},
		{4, 2048, 4, 2048},
		{255, 1 << 32, 255, 1<<32 - 1},
		{1<<32 + 7, 1 << 40, 255, 1<<32 - 1},
	} {
		cpus, mib := bootReservation(dto.BootLimits{CPUs: tc.cpus, MemoryMiB: tc.mib})
		if cpus != tc.wantCPU || mib != tc.wantMiB {
			t.Errorf("(%d,%d): got (%d,%d) want (%d,%d)", tc.cpus, tc.mib, cpus, mib, tc.wantCPU, tc.wantMiB)
		}
	}
}
