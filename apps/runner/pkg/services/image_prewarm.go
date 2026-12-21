// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package services

import (
	"context"
	"log/slog"
	"math/rand/v2"
	"time"

	blclient "github.com/boxlite-ai/runner/pkg/boxlite"
)

// Startup prewarm pulls the control plane's curated images into the local
// runtime cache while the runner is idle, so an autoscaled runner's first
// burst of boxes does not pay the layer downloads inside their TTI. It is the
// byte half of the pin story: the Redis pin (written from a real box's create
// completion) already removes the registry manifest check, and this turns the
// first boxes' layer traffic into a cache hit.
//
// A box create arriving while the prewarm is still downloading a tag ref
// pays the layer fetch again: the prewarm pulls through the runtime's
// cache-first entry, the create path through its registry-fallback entry,
// and the two do not share an in-flight download. This is accepted —
// unifying the entries would couple prewarm to the create flow for a
// benefit limited to the startup burst, and concurrent downloads stage to
// separate files and commit atomically, so the cache stays consistent.
//
// The list comes from the healthcheck answer, not from local configuration —
// the control plane owns the effective set, so a runner can never prewarm a
// ref its deployment stopped serving. Failure is quiet by design: the first
// real box pulls whatever is missing anyway, and a pin then records the build
// for the runners that did succeed.
type ImageCacheBackend interface {
	PullImage(ctx context.Context, ref string) (string, error)
}

type ImagePrewarmConfig struct {
	// Refs answers with the latest curated list the control plane handed back,
	// or nil before the first answer arrived. Called once per second until it
	// yields something or WaitForRefs elapses.
	Refs func() []string
	// Cache is the runtime to pull into.
	Cache ImageCacheBackend
	Log   *slog.Logger
	// WaitForRefs bounds the wait for the first list (default 90s); elapsing
	// with an empty list ends the prewarm quietly.
	WaitForRefs time.Duration
	// MaxJitter spreads a fleet-wide restart's pulls over time (default 45s).
	MaxJitter time.Duration
	// PullTimeout bounds how long the prewarm waits for one image pull
	// (default 10m; curated layers can be large and a cold scratch disk is
	// slow). Expiry gives up on waiting, not on the download itself: the
	// context never reaches the native pull, so the download keeps running
	// and its layers still land in the cache — a timed-out ref is at worst
	// slower than hoped, never lost. One consequence: the sequential-pull
	// bound holds only while no wait times out, since timed-out downloads
	// keep running alongside the later refs.
	PullTimeout time.Duration
}

const (
	defaultPrewarmWaitForRefs = 90 * time.Second
	defaultPrewarmMaxJitter   = 45 * time.Second
	defaultPrewarmPullTimeout = 10 * time.Minute
	refPollInterval           = time.Second
)

// StartImagePrewarm launches the background prewarm and returns immediately.
// Nothing here joins the runner's startup critical path: every step runs in
// the goroutine, and every failure is logged and swallowed — the next real
// box's create pulls whatever this missed.
func StartImagePrewarm(ctx context.Context, cfg ImagePrewarmConfig) {
	log := cfg.Log
	if log == nil {
		log = slog.Default()
	}
	waitForRefs := cfg.WaitForRefs
	if waitForRefs <= 0 {
		waitForRefs = defaultPrewarmWaitForRefs
	}
	maxJitter := cfg.MaxJitter
	if maxJitter <= 0 {
		maxJitter = defaultPrewarmMaxJitter
	}
	pullTimeout := cfg.PullTimeout
	if pullTimeout <= 0 {
		pullTimeout = defaultPrewarmPullTimeout
	}

	go func() {
		startedAt := time.Now()
		deadline := time.After(waitForRefs)
		var refs []string
		for {
			if refs = cfg.Refs(); len(refs) > 0 {
				break
			}
			select {
			case <-ctx.Done():
				return
			case <-deadline:
				log.InfoContext(ctx, "No curated image list received; skipping startup image prewarm", "waited", time.Since(startedAt).Round(time.Second))
				return
			case <-time.After(refPollInterval):
			}
		}

		// Spread a fleet-wide restart's pulls over the jitter window instead of
		// aiming every runner at the registry in the same second.
		jitter := time.Duration(rand.Int64N(int64(maxJitter)))
		select {
		case <-ctx.Done():
			return
		case <-time.After(jitter):
		}
		if ctx.Err() != nil {
			return
		}

		pulled := 0
		for _, ref := range refs {
			// The native pull never sees this context, so a pull started here
			// runs to completion even though the caller has stopped waiting.
			if ctx.Err() != nil {
				return
			}
			pullCtx, cancel := context.WithTimeout(ctx, pullTimeout)
			digest, err := cfg.Cache.PullImage(pullCtx, ref)
			cancel()
			if err != nil {
				if ctx.Err() != nil {
					return
				}
				log.WarnContext(ctx, "Startup image prewarm pull failed", "ref", ref, "error", err)
				continue
			}
			pulled++
			log.InfoContext(ctx, "Startup image prewarm pulled", "ref", ref, "digest", digest)
		}
		log.InfoContext(ctx, "Startup image prewarm finished", "pulled", pulled, "refs", len(refs))
	}()
}

// The prewarm consumes any backend exposing PullImage; the blclient wrapper is
// the production implementation.
var _ ImageCacheBackend = (*blclient.Client)(nil)
