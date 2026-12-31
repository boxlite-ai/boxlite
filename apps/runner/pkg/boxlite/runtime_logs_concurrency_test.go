// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0-only

package boxlite

import (
	"context"
	"sync/atomic"
	"testing"

	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
)

func TestSyncUnbootedRuntimeLogsSerializesAndReArmsAcrossImplicitRestart(t *testing.T) {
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
		return c.syncUnbootedRuntimeLogsLocked(context.Background(), "box-1", override, bx)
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
		t.Fatal("expected first caller to arm runtime logs on handle1")
	}
	if armed := <-secondDone; armed {
		t.Fatal("expected concurrent caller on same unbooted handle1 not to double-arm")
	}
	if got := armCalls.Load(); got != 1 {
		t.Fatalf("expected 1 arm call on handle1, got %d", got)
	}

	// Simulate self-stop + fresh unbooted handle2: persisted runtimeLogsEnabled re-arms handle2.
	c.evictBox("box-1", handle1)
	if armed := armWithLock(nil, handle2); !armed {
		t.Fatal("expected fresh handle2 after self-stop to re-arm runtime logs")
	}
	if got := armCalls.Load(); got != 2 {
		t.Fatalf("expected 2 total arm calls across handle1 and handle2, got %d", got)
	}

	// Explicit false override disarms handle2 and prevents subsequent implicit boots from arming.
	disabled := false
	if armed := armWithLock(&disabled, handle2); armed {
		t.Fatal("expected false override not to arm")
	}
	if got := disarmCalls.Load(); got != 1 {
		t.Fatalf("expected 1 disarm call on previously armed handle2, got %d", got)
	}
	handle3 := &boxlite.Box{}
	if armed := armWithLock(nil, handle3); armed {
		t.Fatal("expected subsequent implicit boot to stay disabled after false override")
	}
}
