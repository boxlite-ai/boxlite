package middlewares

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"strconv"
	"syscall"
	"testing"

	sdkboxlite "github.com/boxlite-ai/boxlite/sdks/go"
	common_errors "github.com/boxlite-ai/common-go/pkg/errors"
	"github.com/boxlite-ai/runner/pkg/common"
	"github.com/containerd/errdefs"
	"github.com/gin-gonic/gin"
)

func checkRunnerError(t *testing.T, req *http.Request, status int, code string, handlers ...gin.HandlerFunc) http.Header {
	t.Helper()
	router := gin.New()
	router.Use(common_errors.NewErrorMiddleware(common.HandlePossibleDockerError))
	router.Handle(req.Method, req.URL.Path, handlers...)
	w := httptest.NewRecorder()
	router.ServeHTTP(w, req)
	var body common_errors.ErrorResponse
	if err := json.Unmarshal(w.Body.Bytes(), &body); err != nil || w.Code != status || body.Code != code {
		t.Fatalf("want HTTP %d %s, got %d %s (%v)", status, code, w.Code, w.Body, err)
	}
	return w.Header()
}

func TestLifecycleTypedFailures(t *testing.T) {
	for _, tc := range []struct {
		err        error
		status     int
		code       string
		retryAfter bool
	}{
		{syscall.ENOSPC, 503, "upstream_unavailable", true},
		{&sdkboxlite.Error{Code: sdkboxlite.ErrEngine, Message: "guest readiness timed out"}, 503, "upstream_unavailable", true},
		{common.ErrBoxMissing, 404, "not_found", false},
		{&sdkboxlite.Error{Code: sdkboxlite.ErrResourceExhausted, Message: "write /data: no space left on device"}, 429, "resource_exhausted", false},
		{&sdkboxlite.Error{Code: sdkboxlite.ErrResourceExhausted, Message: "image registry rate limit reached"}, 429, "resource_exhausted", false},
		{&sdkboxlite.Error{Code: sdkboxlite.ErrInvalidState}, 409, "invalid_state", false},
		{&sdkboxlite.Error{Code: sdkboxlite.ErrInvalidArgument}, 400, "invalid_argument", false},
		{&sdkboxlite.Error{Code: sdkboxlite.ErrNotFound}, 404, "not_found", false},
	} {
		req := httptest.NewRequest(http.MethodPost, "/boxes/box/recover", nil)
		header := checkRunnerError(t, req, tc.status, tc.code, RecoverableErrorsMiddleware(), func(ctx *gin.Context) {
			_ = ctx.Error(fmt.Errorf("recover: %w", tc.err))
		})
		if tc.retryAfter {
			if seconds, err := strconv.Atoi(header.Get("Retry-After")); err != nil || seconds <= 0 {
				t.Fatalf("expected positive Retry-After, got %q", header.Get("Retry-After"))
			}
		}
	}
}

func TestRunnerFallbackCodes(t *testing.T) {
	req := httptest.NewRequest(http.MethodPost, "/boxes", nil)
	checkRunnerError(t, req, 400, "invalid_argument", func(c *gin.Context) { _ = c.Error(common_errors.NewInvalidBodyRequestError(io.EOF)) })
	checkRunnerError(t, req, 501, "unsupported", func(c *gin.Context) { _ = c.Error(errdefs.ErrNotImplemented) })
}

func TestRunnerCredentialRefusals(t *testing.T) {
	for _, tc := range []struct{ name, configured, presented string }{
		{"stale key", "runner-key", "Bearer stale-key"},
		{"missing header", "runner-key", ""},
		{"malformed header", "runner-key", "runner-key"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			req := httptest.NewRequest(http.MethodGet, "/v1/boxes/box/executions/execution/attach", nil)
			req.Header.Set("Authorization", tc.presented)
			var recorded error
			header := checkRunnerError(t, req, 401, "unauthenticated", func(ctx *gin.Context) {
				AuthMiddleware(tc.configured)(ctx)
				if last := ctx.Errors.Last(); last != nil {
					recorded = last.Err
				}
			}, func(ctx *gin.Context) { ctx.Status(http.StatusNoContent) })
			var unauthorized *common_errors.UnauthorizedError
			if !errors.As(recorded, &unauthorized) {
				t.Fatalf("expected *common_errors.UnauthorizedError in ctx.Errors, got %T (%v)", recorded, recorded)
			}
			if got := header.Get("X-BoxLite-Error-Code"); got != "upstream_unavailable" {
				t.Fatalf("expected platform cause header upstream_unavailable, got %q", got)
			}
		})
	}
}

func TestRecoveryOutsideLifecycleLeavesFallbackIntact(t *testing.T) {
	for _, path := range []string{"/info", "/internal/jobs/job/direct-create"} {
		req := httptest.NewRequest(http.MethodGet, path, nil)
		checkRunnerError(t, req, 500, "internal", RecoverableErrorsMiddleware(), func(ctx *gin.Context) {
			_ = ctx.Error(context.DeadlineExceeded)
		})
		checkRunnerError(t, req, 400, "BAD_REQUEST", RecoverableErrorsMiddleware(), func(ctx *gin.Context) {
			_ = ctx.Error(syscall.ENOSPC)
		})
	}
}
