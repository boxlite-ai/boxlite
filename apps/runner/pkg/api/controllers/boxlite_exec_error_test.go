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

const (
	executionsRoute = "/v1/boxes/:boxId/executions"
	executionRoute  = executionsRoute + "/:execId"
	executionPath   = "/v1/boxes/box/executions/execution"
)

func TestAsyncExecStartErrors(t *testing.T) {
	for _, tc := range []struct {
		err             error
		status          int
		errorType, code string
	}{
		{&sdkboxlite.Error{Code: sdkboxlite.ErrInvalidArgument, Message: "unknown user"}, 400, "InvalidArgumentError", "invalid_argument"},
		{&sdkboxlite.Error{Code: sdkboxlite.ErrUnsupported}, 501, "UnsupportedError", "unsupported"},
		{&sdkboxlite.Error{Code: sdkboxlite.ErrDatabase}, 503, "DatabaseError", "database_error"},
		{&sdkboxlite.Error{Code: sdkboxlite.ErrInvalidState}, 409, "InvalidStateError", "invalid_state"},
		{&sdkboxlite.Error{Code: sdkboxlite.ErrStopped}, 409, "StoppedError", "stopped"},
		{&sdkboxlite.Error{Code: sdkboxlite.ErrResourceExhausted}, 429, "ResourceExhaustedError", "resource_exhausted"},
		{sdkboxlite.ErrRuntimeClosed, 503, "UpstreamUnavailableError", "upstream_unavailable"},
		{errors.New("runner instance not initialized"), 500, "InternalError", "internal"},
	} {
		t.Run(tc.code, func(t *testing.T) {
			withSyncExecTestStubs(t,
				func(*gin.Context, string) (*sdkboxlite.Box, error) { return &sdkboxlite.Box{}, nil }, nil,
				func(context.Context, *sdkboxlite.Box, string, boxlite.StartOptions) (string, error) {
					return "", tc.err
				},
			)
			w := runExecRequest(t, nil, `{"command":"echo"}`)
			assertErrorEnvelope(t, w, tc.status, tc.errorType, tc.code)
			if retry := w.Header().Get("Retry-After"); retry != "" {
				t.Fatalf("unexpected Retry-After %q", retry)
			}
		})
	}
}

func TestSyncExecUpstreamDeadline(t *testing.T) {
	withSyncExecTestStubs(t,
		func(*gin.Context, string) (*sdkboxlite.Box, error) { return &sdkboxlite.Box{}, nil },
		func(context.Context, *sdkboxlite.Cmd) (*sdkboxlite.ExecResult, error) {
			return nil, fmt.Errorf("guest request: %w", context.DeadlineExceeded)
		}, nil,
	)
	assertErrorEnvelope(t, runExecRequest(t, nil, `{"command":"echo","sync":true}`), 504, "TimeoutError", "timeout")
}

func TestMissingAssignedBox(t *testing.T) {
	withFreshExecManager(t)
	withSyncExecTestStubs(t, func(*gin.Context, string) (*sdkboxlite.Box, error) {
		return nil, &sdkboxlite.Error{Code: sdkboxlite.ErrNotFound, Message: "box not found"}
	}, nil, nil)
	check := func(w *httptest.ResponseRecorder) {
		t.Helper()
		assertErrorEnvelope(t, w, http.StatusBadGateway, "UpstreamUnavailableError", "upstream_unavailable")
	}
	check(runExecRequest(t, nil, `{"command":"echo"}`))
	check(runHandler(http.MethodGet, executionsRoute, "/v1/boxes/box/executions", nil, BoxliteListExecutions))
	probe := runHandler(http.MethodGet, executionRoute, executionPath, nil, BoxliteGetExecution)
	assertErrorEnvelope(t, probe, http.StatusNotFound, "NotFoundError", "not_found")
	srv := newAttachServer(t)
	defer srv.Close()
	assertAttachRefusal(t, dialRefusedAttach(t, srv), http.StatusBadGateway, "upstream_unavailable")
}

func TestExecutionControlErrors(t *testing.T) {
	seedManagedExec(withFreshExecManager(t), "execution", &signalCapturingExec{
		signalErr: syscall.ENOSPC,
		killErr:   &sdkboxlite.Error{Code: sdkboxlite.ErrInvalidArgument, Message: "invalid kill argument"},
	})
	signal := runHandler(http.MethodPost, executionRoute+"/signal", executionPath+"/signal", strings.NewReader(`{"signal":15}`), BoxliteExecSignal)
	assertErrorEnvelope(t, signal, 503, "UpstreamUnavailableError", "upstream_unavailable")
	if seconds, err := strconv.Atoi(signal.Header().Get("Retry-After")); err != nil || seconds <= 0 {
		t.Fatalf("expected positive Retry-After, got %q", signal.Header().Get("Retry-After"))
	}
	resize := runHandler(http.MethodPost, executionRoute+"/resize", executionPath+"/resize", strings.NewReader(`{"rows":24,"cols":80}`), BoxliteExecResize)
	assertErrorEnvelope(t, resize, 400, "InvalidArgumentError", "invalid_argument")
	kill := runHandler(http.MethodDelete, executionRoute, executionPath, nil, BoxliteExecKill)
	assertErrorEnvelope(t, kill, http.StatusInternalServerError, "InternalError", "internal")
}
