// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package common

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"github.com/containerd/errdefs"
	"io/fs"
	"syscall"
	"testing"

	sdkboxlite "github.com/boxlite-ai/boxlite/sdks/go"
)

// A box job's failure reaches the control plane as text. The code it travels
// with is what the next request for the box is answered with, so each cause is
// pinned to the code its row names.
func TestErrorCodeProvenance(t *testing.T) {
	tests := []struct {
		name            string
		err             error
		wantCode        string
		wantRecoverable bool
	}{
		{
			name:            "R012: the box's own disk is full",
			err:             &sdkboxlite.Error{Code: sdkboxlite.ErrResourceExhausted, Message: "write /data/file: no space left on device"},
			wantCode:        "resource_exhausted",
			wantRecoverable: true,
		},
		{
			name:            "R012: a quota the runtime names in words",
			err:             errors.New("write /data/file: disk quota exceeded"),
			wantCode:        "resource_exhausted",
			wantRecoverable: true,
		},
		{
			name:     "R011: a write the runner itself made ran out of space",
			err:      &fs.PathError{Op: "create", Path: "/var/lib/boxlite/box-1/rootfs", Err: syscall.ENOSPC},
			wantCode: "engine_unavailable",
		},
		{
			name:     "R015: the box is in a state the caller must resolve",
			err:      &sdkboxlite.Error{Code: sdkboxlite.ErrInvalidState, Message: "box is already started"},
			wantCode: "invalid_state",
		},
		{
			name:     "R015: the caller passed a value the runtime refuses",
			err:      &sdkboxlite.Error{Code: sdkboxlite.ErrInvalidArgument, Message: "cpu quota must be positive"},
			wantCode: "invalid_argument",
		},
		{
			name:     "R015: a value the runner itself refuses",
			err:      fmt.Errorf("invalid box id %q: %w", "../esc", errdefs.ErrInvalidArgument),
			wantCode: "invalid_argument",
		},
		{
			name:     "R015: a checkpoint operation still holds the box",
			err:      fmt.Errorf("checkpoint journal unfinished: %w", errdefs.ErrConflict),
			wantCode: "invalid_state",
		},
		{
			name:     "R068: the runtime closed under the job",
			err:      sdkboxlite.ErrRuntimeClosed,
			wantCode: "engine_unavailable",
		},
		{
			name:     "R164: the job ran out of time",
			err:      fmt.Errorf("start box box-1: %w", context.DeadlineExceeded),
			wantCode: "engine_unavailable",
		},
		{
			name: "a failure nothing classifies",
			err:  errors.New("failed to start the vm"),
		},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			reported := FormatRecoverableError(tt.err)
			if tt.wantCode == "" {
				if reported != tt.err {
					t.Fatalf("a failure that carries no code is passed on as it came, got %q", reported)
				}
				return
			}

			var envelope map[string]any
			if err := json.Unmarshal([]byte(reported.Error()), &envelope); err != nil {
				t.Fatalf("the failure is not reported in the control plane's envelope: %v (%q)", err, reported)
			}
			if envelope["code"] != tt.wantCode {
				t.Errorf("code = %v, want %q", envelope["code"], tt.wantCode)
			}
			if envelope["recoverable"] != tt.wantRecoverable {
				t.Errorf("recoverable = %v, want %v", envelope["recoverable"], tt.wantRecoverable)
			}
			if envelope["errorReason"] != tt.err.Error() {
				t.Errorf("errorReason = %v, want the runtime's words %q", envelope["errorReason"], tt.err.Error())
			}
		})
	}
}
