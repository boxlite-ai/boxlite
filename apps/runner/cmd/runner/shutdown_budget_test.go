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

func TestShutdownVMsReservesCleanupTime(t *testing.T) {
	for _, tc := range []struct{ elapsed, want time.Duration }{
		{0, 25}, {31, 19}, {49, 1}, {50, 0}, {61, 0},
	} {
		t.Run((tc.elapsed * time.Second).String(), func(t *testing.T) {
			synctest.Test(t, func(t *testing.T) {
				stopBy := time.Now().Add(time.Minute)
				time.Sleep(tc.elapsed * time.Second)
				var called bool
				shutdownVMs(stopBy, func(ctx context.Context, budget time.Duration) error {
					called = true
					if budget != tc.want*time.Second {
						t.Errorf("shutdown budget = %s", budget)
					}
					// Even after the warning, Close must wait for native completion.
					time.Sleep(32 * time.Second)
					if ctx.Err() != nil {
						t.Error("shutdown abandoned before completion")
					}
					return nil
				}, slog.New(slog.DiscardHandler))
				if called != (tc.want > 0) {
					t.Errorf("shutdown called = %t", called)
				}
			})
		})
	}
}
