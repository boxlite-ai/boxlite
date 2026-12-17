// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0-only

// Package testutil provides fixtures for runner tests.
package testutil

import (
	"errors"
	"log/slog"
	"os"
	"testing"

	sdk "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/pkg/boxlite"
)

// NewLocalClient returns a test-owned client. The caller controls when it closes.
func NewLocalClient(t *testing.T) *boxlite.Client {
	t.Helper()
	c, err := boxlite.NewClient(t.Context(), boxlite.ClientConfig{
		HomeDir: t.TempDir(), Logger: slog.New(slog.DiscardHandler),
	})
	if err != nil {
		var native *sdk.Error
		if errors.As(err, &native) && native.Code == sdk.ErrUnsupported && os.Getenv("BOXLITE_REQUIRE_NESTED_RUNTIME_TESTS") != "1" {
			t.Skipf("local virtualization unavailable: %v", err)
		}
		t.Fatal(err)
	}
	return c
}
