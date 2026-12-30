package boxlite

import (
	"context"
	"encoding/json"
	"log/slog"
	"testing"

	"github.com/boxlite-ai/runner/pkg/api/dto"
	"github.com/containerd/errdefs"
)

func TestInvalidMemoryBeforeRuntime(t *testing.T) {
	for _, operation := range []string{"create", "recover"} {
		t.Run(operation, func(t *testing.T) {
			client := &Client{logger: slog.Default()}
			raw := []byte(`{"memoryQuota":-1,"outboundEnabled":true}`)
			var create dto.CreateBoxDTO
			var recovery dto.RecoverBoxDTO
			if err := json.Unmarshal(raw, &create); err != nil {
				t.Fatal(err)
			}
			if err := json.Unmarshal(raw, &recovery); err != nil {
				t.Fatal(err)
			}
			defer func() {
				if p := recover(); p != nil {
					t.Fatalf("invalid memory reached runtime side effects: %v", p)
				}
			}()
			var err error
			if operation == "create" {
				_, _, err = client.Create(context.Background(), create)
			} else {
				err = client.RecoverBox(context.Background(), "existing", recovery)
			}
			if !errdefs.IsInvalidArgument(err) {
				t.Fatalf("expected invalid memory error, got %v", err)
			}
		})
	}
}

func TestMemoryShrinkUsageBoundaryAndSafeTarget(t *testing.T) {
	const fiveMiB = 5 * 1024 * 1024
	if memoryUsageAboveShrinkLimit(2*1024*1024, fiveMiB) {
		t.Fatal("exactly 40 percent usage should still allow a shrink request")
	}
	if !memoryUsageAboveShrinkLimit(2*1024*1024+1, fiveMiB) {
		t.Fatal("usage above 40 percent should block a shrink request")
	}
	if got := memoryShrinkTargetForUsageMiB(400 * 1024 * 1024); got != 1000 {
		t.Fatalf("usage-based safe target = %d MiB, want 1000 MiB", got)
	}
	if got := memoryShrinkTargetForUsageMiB(2 * 1024 * 1024); got != 5 {
		t.Fatalf("fractional usage-based safe target = %d MiB, want 5 MiB", got)
	}
}

func TestGrowthAllocationUsesLiveGuestSizeAndHostGrid(t *testing.T) {
	for _, tc := range []struct{ host, guest, target, want int }{
		{4096, 3989, 6144, 6272},
		{6272, 6165, 6144, 6272}, // Lost response, same target.
		{600, 547, 769, 856},
		{32640, 32500, 32768, 32768},
		{32768, 32600, 32768, 32768},
	} {
		if got := growthAllocationMiB(tc.host, tc.guest, tc.target); got != tc.want {
			t.Errorf("growthAllocationMiB(%d, %d, %d) = %d, want %d", tc.host, tc.guest, tc.target, got, tc.want)
		}
	}
}
