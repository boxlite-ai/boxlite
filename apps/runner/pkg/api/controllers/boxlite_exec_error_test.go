package controllers

import (
	"context"
	"errors"
	"fmt"
	"net/http"
	"net/http/httptest"
	"strconv"
	"strings"
	"syscall"
	"testing"

	sdkboxlite "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/pkg/boxlite"
	"github.com/gin-gonic/gin"
)

func TestErrorCodeR057AsyncStartClassifiesRuntimeRefusals(t *testing.T) {
	for _, tc := range []struct {
		name, errorType, code string
		runtimeCode           sdkboxlite.ErrorCode
		status                int
	}{
		{"unknown user", "InvalidArgumentError", "invalid_argument", sdkboxlite.ErrInvalidArgument, http.StatusBadRequest},
		{"invalid state", "InvalidStateError", "invalid_state", sdkboxlite.ErrInvalidState, http.StatusConflict},
		{"engine unavailable", "EngineError", "engine_unavailable", sdkboxlite.ErrEngine, http.StatusServiceUnavailable},
		{"internal", "InternalError", "internal", sdkboxlite.ErrInternal, http.StatusInternalServerError},
	} {
		t.Run(tc.name, func(t *testing.T) {
			w := runAsyncExecFailure(t, &sdkboxlite.Error{Code: tc.runtimeCode, Message: tc.name})
			assertErrorEnvelope(t, w, tc.status, tc.errorType, tc.code)
		})
	}
}

func runAsyncExecFailure(t *testing.T, err error) *httptest.ResponseRecorder {
	t.Helper()
	withSyncExecTestStubs(t, func(*gin.Context, string) (*sdkboxlite.Box, error) {
		return &sdkboxlite.Box{}, nil
	}, nil, func(context.Context, *sdkboxlite.Box, string, boxlite.StartOptions) (string, error) {
		return "", err
	})
	return runExecRequest(t, nil, `{"command":"echo"}`)
}

func TestErrorCodeR061AsyncExecInternalFailure(t *testing.T) {
	w := runAsyncExecFailure(t, errors.New("runner instance not initialized"))
	assertErrorEnvelope(t, w, http.StatusInternalServerError, "InternalError", "internal")
}

func TestErrorCodeR062MissingAssignedBox(t *testing.T) {
	withFreshExecManager(t)
	withSyncExecTestStubs(t, func(*gin.Context, string) (*sdkboxlite.Box, error) {
		return nil, &sdkboxlite.Error{Code: sdkboxlite.ErrNotFound, Message: "box not found"}
	}, nil, nil)
	for _, tc := range []struct {
		name string
		run  func() *httptest.ResponseRecorder
	}{
		{"async", func() *httptest.ResponseRecorder { return runExecRequest(t, nil, `{"command":"echo"}`) }},
		{"sync", func() *httptest.ResponseRecorder { return runExecRequest(t, nil, `{"command":"echo","sync":true}`) }},
		{"list", func() *httptest.ResponseRecorder {
			return runHandler(http.MethodGet, "/v1/boxes/:boxId/executions", "/v1/boxes/box/executions", nil, BoxliteListExecutions)
		}},
		{"status", func() *httptest.ResponseRecorder {
			return runHandler(http.MethodGet, "/v1/boxes/:boxId/executions/:execId", "/v1/boxes/box/executions/missing", nil, BoxliteGetExecution)
		}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			assertErrorEnvelope(t, tc.run(), http.StatusBadGateway, "UpstreamUnavailableError", "upstream_unavailable")
		})
	}
}

func TestErrorCodeR064KillInternalInvalidArgument(t *testing.T) {
	mgr := withFreshExecManager(t)
	seedManagedExec(mgr, "execution", &signalCapturingExec{killErr: &sdkboxlite.Error{
		Code: sdkboxlite.ErrInvalidArgument, Message: "invalid kill argument",
	}})
	w := runHandler(http.MethodDelete, "/v1/boxes/:boxId/executions/:execId", "/v1/boxes/box/executions/execution", nil, BoxliteExecKill)
	assertErrorEnvelope(t, w, http.StatusInternalServerError, "InternalError", "internal")
}

func TestErrorCodeR068RuntimeClosedDuringExec(t *testing.T) {
	for _, tc := range []struct {
		name, errorType, code string
		err                   error
		status                int
	}{
		{"runtime closed", "UpstreamUnavailableError", "upstream_unavailable", sdkboxlite.ErrRuntimeClosed, http.StatusServiceUnavailable},
		{"invalid state", "InvalidStateError", "invalid_state", &sdkboxlite.Error{Code: sdkboxlite.ErrInvalidState, Message: "cannot execute"}, http.StatusConflict},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Run("async", func(t *testing.T) {
				assertErrorEnvelope(t, runAsyncExecFailure(t, tc.err), tc.status, tc.errorType, tc.code)
			})
			t.Run("signal", func(t *testing.T) {
				assertErrorEnvelope(t, runSignalFailure(t, tc.err), tc.status, tc.errorType, tc.code)
			})
		})
	}
}

func runSignalFailure(t *testing.T, err error) *httptest.ResponseRecorder {
	t.Helper()
	mgr := withFreshExecManager(t)
	seedManagedExec(mgr, "execution", &signalCapturingExec{signalErr: err})
	return runHandler(http.MethodPost, "/v1/boxes/:boxId/executions/:execId/signal", "/v1/boxes/box/executions/execution/signal",
		strings.NewReader(`{"signal":15}`), BoxliteExecSignal)
}

func TestErrorCodeR069ExecDependencyUnavailable(t *testing.T) {
	for _, tc := range []struct {
		name, errorType, code string
		runtimeCode           sdkboxlite.ErrorCode
		status                int
	}{
		{"guest RPC", "UpstreamUnavailableError", "upstream_unavailable", sdkboxlite.ErrRpc, http.StatusServiceUnavailable},
		{"runtime internal", "InternalError", "internal", sdkboxlite.ErrInternal, http.StatusInternalServerError},
	} {
		t.Run(tc.name, func(t *testing.T) {
			w := runSignalFailure(t, &sdkboxlite.Error{Code: tc.runtimeCode, Message: tc.name})
			assertErrorEnvelope(t, w, tc.status, tc.errorType, tc.code)
		})
	}
}

func TestErrorCodeR070ExecControlDeadline(t *testing.T) {
	err := fmt.Errorf("guest request: %w", context.DeadlineExceeded)
	t.Run("signal", func(t *testing.T) {
		assertErrorEnvelope(t, runSignalFailure(t, err), http.StatusGatewayTimeout, "TimeoutError", "timeout")
	})
	t.Run("sync dependency", func(t *testing.T) {
		withSyncExecTestStubs(t, func(*gin.Context, string) (*sdkboxlite.Box, error) {
			return &sdkboxlite.Box{}, nil
		}, func(context.Context, *sdkboxlite.Cmd) (*sdkboxlite.ExecResult, error) {
			return nil, err
		}, nil)
		w := runExecRequest(t, nil, `{"command":"echo","sync":true}`)
		assertErrorEnvelope(t, w, http.StatusGatewayTimeout, "TimeoutError", "timeout")
	})
}

func TestErrorCodeR071AsyncExecQuota(t *testing.T) {
	w := runAsyncExecFailure(t, &sdkboxlite.Error{Code: sdkboxlite.ErrResourceExhausted, Message: "Box disk quota exhausted"})
	assertErrorEnvelope(t, w, http.StatusTooManyRequests, "ResourceExhaustedError", "resource_exhausted")
}

func TestErrorCodeR074ExecutionRefusals(t *testing.T) {
	mgr := withFreshExecManager(t)
	seedManagedExec(mgr, "execution", &signalCapturingExec{})
	for _, tc := range []struct {
		name, method, route, target, body string
		handler                           gin.HandlerFunc
		status                            int
		errorType, code                   string
	}{
		{"malformed signal", http.MethodPost, "/v1/boxes/:boxId/executions/:execId/signal", "/v1/boxes/box/executions/execution/signal", `{"signal":"TERM"}`, BoxliteExecSignal, http.StatusBadRequest, "InvalidArgumentError", "invalid_argument"},
		{"forbidden signal", http.MethodPost, "/v1/boxes/:boxId/executions/:execId/signal", "/v1/boxes/box/executions/execution/signal", `{"signal":9}`, BoxliteExecSignal, http.StatusBadRequest, "InvalidArgumentError", "invalid_argument"},
		{"non-TTY resize", http.MethodPost, "/v1/boxes/:boxId/executions/:execId/resize", "/v1/boxes/box/executions/execution/resize", `{"rows":24,"cols":80}`, BoxliteExecResize, http.StatusBadRequest, "InvalidArgumentError", "invalid_argument"},
		{"execution absent from this Box", http.MethodGet, "/v1/boxes/:boxId/executions/:execId", "/v1/boxes/other/executions/execution", "", BoxliteGetExecution, http.StatusNotFound, "NotFoundError", "not_found"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			w := runHandler(tc.method, tc.route, tc.target, strings.NewReader(tc.body), tc.handler)
			assertErrorEnvelope(t, w, tc.status, tc.errorType, tc.code)
		})
	}
}

func TestErrorCodeR077AsyncExecHostCapacity(t *testing.T) {
	w := runAsyncExecFailure(t, syscall.ENOSPC)
	assertErrorEnvelope(t, w, http.StatusServiceUnavailable, "UpstreamUnavailableError", "upstream_unavailable")
	assertRetryAfter(t, w.Header())
}

func assertRetryAfter(t *testing.T, header http.Header) {
	t.Helper()
	if value, err := strconv.Atoi(header.Get("Retry-After")); err != nil || value <= 0 {
		t.Fatalf("expected positive Retry-After, got %q", header.Get("Retry-After"))
	}
}

func TestErrorCodeR080ExecControlAlreadyExists(t *testing.T) {
	w := runSignalFailure(t, &sdkboxlite.Error{Code: sdkboxlite.ErrAlreadyExists, Message: "already exists"})
	assertErrorEnvelope(t, w, http.StatusConflict, "AlreadyExistsError", "already_exists")
}

func TestErrorCodeR083SyncExecCapacityOrigin(t *testing.T) {
	for _, tc := range []struct {
		name, errorType, code string
		err                   error
		status                int
	}{
		{"host", "UpstreamUnavailableError", "upstream_unavailable", syscall.ENOSPC, http.StatusServiceUnavailable},
		{"customer", "ResourceExhaustedError", "resource_exhausted", &sdkboxlite.Error{Code: sdkboxlite.ErrResourceExhausted, Message: "Box disk quota exhausted"}, http.StatusTooManyRequests},
	} {
		t.Run(tc.name, func(t *testing.T) {
			withSyncExecTestStubs(t, func(*gin.Context, string) (*sdkboxlite.Box, error) {
				return &sdkboxlite.Box{}, nil
			}, func(context.Context, *sdkboxlite.Cmd) (*sdkboxlite.ExecResult, error) {
				return nil, tc.err
			}, nil)
			w := runExecRequest(t, nil, `{"command":"echo","sync":true}`)
			assertErrorEnvelope(t, w, tc.status, tc.errorType, tc.code)
			if tc.name == "host" {
				assertRetryAfter(t, w.Header())
			} else if w.Header().Get("Retry-After") != "" {
				t.Fatal("customer quota must not carry Retry-After")
			}
		})
	}
}

func TestErrorCodeR081SyncExecSessionReaped(t *testing.T) {
	withSyncExecTestStubs(t, func(*gin.Context, string) (*sdkboxlite.Box, error) {
		return &sdkboxlite.Box{}, nil
	}, func(context.Context, *sdkboxlite.Cmd) (*sdkboxlite.ExecResult, error) {
		return nil, &sdkboxlite.Error{Code: sdkboxlite.ErrSessionReaped, Message: "session reaped"}
	}, nil)
	w := runExecRequest(t, nil, `{"command":"echo","sync":true}`)
	assertErrorEnvelope(t, w, http.StatusGone, "SessionReapedError", "session_reaped")
	if got := w.Header().Get("Content-Type"); !strings.HasPrefix(got, "application/json") {
		t.Fatalf("Content-Type = %q, want application/json", got)
	}
}
