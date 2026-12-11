// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package main

import (
	"errors"
	"testing"
	"time"
)

func TestStartAfterIntakeReady(t *testing.T) {
	t.Run("starts once the listener is bound", func(t *testing.T) {
		ready := make(chan struct{})
		close(ready)
		started := 0
		if err := startAfterIntakeReady(ready, make(chan error), func() { started++ }); err != nil || started != 1 {
			t.Fatalf("err=%v started=%d, want nil and 1", err, started)
		}
	})
	t.Run("a failed bind never starts the services", func(t *testing.T) {
		serverErr := make(chan error, 1)
		serverErr <- errors.New("address already in use")
		started := false
		err := startAfterIntakeReady(make(chan struct{}), serverErr, func() { started = true })
		if err == nil || err.Error() != "address already in use" {
			t.Fatalf("err=%v, want the bind error", err)
		}
		if started {
			t.Fatal("services started although the listener never bound")
		}
	})
	t.Run("waits while the listener is still binding", func(t *testing.T) {
		ready := make(chan struct{})
		started := make(chan struct{}, 1)
		done := make(chan error, 1)
		go func() {
			done <- startAfterIntakeReady(ready, make(chan error), func() { started <- struct{}{} })
		}()
		select {
		case <-started:
			t.Fatal("services started before the listener was bound")
		case err := <-done:
			t.Fatalf("returned %v before the listener was bound", err)
		case <-time.After(100 * time.Millisecond):
		}
		close(ready)
		select {
		case <-started:
		case <-time.After(5 * time.Second):
			t.Fatal("services did not start once the listener was bound")
		}
		if err := <-done; err != nil {
			t.Fatalf("err=%v once the listener was bound, want nil", err)
		}
	})
}
