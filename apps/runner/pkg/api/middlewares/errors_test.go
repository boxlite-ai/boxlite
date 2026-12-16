// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package middlewares

import (
	"encoding/json"
	"errors"
	"net/http"
	"net/http/httptest"
	"syscall"
	"testing"

	sdk "github.com/boxlite-ai/boxlite/sdks/go"
	commonerrors "github.com/boxlite-ai/common-go/pkg/errors"
	"github.com/boxlite-ai/runner/internal/constants"
	"github.com/boxlite-ai/runner/pkg/common"
	"github.com/containerd/errdefs"
	"github.com/gin-gonic/gin"
)

func TestRunnerErrorResponses(t *testing.T) {
	engine := &sdk.Error{Code: sdk.ErrEngine, Message: "engine unavailable"}
	for _, tc := range []struct {
		err           error
		status        int
		code, message string
	}{
		{engine, 503, "engine_unavailable", engine.Error()},
		{sdk.ErrRuntimeClosed, 503, "upstream_unavailable", sdk.ErrRuntimeClosed.Error()},
		{errors.New("registry unauthorized"), 401, "unauthenticated", "unauthorized: registry unauthorized"},
		{errdefs.ErrConflict.WithMessage("busy"), 409, "invalid_state", "conflict: busy"},
		{errdefs.ErrInvalidArgument.WithMessage("quota"), 400, "invalid_argument", "bad request: quota"},
		{errdefs.ErrNotImplemented.WithMessage("unsupported"), 501, "unsupported", "unsupported"},
		{errdefs.ErrNotFound.WithMessage("missing"), 404, "not_found", "not found: missing"},
		{errdefs.ErrInternal.WithMessage("exec: unable to find user guest: no matching entries"), 400, "invalid_argument", "bad request: unable to find user guest"},
		{errdefs.ErrInternal.WithMessage("unable to find user"), 400, "invalid_argument", "unable to find user"},
		{errdefs.ErrInternal.WithMessage("runtime offline"), 500, "internal", "runtime offline"},
		{errors.New("write: Disk Quota Exceeded"), 400, "BAD_REQUEST", `{"errorReason":"write: Disk Quota Exceeded - you may attempt a recovery action","recoverable":true}`},
	} {
		t.Run(tc.err.Error(), func(t *testing.T) {
			r := gin.New()
			r.Use(commonerrors.NewErrorMiddleware(common.HandlePossibleDockerError), RecoverableErrorsMiddleware())
			r.POST("/info", func(c *gin.Context) { c.Error(tc.err) })
			w := httptest.NewRecorder()
			r.ServeHTTP(w, httptest.NewRequest(http.MethodPost, "/info", nil))
			var got commonerrors.ErrorResponse
			if err := json.Unmarshal(w.Body.Bytes(), &got); err != nil {
				t.Fatal(err)
			}
			if w.Code != tc.status || got.Code != tc.code || got.Message != tc.message || got.Method != "POST" || got.Path != "/info" {
				t.Errorf("unexpected response: %d %s", w.Code, w.Body)
			}
		})
	}
}

func TestLifecycleCapacityFailures(t *testing.T) {
	for _, tc := range []struct {
		err         error
		status      int
		code, retry string
	}{
		{syscall.ENOSPC, 503, "upstream_unavailable", "5"},
		{errors.New("disk quota exceeded"), 429, "resource_exhausted", ""},
		{common.ErrBoxMissing, 404, "not_found", ""},
	} {
		r := gin.New()
		r.Use(commonerrors.NewErrorMiddleware(common.HandlePossibleDockerError), RecoverableErrorsMiddleware())
		r.POST("/boxes/:id/start", func(c *gin.Context) { c.Error(tc.err) })
		w := httptest.NewRecorder()
		r.ServeHTTP(w, httptest.NewRequest("POST", "/boxes/demo/start", nil))
		var got commonerrors.ErrorResponse
		if err := json.Unmarshal(w.Body.Bytes(), &got); err != nil || w.Code != tc.status || got.Code != tc.code || w.Header().Get("Retry-After") != tc.retry {
			t.Errorf("%v: %d %v %s", tc.err, w.Code, w.Header(), w.Body)
		}
	}
}

func TestRunnerAuthorizationPrecedence(t *testing.T) {
	r := gin.New()
	r.Use(commonerrors.NewErrorMiddleware(common.HandlePossibleDockerError), AuthMiddleware("valid"))
	r.GET("/info", func(c *gin.Context) {
		if c.GetHeader(constants.BOXLITE_AUTHORIZATION_HEADER) != "" {
			t.Error("runner token leaked to downstream handler")
		}
		c.Status(http.StatusNoContent)
	})
	for _, tc := range []struct {
		standard, runner string
		status           int
	}{
		{"", "", 401}, {"Basic valid", "", 401}, {"Bearer valid", "Bearer wrong", 401},
		{"Bearer valid", "", 204}, {"Bearer wrong", "Bearer valid", 204},
	} {
		req := httptest.NewRequest(http.MethodGet, "/info", nil)
		req.Header.Set(constants.AUTHORIZATION_HEADER, tc.standard)
		req.Header.Set(constants.BOXLITE_AUTHORIZATION_HEADER, tc.runner)
		w := httptest.NewRecorder()
		r.ServeHTTP(w, req)
		if w.Code != tc.status {
			t.Errorf("headers %q / %q: got %d, want %d", tc.standard, tc.runner, w.Code, tc.status)
		}
	}
}
