package middlewares

import (
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"strconv"
	"syscall"
	"testing"

	sdkboxlite "github.com/boxlite-ai/boxlite/sdks/go"
	common_errors "github.com/boxlite-ai/common-go/pkg/errors"
	"github.com/boxlite-ai/runner/pkg/common"
	"github.com/gin-gonic/gin"
)

func assertMiddlewareError(t *testing.T, w *httptest.ResponseRecorder, status int, code string) {
	t.Helper()
	var body common_errors.ErrorResponse
	if err := json.Unmarshal(w.Body.Bytes(), &body); err != nil {
		t.Fatalf("decode HTTP %d error: %v body=%s", w.Code, err, w.Body)
	}
	if w.Code != status || body.Code != code {
		t.Fatalf("got HTTP %d code %q, want HTTP %d code %q (body=%s)", w.Code, body.Code, status, code, w.Body)
	}
}

func runRecoveryFailure(t *testing.T, failure error) *httptest.ResponseRecorder {
	t.Helper()
	gin.SetMode(gin.TestMode)
	router := gin.New()
	router.Use(common_errors.NewErrorMiddleware(common.HandlePossibleDockerError))
	router.POST("/boxes/:boxId/recover", RecoverableErrorsMiddleware(), func(ctx *gin.Context) { _ = ctx.Error(failure) })
	w := httptest.NewRecorder()
	router.ServeHTTP(w, httptest.NewRequest(http.MethodPost, "/boxes/box/recover", nil))
	return w
}

func TestErrorCodeR011RecoverHostDiskExhaustion(t *testing.T) {
	w := runRecoveryFailure(t, fmt.Errorf("create mount record: %w", syscall.ENOSPC))
	assertMiddlewareError(t, w, http.StatusServiceUnavailable, "upstream_unavailable")
	if value, err := strconv.Atoi(w.Header().Get("Retry-After")); err != nil || value <= 0 {
		t.Fatalf("expected positive Retry-After, got %q", w.Header().Get("Retry-After"))
	}
}

func TestErrorCodeR012RecoverBoxQuota(t *testing.T) {
	w := runRecoveryFailure(t, &sdkboxlite.Error{Code: sdkboxlite.ErrResourceExhausted, Message: "Box disk quota exhausted"})
	assertMiddlewareError(t, w, http.StatusTooManyRequests, "resource_exhausted")
}

func TestErrorCodeR015LifecycleTypedFailures(t *testing.T) {
	for _, tc := range []struct {
		name, code  string
		runtimeCode sdkboxlite.ErrorCode
		status      int
	}{
		{"invalid state", "invalid_state", sdkboxlite.ErrInvalidState, http.StatusConflict},
		{"invalid argument", "invalid_argument", sdkboxlite.ErrInvalidArgument, http.StatusBadRequest},
		{"missing box", "not_found", sdkboxlite.ErrNotFound, http.StatusNotFound},
	} {
		t.Run(tc.name, func(t *testing.T) {
			gin.SetMode(gin.TestMode)
			router := gin.New()
			router.Use(common_errors.NewErrorMiddleware(common.HandlePossibleDockerError))
			router.POST("/boxes/:boxId/start", func(ctx *gin.Context) {
				_ = ctx.Error(fmt.Errorf("start: %w", &sdkboxlite.Error{Code: tc.runtimeCode, Message: tc.name}))
			})
			w := httptest.NewRecorder()
			router.ServeHTTP(w, httptest.NewRequest(http.MethodPost, "/boxes/box/start", nil))
			assertMiddlewareError(t, w, tc.status, tc.code)
		})
	}
}

// A refused Runner credential is reported as the 401 the Runner saw, with the handshake
// header naming the platform cause for a caller that may only receive the headers.
func assertRunnerAuthRefusal(t *testing.T, method, route, target, configuredToken, presentedAuth string, attach bool) {
	t.Helper()
	gin.SetMode(gin.TestMode)
	router := gin.New()
	router.Use(common_errors.NewErrorMiddleware(common.HandlePossibleDockerError))
	router.Handle(method, route, AuthMiddleware(configuredToken), func(ctx *gin.Context) { ctx.Status(http.StatusNoContent) })
	request := httptest.NewRequest(method, target, nil)
	request.Header.Set("Authorization", presentedAuth)
	if attach {
		request.Header.Set("Upgrade", "websocket")
		request.Header.Set("Connection", "Upgrade")
	}
	w := httptest.NewRecorder()
	router.ServeHTTP(w, request)
	assertMiddlewareError(t, w, http.StatusUnauthorized, "unauthenticated")
	if w.Header().Get("X-BoxLite-Error-Code") != "upstream_unavailable" {
		t.Fatalf("expected platform cause header upstream_unavailable, got %q", w.Header().Get("X-BoxLite-Error-Code"))
	}
}

func TestErrorCodeR065ExecRunnerCredentialMismatch(t *testing.T) {
	assertRunnerAuthRefusal(t, http.MethodPost, "/v1/boxes/:boxId/exec", "/v1/boxes/box/exec", "runner-key", "Bearer stale-key", false)
}

func TestErrorCodeR096AttachRunnerCredentialMismatch(t *testing.T) {
	assertRunnerAuthRefusal(t, http.MethodGet, "/v1/boxes/:boxId/executions/:execId/attach", "/v1/boxes/box/executions/execution/attach", "runner-key", "Bearer stale-key", true)
}

func TestErrorCodeR161LifecycleRunnerCredentialMisconfiguration(t *testing.T) {
	for _, tc := range []struct{ name, configured, presented string }{
		{"missing header", "runner-key", ""},
		{"malformed header", "runner-key", "runner-key"},
		{"missing runner key", "", "Bearer "},
	} {
		t.Run(tc.name, func(t *testing.T) {
			assertRunnerAuthRefusal(t, http.MethodPost, "/boxes/:boxId/recover", "/boxes/box/recover", tc.configured, tc.presented, false)
		})
	}
}
