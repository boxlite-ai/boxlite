// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0-only

package boxlite

import (
	"context"
	"sync/atomic"
	"testing"
	"time"

	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
)

func TestArmPendingRuntimeLogsSerializesConcurrentImplicitBoot(t *testing.T) {
	entered := make(chan struct{})
	release := make(chan struct{})
	var calls atomic.Int32

	c := &Client{
		pendingRuntimeLogs: map[string]bool{"box-1": true},
		armRuntimeLogsSeam: func(_ context.Context, _ string, enabled bool, _ *boxlite.Box) bool {
			if !enabled {
				return false
			}
			calls.Add(1)
			close(entered)
			<-release
			return true
		},
	}

	firstDone := make(chan bool, 1)
	go func() {
		firstDone <- c.armPendingRuntimeLogs(context.Background(), "box-1", nil, nil)
	}()

	<-entered

	secondDone := make(chan bool, 1)
	go func() {
		secondDone <- c.armPendingRuntimeLogs(context.Background(), "box-1", nil, nil)
	}()

	select {
	case <-secondDone:
		close(release)
		t.Fatal("concurrent caller proceeded before pending runtime-log configuration finished")
	case <-time.After(50 * time.Millisecond):
	}

	close(release)

	if armed := <-firstDone; !armed {
		t.Fatal("expected first caller to arm runtime logs")
	}
	if armed := <-secondDone; armed {
		t.Fatal("expected second caller to see pending flag already consumed")
	}
	if got := calls.Load(); got != 1 {
		t.Fatalf("expected exactly 1 configuration call, got %d", got)
	}
}
