// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package main

import (
	"context"
	"log/slog"
	"testing"
	"testing/synctest"
	"time"
)

func TestShutdownVMsBoundsCallerWait(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		start := time.Now()
		shutdownVMs(func(ctx context.Context, budget time.Duration) error {
			if budget != 25*time.Second {
				t.Fatalf("VM budget = %s", budget)
			}
			select {
			case <-ctx.Done():
				return ctx.Err()
			case <-time.After(time.Minute):
				return nil
			}
		}, slog.New(slog.DiscardHandler))
		if elapsed := time.Since(start); elapsed != 30*time.Second {
			t.Fatalf("caller waited %v", elapsed)
		}
	})
}
