// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0-only

package services

import (
	"log/slog"
	"testing"

	"github.com/boxlite-ai/runner/internal/testutil"
	"github.com/boxlite-ai/runner/pkg/models/enums"
)

func TestGetBoxInfoDistinguishesMissingBoxFromUnavailableRuntime(t *testing.T) {
	client := testutil.NewLocalClient(t)
	s := NewBoxService(slog.New(slog.DiscardHandler), client)
	info, err := s.GetBoxInfo(t.Context(), "missing")
	if closeErr := client.Close(); closeErr != nil {
		t.Fatal(closeErr)
	}
	if err != nil || info == nil || info.BoxState != enums.BoxStateUnknown {
		t.Fatalf("missing box: info=%+v err=%v", info, err)
	}
	if info, err := s.GetBoxInfo(t.Context(), "missing"); err == nil || info != nil {
		t.Fatalf("closed runtime: info=%+v err=%v", info, err)
	}
}
