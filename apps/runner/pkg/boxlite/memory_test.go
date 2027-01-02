package boxlite

import (
	"context"
	"encoding/json"
	"errors"
	"log/slog"
	"testing"
	"time"

	sdk "github.com/boxlite-ai/boxlite/sdks/go"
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

func TestEffectiveHostMemoryKeepsLiveResizeTargetAfterSaveRetry(t *testing.T) {
	completed := uint32(12288)
	requested := uint32(18432)
	plugged := uint32(19456)
	boot := uint32(2048)
	got := effectiveHostMemoryMiB(int(completed), sdk.BoxResources{
		MemoryMiB:               &completed,
		RequestedMemoryMiB:      &requested,
		PluggedHotplugMemoryMiB: &plugged,
		BootMemoryMiB:           &boot,
	})
	if got != 21504 {
		t.Fatalf("effective host memory = %d MiB, want live allocation 21504 MiB", got)
	}
	if target := growthAllocationMiB(got, 19300, 19456); target < got {
		t.Fatalf("growth target %d MiB is below live allocation %d MiB", target, got)
	}
}

func TestEffectiveHostMemoryRoundsPartialHotplugToResizeGrid(t *testing.T) {
	completed := uint32(16384)
	boot := uint32(2048)
	plugged := uint32(2050)
	got := effectiveHostMemoryMiB(int(completed), sdk.BoxResources{
		MemoryMiB:               &completed,
		BootMemoryMiB:           &boot,
		PluggedHotplugMemoryMiB: &plugged,
	})
	if got != 4224 {
		t.Fatalf("effective host memory = %d MiB, want aligned live allocation 4224 MiB", got)
	}
	if target := growthAllocationMiB(got, 3500, 4096); target != 4864 {
		t.Fatalf("growth target after partial shrink = %d MiB, want 4864 MiB", target)
	}
	if allocation := shrinkAllocationMiB(got, 0); allocation != 4224 {
		t.Fatalf("shrink allocation after partial shrink = %d MiB, want 4224 MiB", allocation)
	}
}

func TestEffectiveHostMemoryUsesLiveAllocationAfterPartialShrink(t *testing.T) {
	completed := uint32(16384)
	boot := uint32(2048)
	plugged := uint32(2048)
	got := effectiveHostMemoryMiB(int(completed), sdk.BoxResources{
		MemoryMiB:               &completed,
		BootMemoryMiB:           &boot,
		PluggedHotplugMemoryMiB: &plugged,
	})
	if got != 4096 {
		t.Fatalf("effective host memory = %d MiB, want live 4096 MiB", got)
	}
	if target := growthAllocationMiB(got, 3500, 4096); target != 4736 {
		t.Fatalf("growth target after partial shrink = %d MiB, want 4736 MiB", target)
	}
}

func TestPendingHostMemoryIsNotAddedTwiceToGrowthTarget(t *testing.T) {
	requested := uint32(6272)
	pending := uint32(6272)
	completed := uint32(4096)
	resources := sdk.BoxResources{
		MemoryMiB:          &completed,
		RequestedMemoryMiB: &requested,
		PendingMemoryMiB:   &pending,
	}
	actual := effectiveHostMemoryMiB(int(completed), resources)
	if actual != int(completed) {
		t.Fatalf("actual host memory = %d MiB, want completed allocation %d MiB", actual, completed)
	}
	if got := pendingHostMemoryMiB(resources); got != int(pending) {
		t.Fatalf("pending host memory = %d MiB, want %d MiB", got, pending)
	}
	desired := growthAllocationMiB(actual, 3989, 6144)
	if desired != int(pending) {
		t.Fatalf("desired host target = %d MiB, want pending target %d MiB", desired, pending)
	}
	// A retry must keep the existing pending target instead of adding the
	// guest-side gap to it a second time.
	if got := growthAllocationMiB(int(pending), 3989, 6144); got == int(pending) {
		t.Fatal("growth calculation alone must not be used with a pending baseline")
	}
}

func TestReconcileGrowthResultReportsUnmetTargetAsCapacity(t *testing.T) {
	result := MemoryGrowthResult{MemoryMiB: 32661}
	if err := reconcileGrowthResult(&result, 32768, 32768, nil); !errors.Is(err, ErrMemoryCapacityReached) {
		t.Fatalf("unmet guest target error = %v, want %v", err, ErrMemoryCapacityReached)
	}

	result = MemoryGrowthResult{MemoryMiB: 32768}
	if err := reconcileGrowthResult(&result, 32768, 32768, nil); err != nil {
		t.Fatalf("met guest target returned error: %v", err)
	}

	nativeErr := errors.New("native resize failed")
	result = MemoryGrowthResult{MemoryMiB: 32661}
	if err := reconcileGrowthResult(&result, 32768, 32768, nativeErr); !errors.Is(err, nativeErr) {
		t.Fatalf("native resize error = %v, want %v", err, nativeErr)
	}
	if result.RetryHostMiB != 32768 {
		t.Fatalf("retry host target = %d MiB, want 32768 MiB", result.RetryHostMiB)
	}
}

func TestShrinkAllocationIncludesPendingHostMemory(t *testing.T) {
	if got := shrinkAllocationMiB(4096, 6272); got != 6272 {
		t.Fatalf("shrink allocation = %d MiB, want pending allocation 6272 MiB", got)
	}
	if got := shrinkAllocationMiB(6272, 4096); got != 6272 {
		t.Fatalf("shrink allocation = %d MiB, want live allocation 6272 MiB", got)
	}
}

func TestMemoryResizePeerRejectsReplacementOrRestart(t *testing.T) {
	info := sdk.BoxInfo{ID: "native-id", Name: "box-1", Running: true, PID: 42, StartedAt: time.Now()}
	ctx := WithMemoryResizePeer(t.Context(), info)
	if !matchesMemoryResizePeer(ctx, &info) || matchesMemoryResizePeer(t.Context(), &info) {
		t.Fatal("only the active socket's process may resize")
	}
	for _, change := range []func(*sdk.BoxInfo){
		func(b *sdk.BoxInfo) { b.ID = "replacement" },
		func(b *sdk.BoxInfo) { b.PID++ },
		func(b *sdk.BoxInfo) { b.StartedAt = b.StartedAt.Add(time.Second) },
		func(b *sdk.BoxInfo) { b.Running = false },
	} {
		other := info
		change(&other)
		if matchesMemoryResizePeer(ctx, &other) {
			t.Fatalf("stale resize accepted for %+v", other)
		}
	}
}

func TestMemoryGrowthRetryUsesNativeRangeAndPendingTarget(t *testing.T) {
	capacity := &sdk.Error{Code: sdk.ErrInvalidState, Message: "memory target 19456 MiB is outside the online range 2048–16384 MiB. Stop the box before resizing."}
	busy := errors.New("memory converged to 19456 MiB but completion could not be saved: SQLite connection is busy; retry the same target")
	for _, tc := range []struct {
		failure            error
		host, target, want int
		wantErr            error
	}{
		{capacity, 12288, 19456, 16384, ErrMemoryCeilingAdjusted},
		{capacity, 16384, 19456, 0, ErrMemoryCapacityReached},
		{capacity, 12300, 19456, 0, capacity},
		{capacity, 12288, 18048, 0, capacity},
		{busy, 12288, 19456, 19456, busy},
		{busy, 12288, 18048, 0, busy},
	} {
		got, err := growthRetryTarget(tc.failure, tc.host, tc.target, 0)
		if got != tc.want || !errors.Is(err, tc.wantErr) {
			t.Errorf("host=%d target=%d retry=%d err=%v", tc.host, tc.target, got, err)
		}
	}
}
