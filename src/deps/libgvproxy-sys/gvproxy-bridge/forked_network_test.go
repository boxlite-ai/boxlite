package main

import (
	"context"
	"errors"
	"net"
	"os"
	"testing"
	"time"
)

func TestReleasePreservesReplacement(t *testing.T) {
	cfg := releaseConfig(t)
	id, err := createNetwork(t.Context(), cfg)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { destroyNetwork(id) })
	path := cfg.ControlSocketPath
	if err := os.Rename(path, path+".original"); err != nil {
		t.Fatal(err)
	}
	replacement, err := net.Listen("unix", path)
	if err != nil {
		t.Fatal(err)
	}
	defer replacement.Close()
	before, err := os.Lstat(path)
	if err != nil {
		t.Fatal(err)
	}
	code := destroyNetwork(id)
	if after, err := os.Lstat(path); err != nil || !os.SameFile(before, after) {
		t.Fatalf("destroy replaced another listener's socket: %v", err)
	}
	if code != -3 {
		t.Fatalf("expected cleanup error, got %d", code)
	}
	if _, err := os.Lstat(cfg.SocketPath); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("data socket left behind: %v", err)
	}
}

func TestReleaseTimeoutKeepsNamesUntilCompletion(t *testing.T) {
	cfg := releaseConfig(t)
	id, err := createNetwork(t.Context(), cfg)
	if err != nil {
		t.Fatal(err)
	}
	instancesMu.RLock()
	n := instances[id]
	instancesMu.RUnlock()
	if !n.vn.tasks.enter() {
		t.Fatal("active network rejected work")
	}
	func() {
		defer n.vn.tasks.workers.Done()
		for range 2 {
			if got := waitForRelease(id, 0); got != -2 {
				t.Fatalf("expected timeout with admitted work, got %d", got)
			}
		}
		if n.vn.tasks.enter() {
			n.vn.tasks.workers.Done()
			t.Fatal("closing network admitted more work")
		}
		for _, path := range []string{cfg.SocketPath, cfg.ControlSocketPath} {
			if _, err := os.Lstat(path); err != nil {
				t.Fatalf("name released prematurely: %v", err)
			}
		}
		// A different instance must be able to start and stop while we wait.
		other, _ := liveControl(t)
		if code := destroyNetwork(other); code != 0 {
			t.Fatalf("independent destroy failed: %d", code)
		}
	}()

	// No caller needs to remain in destroy for cleanup to finish.
	select {
	case <-n.done:
	case <-time.After(3 * time.Second):
		t.Fatal("cleanup did not finish")
	}
	instancesMu.RLock()
	_, exists := instances[id]
	instancesMu.RUnlock()
	if exists || destroyNetwork(id) != 0 {
		t.Fatal("expected retirement with a successful retry result")
	}
	next, err := createNetwork(t.Context(), cfg)
	if err != nil {
		t.Fatal(err)
	}
	if next == id || destroyNetwork(next) != 0 {
		t.Fatal("failed to reuse names with a new handle")
	}
}

func TestCancelledCreateLeavesPathsFree(t *testing.T) {
	cfg := releaseConfig(t)
	ctx, cancel := context.WithCancel(t.Context())
	cancel()
	if id, err := createNetwork(ctx, cfg); id != -1 || !errors.Is(err, context.Canceled) {
		t.Fatalf("unexpected cancellation result: %d %v", id, err)
	}
	id, err := createNetwork(t.Context(), cfg)
	if err != nil {
		t.Fatal(err)
	}
	if destroyNetwork(id) != 0 || destroyNetwork(id) != -1 {
		t.Fatal("completed handle was not retired")
	}
}
