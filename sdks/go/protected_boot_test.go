//go:build unix && boxlite_dev

// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package boxlite

import (
	"errors"
	"testing"
	"time"
)

type blockingBootRequest struct {
	encoding chan struct{}
	resume   chan struct{}
}

func (r blockingBootRequest) MarshalJSON() ([]byte, error) {
	close(r.encoding)
	<-r.resume
	return []byte("{}"), nil
}

func TestRunnerRemoveRetiredOverlapsClose(t *testing.T) {
	runtime, err := NewRest(BoxliteRestOptions{URL: "http://127.0.0.1"})
	if err != nil {
		t.Fatal(err)
	}
	checkCloseDuringEncoding(t, runtime.Close, ErrRuntimeClosed, func(req blockingBootRequest) error {
		_, err := runtime.RunnerRemoveRetired(t.Context(), "box", req)
		return err
	})
}

func TestRunnerProtectedBootOverlapsClose(t *testing.T) {
	box := newSyncExecServer(t, "{}").box(t)
	checkCloseDuringEncoding(t, box.Close, errBoxClosed, func(req blockingBootRequest) error {
		_, err := box.RunnerProtectedBoot(t.Context(), ProtectedBootRead, req)
		return err
	})
}

func checkCloseDuringEncoding(t *testing.T, closeHandle func() error, want error, call func(blockingBootRequest) error) {
	t.Helper()
	req := blockingBootRequest{make(chan struct{}), make(chan struct{})}
	done := make(chan error, 1)
	go func() { done <- call(req) }()
	select {
	case <-req.encoding:
	case err := <-done:
		t.Fatalf("call returned before encoding: %v", err)
	}
	closed := make(chan error, 1)
	go func() { closed <- closeHandle() }()
	select {
	case err := <-closed:
		close(req.resume)
		if err != nil {
			t.Fatal(err)
		}
	case <-time.After(5 * time.Second):
		close(req.resume)
		<-done
		<-closed
		t.Fatal("Close blocked on caller-supplied JSON encoding")
	}
	if err := <-done; !errors.Is(err, want) {
		t.Fatalf("call after close: got %v, want %v", err, want)
	}
}
