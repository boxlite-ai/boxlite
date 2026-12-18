// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package common

import (
	"encoding/json"
	"errors"
	"fmt"
	"syscall"
	"testing"

	sdk "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/pkg/models"
	"github.com/containerd/errdefs"
)

func TestJobFailureClassification(t *testing.T) {
	if got := FailureCode(nil); got != "" {
		t.Fatalf("success classified as %q", got)
	}
	for _, tc := range []struct {
		err  error
		code string
	}{
		{errdefs.ErrInvalidArgument, "invalid_argument"},
		{errdefs.ErrConflict, "invalid_state"},
		{sdk.ErrRuntimeClosed, "engine_unavailable"},
		{&sdk.Error{Code: sdk.ErrEngine}, "engine_unavailable"},
		{&sdk.Error{Code: sdk.ErrStorage, Message: "write: " + syscall.ENOSPC.Error()}, "engine_unavailable"},
		{&sdk.Error{Code: sdk.ErrResourceExhausted}, "resource_exhausted"},
		{&sdk.Error{Code: sdk.ErrStorage, Message: "disk quota exceeded"}, "resource_exhausted"},
	} {
		err := fmt.Errorf("start: %w", tc.err)
		if got := FailureCode(err); got != tc.code {
			t.Errorf("%v classified as %q, want %q", err, got, tc.code)
		}
	}
}

func TestFormatRecoverableError(t *testing.T) {
	for _, message := range []string{"", "permission denied"} {
		err := errors.New(message)
		if FormatRecoverableError(err) != err {
			t.Errorf("non-recoverable error %q lost its identity", message)
		}
	}
	for _, message := range []string{`write "file": No Space Left On Device`, "storage limit reached", "disk quota exceeded"} {
		if got := DeduceRecoveryType(message); got != models.RecoveryTypeStorageExpansion {
			t.Errorf("%q: recovery type = %v", message, got)
		}
		var got struct {
			Recoverable bool
			ErrorReason string
		}
		formatted := FormatRecoverableError(errors.New(message))
		if err := json.Unmarshal([]byte(formatted.Error()), &got); err != nil || !got.Recoverable || got.ErrorReason != message {
			t.Errorf("%q: got %v", message, formatted)
		}
	}
}
