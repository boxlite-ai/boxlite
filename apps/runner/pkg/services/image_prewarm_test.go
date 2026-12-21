// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package services

import (
	"context"
	"errors"
	"io"
	"log/slog"
	"sync"
	"sync/atomic"
	"testing"
	"testing/synctest"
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

// The zero config must fall back to the documented defaults and a nil logger
// to slog.Default: production wiring passes none of these fields, so a typo
// in a default constant or in the fallback itself would silently change
// fleet behavior. synctest runs the whole 90s-wait / 45s-jitter /
// 10m-pull-timeout path on virtual time.
func TestImagePrewarmFallsBackToDefaultsOnZeroConfig(t *testing.T) {
	refs := []string{"ghcr.io/boxlite-ai/boxlite-agent-base:v0.1.0"}
	cache := &recordingCache{}

	synctest.Test(t, func(t *testing.T) {
		StartImagePrewarm(t.Context(), ImagePrewarmConfig{
			Refs:  func() []string { return refs },
			Cache: cache,
		})
		// Virtual time: burn past the 45s jitter and the goroutine's exit;
		// synctest.Wait alone would return while it is still parked on the
		// jitter timer.
		time.Sleep(90 * time.Second)
		synctest.Wait()
	})

	if got := cache.pulledRefs(); len(got) != 1 || got[0] != refs[0] {
		t.Fatalf("pulls = %v, want the ref pulled under zero-config defaults", got)
	}
}

// The wait loop must tick through refPollInterval between polls, so a list
// that arrives one poll late is still picked up before the deadline.
func TestImagePrewarmPicksUpLateArrivingList(t *testing.T) {
	refs := []string{"ghcr.io/boxlite-ai/boxlite-agent-base:v0.1.0"}
	var calls atomic.Int32
	cache := &recordingCache{}

	StartImagePrewarm(t.Context(), ImagePrewarmConfig{
		Refs: func() []string {
			if calls.Add(1) < 2 {
				return nil // the first poll races the runner's first healthcheck
			}
			return refs
		},
		Cache:       cache,
		WaitForRefs: 5 * time.Second,
		MaxJitter:   time.Millisecond,
		PullTimeout: time.Second,
		Log:         slog.New(slog.NewTextHandler(io.Discard, nil)),
	})

	if got := waitForPrewarmPulls(t, cache, 1); len(got) != 1 {
		t.Fatalf("pulls = %v, want the late list pulled before the deadline", got)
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

// Cancelling while the wait loop is still polling for the first list ends the
// prewarm with zero pulls; deadline expiry of the same loop is covered by
// TestImagePrewarmExitsQuietlyWithoutRefs.
func TestImagePrewarmStopsWhileWaitingForRefs(t *testing.T) {
	ctx, cancel := context.WithCancel(t.Context())
	cache := &recordingCache{}

	StartImagePrewarm(ctx, ImagePrewarmConfig{
		Refs:        func() []string { return nil },
		Cache:       cache,
		WaitForRefs: 10 * time.Second,
		MaxJitter:   time.Millisecond,
		PullTimeout: time.Second,
		Log:         slog.New(slog.NewTextHandler(io.Discard, nil)),
	})

	time.Sleep(50 * time.Millisecond)
	cancel()
	time.Sleep(100 * time.Millisecond)
	if got := cache.pulledRefs(); len(got) != 0 {
		t.Fatalf("pulls = %v after cancel while waiting for refs, want none", got)
	}
}

// Cancelling while a pull is in flight ends the run: the in-flight pull sees
// the caller's cancellation and no further ref is attempted.
func TestImagePrewarmStopsWhenCancelledDuringPull(t *testing.T) {
	ctx, cancel := context.WithCancel(t.Context())
	defer cancel()
	cache := &blockingCache{block: "ghcr.io/boxlite-ai/boxlite-agent-base:v0.1.0"}
	firstInFlight := make(chan struct{})
	cache.onFirstPull = func() {
		cancel()
		close(firstInFlight)
	}

	StartImagePrewarm(ctx, ImagePrewarmConfig{
		Refs: func() []string {
			return []string{cache.block, "ghcr.io/boxlite-ai/boxlite-agent-node:v0.1.0"}
		},
		Cache:       cache,
		WaitForRefs: time.Second,
		MaxJitter:   time.Millisecond,
		PullTimeout: time.Minute,
		Log:         slog.New(slog.NewTextHandler(io.Discard, nil)),
	})

	<-firstInFlight
	// Give the loop a moment to observe the cancellation and wind down.
	time.Sleep(50 * time.Millisecond)
	if got := cache.pulledRefs(); len(got) != 1 || got[0] != cache.block {
		t.Fatalf("pulls = %v, want only the in-flight ref before cancellation ended the run", got)
	}
}

// A cancel landing between two pulls must not start the next native
// download: the loop re-checks the caller's context before every pull.
func TestImagePrewarmDoesNotPullAfterCancelBetweenPulls(t *testing.T) {
	ctx, cancel := context.WithCancel(t.Context())
	defer cancel()
	cache := &cancellingCache{}
	firstDone := make(chan struct{})
	cache.onAfterPull = func() {
		cancel()
		close(firstDone)
	}

	StartImagePrewarm(ctx, ImagePrewarmConfig{
		Refs: func() []string {
			return []string{
				"ghcr.io/boxlite-ai/boxlite-agent-base:v0.1.0",
				"ghcr.io/boxlite-ai/boxlite-agent-node:v0.1.0",
			}
		},
		Cache:       cache,
		WaitForRefs: time.Second,
		MaxJitter:   time.Millisecond,
		PullTimeout: time.Minute,
		Log:         slog.New(slog.NewTextHandler(io.Discard, nil)),
	})

	<-firstDone
	// Give the loop a moment to reach (or correctly skip) the next ref.
	time.Sleep(50 * time.Millisecond)
	if got := cache.doomedRefs(); len(got) != 0 {
		t.Fatalf("pulls started after cancellation = %v, want none", got)
	}
}

// A pull that exceeds its deadline gives up on waiting and moves to the next
// ref — the fake blocks until its context is cancelled, which is exactly what
// the deadline does, and the run continues instead of wedging.
func TestImagePrewarmContinuesPastATimedOutPull(t *testing.T) {
	refs := []string{"slow", "fast"}
	var pulled []string
	var mu sync.Mutex
	cache := slowThenCache{refs: refs, onPull: func(ref string) {
		mu.Lock()
		pulled = append(pulled, ref)
		mu.Unlock()
	}}

	StartImagePrewarm(t.Context(), ImagePrewarmConfig{
		Refs:        func() []string { return refs },
		Cache:       cache,
		WaitForRefs: time.Second,
		MaxJitter:   time.Millisecond,
		PullTimeout: 50 * time.Millisecond,
		Log:         slog.New(slog.NewTextHandler(io.Discard, nil)),
	})

	deadline := time.Now().Add(5 * time.Second)
	for time.Now().Before(deadline) {
		mu.Lock()
		count := len(pulled)
		mu.Unlock()
		if count == len(refs)-1 {
			mu.Lock()
			defer mu.Unlock()
			if pulled[0] != "fast" {
				t.Fatalf("pulls = %v, want the second ref pulled after the first timed out", pulled)
			}
			return
		}
		time.Sleep(10 * time.Millisecond)
	}
	mu.Lock()
	defer mu.Unlock()
	t.Fatalf("pulls = %v, want the loop to move on to 'fast' after the first pull timed out", pulled)
}

// The defaults are production behavior, not an implementation detail: a typo
// in one of them (45 minutes instead of 45 seconds) should fail this test.
func TestImagePrewarmDefaults(t *testing.T) {
	if defaultPrewarmWaitForRefs != 90*time.Second {
		t.Errorf("defaultPrewarmWaitForRefs = %s, want 90s", defaultPrewarmWaitForRefs)
	}
	if defaultPrewarmMaxJitter != 45*time.Second {
		t.Errorf("defaultPrewarmMaxJitter = %s, want 45s", defaultPrewarmMaxJitter)
	}
	if defaultPrewarmPullTimeout != 10*time.Minute {
		t.Errorf("defaultPrewarmPullTimeout = %s, want 10m", defaultPrewarmPullTimeout)
	}
}

// slowThenCache fails the first ref by blocking until its pull context is
// cancelled (what a deadline expiry does), then serves the rest instantly.
type slowThenCache struct {
	refs   []string
	onPull func(string)
}

func (c slowThenCache) PullImage(ctx context.Context, ref string) (string, error) {
	if ref == c.refs[0] {
		<-ctx.Done()
		return "", ctx.Err()
	}
	c.onPull(ref)
	return "sha256:9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08", nil
}

// blockingCache records every PullImage in call order and blocks the block
// ref until its pull context is cancelled, invoking onFirstPull just before
// blocking.
type blockingCache struct {
	onFirstPull func()
	block       string
	mu          sync.Mutex
	pulls       []string
}

func (c *blockingCache) PullImage(ctx context.Context, ref string) (string, error) {
	c.mu.Lock()
	c.pulls = append(c.pulls, ref)
	c.mu.Unlock()
	if ref == c.block {
		if c.onFirstPull != nil {
			c.onFirstPull()
		}
		<-ctx.Done()
		return "", ctx.Err()
	}
	return fakePrewarmDigest, nil
}

func (c *blockingCache) pulledRefs() []string {
	c.mu.Lock()
	defer c.mu.Unlock()
	return append([]string(nil), c.pulls...)
}

// cancellingCache records every PullImage in call order and flags a pull
// entered with an already-cancelled context as doomed — the wasted native
// download the loop-start guard exists to prevent.
type cancellingCache struct {
	onAfterPull func()
	mu          sync.Mutex
	pulled      []string
	doomed      []string
}

func (c *cancellingCache) PullImage(ctx context.Context, ref string) (string, error) {
	c.mu.Lock()
	if ctx.Err() != nil {
		c.doomed = append(c.doomed, ref)
		c.mu.Unlock()
		return "", ctx.Err()
	}
	c.pulled = append(c.pulled, ref)
	c.mu.Unlock()
	if c.onAfterPull != nil {
		c.onAfterPull()
	}
	return fakePrewarmDigest, nil
}

func (c *cancellingCache) doomedRefs() []string {
	c.mu.Lock()
	defer c.mu.Unlock()
	return append([]string(nil), c.doomed...)
}
