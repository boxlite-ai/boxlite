// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package services

import (
	"context"
	"errors"
	"io"
	"log/slog"
	"sync"
	"testing"
	"time"
)

var errPrewarmPull = errors.New("registry unreachable")

const fakePrewarmDigest = "sha256:9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08"

// recordingCache records every PullImage in call order; a ref equal to fail
// returns an error without stopping the rest.
type recordingCache struct {
	mu    sync.Mutex
	pulls []string
	fail  string
}

func (c *recordingCache) PullImage(_ context.Context, ref string) (string, error) {
	c.mu.Lock()
	defer c.mu.Unlock()
	c.pulls = append(c.pulls, ref)
	if ref == c.fail {
		return "", errPrewarmPull
	}
	return fakePrewarmDigest, nil
}

func (c *recordingCache) pulledRefs() []string {
	c.mu.Lock()
	defer c.mu.Unlock()
	return append([]string(nil), c.pulls...)
}

func waitForPrewarmPulls(t *testing.T, cache *recordingCache, want int) []string {
	t.Helper()
	deadline := time.Now().Add(5 * time.Second)
	for time.Now().Before(deadline) {
		if refs := cache.pulledRefs(); len(refs) >= want {
			return refs
		}
		time.Sleep(10 * time.Millisecond)
	}
	t.Fatalf("pulls = %v, want %d", cache.pulledRefs(), want)
	return nil
}

func TestImagePrewarmPullsEveryRefOnceListArrives(t *testing.T) {
	refs := []string{
		"ghcr.io/boxlite-ai/boxlite-agent-base:v0.1.0",
		"ghcr.io/boxlite-ai/boxlite-agent-python:v0.1.0",
		"ghcr.io/boxlite-ai/boxlite-agent-node:v0.1.0",
	}
	cache := &recordingCache{}

	StartImagePrewarm(t.Context(), ImagePrewarmConfig{
		Refs:        func() []string { return refs },
		Cache:       cache,
		WaitForRefs: time.Second,
		MaxJitter:   time.Millisecond,
		PullTimeout: time.Second,
		Log:         slog.New(slog.NewTextHandler(io.Discard, nil)),
	})

	if got := waitForPrewarmPulls(t, cache, len(refs)); len(got) != len(refs) {
		t.Fatalf("pulls = %v, want %d distinct curated refs", got, len(refs))
	}
}

// A pull that fails — registry unreachable, cold disk, whatever — logs and
// moves on; the next ref still gets pulled and the first real box pulls the
// missed one anyway.
func TestImagePrewarmContinuesPastAFailedPull(t *testing.T) {
	cache := &recordingCache{fail: "ghcr.io/boxlite-ai/boxlite-agent-base:v0.1.0"}

	refs := waitForPrewarmPullsSetup(t, cache)

	if len(refs) != 2 || refs[1] != "ghcr.io/boxlite-ai/boxlite-agent-node:v0.1.0" {
		t.Fatalf("pulls = %v, want the failed base ref followed by the node ref", refs)
	}
}

func waitForPrewarmPullsSetup(t *testing.T, cache *recordingCache) []string {
	t.Helper()
	StartImagePrewarm(t.Context(), ImagePrewarmConfig{
		Refs:        func() []string { return []string{cache.fail, "ghcr.io/boxlite-ai/boxlite-agent-node:v0.1.0"} },
		Cache:       cache,
		WaitForRefs: time.Second,
		MaxJitter:   time.Millisecond,
		PullTimeout: time.Second,
		Log:         slog.New(slog.NewTextHandler(io.Discard, nil)),
	})
	return waitForPrewarmPulls(t, cache, 2)
}

// No curated list within the wait bound — a control plane predating the
// handback, or an empty deployment — ends the prewarm quietly with zero pulls.
func TestImagePrewarmExitsQuietlyWithoutRefs(t *testing.T) {
	cache := &recordingCache{}

	StartImagePrewarm(t.Context(), ImagePrewarmConfig{
		Refs:        func() []string { return nil },
		Cache:       cache,
		WaitForRefs: 50 * time.Millisecond,
		MaxJitter:   time.Millisecond,
		PullTimeout: time.Second,
		Log:         slog.New(slog.NewTextHandler(io.Discard, nil)),
	})

	time.Sleep(150 * time.Millisecond)
	if got := cache.pulledRefs(); len(got) != 0 {
		t.Fatalf("pulls = %v, want none without a curated list", got)
	}
}

// The pull context must be the caller's: shutting the runner down stops the
// prewarm rather than orphaning pulls beyond the process lifetime.
func TestImagePrewarmStopsWhenContextCancelled(t *testing.T) {
	ctx, cancel := context.WithCancel(t.Context())
	cache := &recordingCache{}
	cancel()

	StartImagePrewarm(ctx, ImagePrewarmConfig{
		Refs:        func() []string { return []string{"ghcr.io/boxlite-ai/boxlite-agent-base:v0.1.0"} },
		Cache:       cache,
		WaitForRefs: time.Second,
		MaxJitter:   time.Millisecond,
		PullTimeout: time.Second,
		Log:         slog.New(slog.NewTextHandler(io.Discard, nil)),
	})

	time.Sleep(150 * time.Millisecond)
	if got := cache.pulledRefs(); len(got) != 0 {
		t.Fatalf("pulls = %v after context cancellation, want none", got)
	}
}
