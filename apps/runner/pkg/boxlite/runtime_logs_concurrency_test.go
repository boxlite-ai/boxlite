// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0-only

package boxlite

import (
	"context"
	"strings"
	"sync/atomic"
	"testing"

	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/internal/runtimelogs"
	"github.com/boxlite-ai/runner/pkg/api/dto"
)

func TestSyncRuntimeLogsBeforeBootSerializesAndPersistsPolicy(t *testing.T) {
	entered := make(chan struct{})
	release := make(chan struct{})
	var armCalls atomic.Int32
	var disarmCalls atomic.Int32

	handle1 := &boxlite.Box{}
	handle2 := &boxlite.Box{}

	c := &Client{
		runtimeLogsEnabled: map[string]bool{"box-1": true},
		armRuntimeLogsSeam: func(_ context.Context, _ string, enabled bool, _ *boxlite.Box) bool {
			if !enabled {
				return false
			}
			if armCalls.Add(1) == 1 {
				close(entered)
				<-release
			}
			return true
		},
		disarmRuntimeSeam: func(_ context.Context, _ string, _ *boxlite.Box) {
			disarmCalls.Add(1)
		},
	}

	armWithLock := func(override *bool, bx *boxlite.Box) bool {
		unlock := c.lockRuntimeLogsBox("box-1")
		defer unlock()
		return c.syncRuntimeLogsBeforeBootLocked(context.Background(), "box-1", override, bx)
	}

	firstDone := make(chan bool, 1)
	go func() {
		firstDone <- armWithLock(nil, handle1)
	}()

	<-entered

	secondDone := make(chan bool, 1)
	go func() {
		secondDone <- armWithLock(nil, handle1)
	}()

	// While first caller holds the per-box mutex inside armRuntimeLogsSeam, the lock cannot be acquired.
	c.mu.RLock()
	boxMu := c.runtimeLogsLocks["box-1"]
	c.mu.RUnlock()
	if boxMu == nil || boxMu.TryLock() {
		if boxMu != nil {
			boxMu.Unlock()
		}
		close(release)
		t.Fatal("expected per-box runtime logs mutex to remain held during pre-boot configuration")
	}

	close(release)

	if armed := <-firstDone; !armed {
		t.Fatal("expected first caller to arm runtime logs")
	}
	if armed := <-secondDone; !armed {
		t.Fatal("expected serialized caller to invoke arm seam after lock release")
	}
	if got := armCalls.Load(); got != 2 {
		t.Fatalf("expected 2 serialized seam calls, got %d", got)
	}

	// Explicit false override disarms handle2 and prevents subsequent implicit boots from arming.
	disabled := false
	if armed := armWithLock(&disabled, handle2); armed {
		t.Fatal("expected false override not to arm")
	}
	if got := disarmCalls.Load(); got != 1 {
		t.Fatalf("expected 1 disarm call on explicit false override, got %d", got)
	}
	if armed := armWithLock(nil, handle2); armed {
		t.Fatal("expected subsequent implicit boot to stay disabled after false override")
	}

	// forgetBox cleans up both policy and per-box lock entries.
	c.setRuntimeLogsPolicy("box-1", true)
	c.forgetBox("box-1")
	c.mu.RLock()
	_, hasPolicy := c.runtimeLogsEnabled["box-1"]
	_, hasLock := c.runtimeLogsLocks["box-1"]
	c.mu.RUnlock()
	if hasPolicy || hasLock {
		t.Fatalf("expected forgetBox to clear runtime-log policy and lock maps (policy=%v lock=%v)", hasPolicy, hasLock)
	}
}

func TestNativeRuntimeLogsLookupDoesNotArmAndPreBootFailureReclaimsSynchronously(t *testing.T) {
	ctx := context.Background()
	mgr := runtimelogs.NewManager(ctx, runtimelogs.ManagerConfig{
		CollectorEndpoint: "http://127.0.0.1:4318",
		RunnerToken:       "test-token",
	})
	defer mgr.Shutdown(0)

	homeDir := t.TempDir()
	c, err := NewClient(ctx, ClientConfig{
		HomeDir:     homeDir,
		RuntimeLogs: mgr,
	})
	if err != nil {
		t.Fatalf("NewClient: %v", err)
	}
	defer c.Close()

	outbound := false
	skipStart := true
	if _, _, err := c.Create(ctx, dto.CreateBoxDTO{
		Id:                 "box-unbooted",
		Image:              "alpine:latest",
		OutboundEnabled:    &outbound,
		SkipStart:          &skipStart,
		RuntimeLogsEnabled: true,
	}); err != nil {
		t.Fatalf("Create(SkipStart): %v", err)
	}

	// 1. Non-booting GetBox must NOT arm pending_logs on a stopped/configured box.
	if _, err := c.GetBox(ctx, "box-unbooted"); err != nil {
		t.Fatalf("GetBox: %v", err)
	}
	_, armedFirst, err := c.prepareBoxForBoot(ctx, "box-unbooted", nil)
	if err != nil {
		t.Fatalf("prepareBoxForBoot: %v", err)
	}
	if !armedFirst {
		t.Fatal("expected prepareBoxForBoot to arm cleanly because GetBox must not pre-arm pending_logs")
	}
	// Clean up that direct prepareBoxForBoot probe synchronously.
	bx, err := c.GetBox(ctx, "box-unbooted")
	if err != nil {
		t.Fatalf("GetBox after probe: %v", err)
	}
	c.disarmRuntimeLogsBeforeBoot(ctx, "box-unbooted", bx)

	// 2. Start failing in StartupObservation.Before must disarm pending_logs synchronously
	// so an immediate retry does not lose runtime logs to async teardown race.
	failCtx, _ := dto.ObserveStartup(ctx, &dto.OutboundNetworkPolicy{
		Mode: boxlite.NetworkModeEnabled,
	})
	if _, err := c.Start(failCtx, "box-unbooted", dto.StartBoxOptions{}); err == nil || !strings.Contains(err.Error(), "cannot confirm startup target") {
		t.Fatalf("expected Start to fail in StartupObservation.Before, got %v", err)
	}
	bxRetry, reclaimRetry, err := c.PrepareBoxForBoot(ctx, "box-unbooted")
	if err != nil {
		t.Fatalf("PrepareBoxForBoot on immediate retry: %v", err)
	}
	// If Start did not synchronously clear pending_logs, PrepareBoxForBoot would have seen
	// ErrInvalidState ("runtime logs already configured") and RunnerConfigureRuntimeLogs(true)
	// would fail; verify pending_logs IS currently armed by confirming another true call
	// gets ErrInvalidState, then reclaim it cleanly.
	if _, dupErr := bxRetry.RunnerConfigureRuntimeLogs(ctx, boxlite.RunnerRuntimeLogConfig{Enabled: true}); !boxlite.IsInvalidState(dupErr) {
		t.Fatalf("expected immediate retry to have armed pending_logs on handle, got err=%v", dupErr)
	}
	reclaimRetry()
	// After reclaimRetry(), pending_logs must be free to arm again immediately.
	if _, armedAfterReclaim, err := c.prepareBoxForBoot(ctx, "box-unbooted", nil); err != nil || !armedAfterReclaim {
		t.Fatalf("expected reclaimLogs() to release pending_logs synchronously (armed=%v err=%v)", armedAfterReclaim, err)
	}
}
