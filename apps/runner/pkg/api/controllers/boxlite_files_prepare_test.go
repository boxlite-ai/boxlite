// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI

package controllers

import (
	"context"
	"errors"
	"testing"

	sdk "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/pkg/runner"
)

func TestBoxliteUploadBeforeRunnerInitialization(t *testing.T) {
	_, unavailable := runner.GetInstance(nil)
	if unavailable == nil {
		t.Skip("an integration test already initialized the runner")
	}
	target, err := PrepareBoxliteFileUpload(t.Context(), "box", "/workspace/out", true)
	if err == nil || err.Error() != unavailable.Error() {
		t.Fatalf("upload preparation error = %v, want %v", err, unavailable)
	}
	if target.copy != nil || target.checkLive != nil || target.lifetime != nil {
		t.Fatal("upload target returned without a runner")
	}
}

func TestBoxliteUploadPreservesInitialLookupFailure(t *testing.T) {
	// Only a box that disappears after binding should be reported as stopped.
	missing := &sdk.Error{Code: sdk.ErrNotFound, Message: "box not found"}
	box := &stubUploadBox{info: func(context.Context) (*sdk.BoxInfo, error) {
		return nil, missing
	}}
	target, err := bindBoxUploadTarget(t.Context(), box, t.Context(), "/workspace/out", false)
	if !errors.Is(err, missing) {
		t.Fatalf("initial lookup error = %v, want %v", err, missing)
	}
	if target.copy != nil || target.checkLive != nil || target.lifetime != nil {
		t.Fatal("upload target returned after failed lookup")
	}
}
