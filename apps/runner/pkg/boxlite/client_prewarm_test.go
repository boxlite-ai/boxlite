// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0-only

package boxlite

import (
	"context"
	"testing"

	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
)

// PullImage is the prewarm's pull seam. The native pull decides the outcome,
// so these pin the wrapper's contract on clients that cannot reach a real
// runtime — they run everywhere, no virtualization required, unlike the
// runtime-backed suites that skip on virtualization-less CI runners: a
// zero-value client has no runtime handle at all, and a client holding a
// zero runtime fails at the Images() cgo boundary, which validates the null
// handle.
func TestClientPullImageSurfacesRuntimeErrors(t *testing.T) {
	if _, err := (&Client{}).PullImage(context.Background(), "ghcr.io/boxlite-ai/boxlite-agent-base:v0.1.0"); err == nil {
		t.Fatal("a pull on a client without a runtime must fail")
	}
	if _, err := (&Client{runtime: &boxlite.Runtime{}}).PullImage(context.Background(), "ghcr.io/boxlite-ai/boxlite-agent-base:v0.1.0"); err == nil {
		t.Fatal("a pull whose Images() call fails on a nil runtime handle must fail")
	}
}
