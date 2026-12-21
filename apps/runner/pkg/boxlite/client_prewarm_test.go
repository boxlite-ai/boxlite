// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0-only

package boxlite_test

import (
	"context"
	"testing"

	"github.com/boxlite-ai/runner/internal/testutil"
)

// PullImage is the prewarm's pull seam. The native pull decides the outcome,
// so these pin only the wrapper's contract: a ref the runtime cannot parse
// fails the pull instead of being swallowed, and a pull against a closed
// runtime surfaces the runtime's own error.
func TestClientPullImageSurfacesRuntimeAndRefErrors(t *testing.T) {
	client := testutil.NewLocalClient(t)
	if _, err := client.PullImage(context.Background(), "definitely not a valid ref!!"); err == nil {
		t.Fatal("an unparseable ref must fail the pull")
	}

	client.Close()
	if _, err := client.PullImage(context.Background(), "ghcr.io/boxlite-ai/boxlite-agent-base:v0.1.0"); err == nil {
		t.Fatal("a pull against a closed runtime must fail")
	}
}
