// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package common

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io/fs"
	"net/http"
	"net/http/httptest"
	"syscall"
	"testing"

	sdkboxlite "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/containerd/errdefs"
	"github.com/gin-gonic/gin"
)

func TestErrorCodeProvenance(t *testing.T) {
	unknown := errors.New("failed to start the vm")
	if got := FormatRecoverableError(unknown); got != unknown {
		t.Fatalf("unclassified error must pass through unchanged, got %q", got)
	}

	// The same disk-full message can describe either the box or the runner.
	boxDisk := &sdkboxlite.Error{Code: sdkboxlite.ErrResourceExhausted, Message: "write /data/file: no space left on device"}
	runnerDisk := &fs.PathError{Op: "create", Path: "/var/lib/boxlite/box-1/rootfs", Err: syscall.ENOSPC}
	for _, tt := range []struct {
		err         error
		code        string
		recoverable bool
	}{
		{boxDisk, "resource_exhausted", true},
		{&sdkboxlite.Error{Code: sdkboxlite.ErrResourceExhausted, Message: "image registry rate limit reached"}, "resource_exhausted", false},
		{&sdkboxlite.Error{Code: sdkboxlite.ErrEngine, Message: "guest readiness timed out"}, "engine_unavailable", false},
		{ErrBoxMissing, "engine_unavailable", false},
		{errors.New("write /data/file: disk quota exceeded"), "resource_exhausted", true},
		{runnerDisk, "engine_unavailable", true},
		{&sdkboxlite.Error{Code: sdkboxlite.ErrInvalidState, Message: "box is already started"}, "invalid_state", false},
		{&sdkboxlite.Error{Code: sdkboxlite.ErrInvalidArgument, Message: "cpu quota must be positive"}, "invalid_argument", false},
		{fmt.Errorf("invalid box id %q: %w", "../esc", errdefs.ErrInvalidArgument), "invalid_argument", false},
		{fmt.Errorf("checkpoint journal unfinished: %w", errdefs.ErrConflict), "invalid_state", false},
		{sdkboxlite.ErrRuntimeClosed, "engine_unavailable", false},
		{fmt.Errorf("start box box-1: %w", context.DeadlineExceeded), "engine_unavailable", false},
	} {
		reported := FormatRecoverableError(tt.err)
		var envelope map[string]any
		if err := json.Unmarshal([]byte(reported.Error()), &envelope); err != nil {
			t.Fatalf("invalid job error %q: %v", reported, err)
		}
		marker, reportedRecovery := envelope["recoverable"]
		if reportedRecovery != tt.recoverable || (reportedRecovery && marker != true) ||
			envelope["code"] != tt.code || envelope["errorReason"] != tt.err.Error() {
			t.Errorf("%v: want code %q, recoverable %t and original reason, got %s", tt.err, tt.code, tt.recoverable, reported)
		}
	}
}

func TestHandlePossibleDockerErrorPrefersTypedErrors(t *testing.T) {
	ctx, _ := gin.CreateTestContext(httptest.NewRecorder())
	ctx.Request = httptest.NewRequest(http.MethodPost, "/boxes/box/start", nil)

	for _, tt := range []struct {
		err    error
		status int
		code   string
	}{
		{&sdkboxlite.Error{Code: sdkboxlite.ErrEngine, Message: "guest readiness timed out"}, http.StatusServiceUnavailable, CodeEngineUnavailable},
		{&sdkboxlite.Error{Code: sdkboxlite.ErrStorage, Message: "pull failed: unauthorized"}, http.StatusInternalServerError, "internal"},
		{errdefs.ErrUnauthenticated, http.StatusUnauthorized, "unauthenticated"},
	} {
		got := HandlePossibleDockerError(ctx, tt.err)
		if got.StatusCode != tt.status || got.Code != tt.code {
			t.Errorf("%v: got (%d, %q), want (%d, %q)", tt.err, got.StatusCode, got.Code, tt.status, tt.code)
		}
	}
}
