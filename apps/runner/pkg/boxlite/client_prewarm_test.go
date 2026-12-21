// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0-only

package boxlite

import (
	"context"
	"testing"
)

// PullImage is the prewarm's pull seam. The native pull decides the outcome,
// so this pins the wrapper's contract on a zero-value client: the runtime
// handle is absent, Images() fails, and the wrapper surfaces that error
// instead of swallowing it. It runs everywhere — no virtualization required —
// unlike the runtime-backed suites, which skip on virtualization-less CI
// runners.
func TestClientPullImageSurfacesRuntimeError(t *testing.T) {
	client := &Client{}
	if _, err := client.PullImage(context.Background(), "ghcr.io/boxlite-ai/boxlite-agent-base:v0.1.0"); err == nil {
		t.Fatal("a pull against a runtime-less client must fail")
	}
}
