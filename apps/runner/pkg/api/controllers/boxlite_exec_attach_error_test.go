package controllers

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"net/http/httptest"
	"syscall"
	"testing"
	"time"

	sdkboxlite "github.com/boxlite-ai/boxlite/sdks/go"
	common_errors "github.com/boxlite-ai/common-go/pkg/errors"
	"github.com/boxlite-ai/runner/pkg/boxlite"
	"github.com/gin-gonic/gin"
)

func assertAttachRefusal(t *testing.T, response *http.Response, status int, code string) {
	t.Helper()
	if response == nil {
		t.Fatal("expected HTTP refusal")
	}
	defer response.Body.Close()
	if response.StatusCode != status {
		t.Errorf("expected HTTP %d, got %d", status, response.StatusCode)
	}
	if got := response.Header.Get("X-BoxLite-Error-Code"); got != code {
		t.Errorf("expected handshake code %q, got %q", code, got)
	}
	var body testErrorEnvelope
	if err := json.NewDecoder(response.Body).Decode(&body); err != nil {
		t.Fatalf("decode attach refusal: %v", err)
	}
	if body.Error.Code != code || body.Error.Type == "" || body.Error.Message == "" {
		t.Fatalf("expected error envelope with code %q, got %+v", code, body.Error)
	}
}

func dialRefusedAttach(t *testing.T, srvErr error) *http.Response {
	t.Helper()
	previous := resolveAttachExec
	resolveAttachExec = func(*gin.Context, string, string) (attachExec, error) { return nil, srvErr }
	t.Cleanup(func() { resolveAttachExec = previous })
	srv := newAttachServer(t)
	t.Cleanup(srv.Close)
	conn, response, err := dialAttach(t, srv, "execution")
	if err == nil {
		conn.Close()
		t.Fatal("expected handshake refusal")
	}
	return response
}

func TestErrorCodeR099AttachMissingAssignedBox(t *testing.T) {
	withFreshExecManager(t)
	withSyncExecTestStubs(t, func(*gin.Context, string) (*sdkboxlite.Box, error) {
		return nil, &sdkboxlite.Error{Code: sdkboxlite.ErrNotFound, Message: "box not found"}
	}, nil, nil)
	srv := newAttachServer(t)
	defer srv.Close()
	conn, response, err := dialAttach(t, srv, "missing-execution")
	if err == nil {
		conn.Close()
		t.Fatal("expected handshake refusal")
	}
	assertAttachRefusal(t, response, http.StatusInternalServerError, "internal")
}

func TestErrorCodeR101AttachRuntimeClosed(t *testing.T) {
	response := dialRefusedAttach(t, fmt.Errorf("look up execution: %w", sdkboxlite.ErrRuntimeClosed))
	assertAttachRefusal(t, response, http.StatusServiceUnavailable, "upstream_unavailable")
}

func TestErrorCodeR102AttachInternalAndDependencyFailures(t *testing.T) {
	t.Run("internal", func(t *testing.T) {
		response := dialRefusedAttach(t, errors.New("runner instance not initialized"))
		assertAttachRefusal(t, response, http.StatusInternalServerError, "internal")
	})
	t.Run("dependency", func(t *testing.T) {
		response := dialRefusedAttach(t, &sdkboxlite.Error{Code: sdkboxlite.ErrRpc, Message: "guest RPC failed"})
		assertAttachRefusal(t, response, http.StatusServiceUnavailable, "upstream_unavailable")
	})
}

func TestErrorCodeR102AttachPanicBeforeUpgrade(t *testing.T) {
	previous := resolveAttachExec
	resolveAttachExec = func(*gin.Context, string, string) (attachExec, error) { panic("attach failed") }
	t.Cleanup(func() { resolveAttachExec = previous })
	gin.SetMode(gin.TestMode)
	router := gin.New()
	router.Use(common_errors.Recovery())
	router.GET("/v1/boxes/:boxId/executions/:execId/attach", BoxliteExecAttach)
	srv := httptest.NewServer(router)
	defer srv.Close()
	conn, response, err := dialAttach(t, srv, "execution")
	if err == nil {
		conn.Close()
		t.Fatal("expected handshake refusal after panic")
	}
	if response == nil {
		t.Fatalf("expected panic response, got %v", err)
	}
	defer response.Body.Close()
	if response.StatusCode != http.StatusInternalServerError || response.Header.Get("X-BoxLite-Error-Code") != "internal" {
		t.Errorf("expected HTTP 500 with internal handshake code, got %d %q", response.StatusCode, response.Header.Get("X-BoxLite-Error-Code"))
	}
	var body struct {
		Code string `json:"code"`
	}
	if err := json.NewDecoder(response.Body).Decode(&body); err != nil || body.Code != "internal" {
		t.Fatalf("expected internal error response, got %+v (%v)", body, err)
	}
}

func TestErrorCodeR103AttachDependencyDeadline(t *testing.T) {
	response := dialRefusedAttach(t, fmt.Errorf("resolve execution: %w", context.DeadlineExceeded))
	assertAttachRefusal(t, response, http.StatusGatewayTimeout, "timeout")
}

func TestErrorCodeR104AttachReapedSession(t *testing.T) {
	response := dialRefusedAttach(t, &sdkboxlite.Error{Code: sdkboxlite.ErrSessionReaped, Message: "session reaped"})
	assertAttachRefusal(t, response, http.StatusGone, "session_reaped")
}

func TestErrorCodeR106AttachCapacityOrigin(t *testing.T) {
	t.Run("host", func(t *testing.T) {
		response := dialRefusedAttach(t, syscall.ENOSPC)
		assertAttachRefusal(t, response, http.StatusServiceUnavailable, "upstream_unavailable")
		assertRetryAfter(t, response.Header)
	})
	t.Run("customer", func(t *testing.T) {
		response := dialRefusedAttach(t, &sdkboxlite.Error{Code: sdkboxlite.ErrResourceExhausted, Message: "Box disk quota exhausted"})
		assertAttachRefusal(t, response, http.StatusTooManyRequests, "resource_exhausted")
	})
}

func TestErrorCodeR085AttachMissingExecution(t *testing.T) {
	for _, tc := range []struct {
		name string
		err  error
	}{
		{"missing execution", boxlite.ErrExecNotFound},
		{"ended execution without retained output", boxlite.ErrExecClosed},
	} {
		t.Run(tc.name, func(t *testing.T) {
			assertAttachRefusal(t, dialRefusedAttach(t, tc.err), http.StatusNotFound, "not_found")
		})
	}
}

type blockedAttachCleanup struct {
	managedExecAttach
	streams  *stubAttachExec
	cleaning chan struct{}
	release  chan struct{}
}

func (e blockedAttachCleanup) Subscribe(size int) (attachStream, attachStream, func()) {
	return e.streams.Subscribe(size)
}

func (e blockedAttachCleanup) MarkDisconnected() {
	close(e.cleaning)
	<-e.release
	e.managedExecAttach.MarkDisconnected()
}

func TestErrorCodeR084AttachLostTransportStillCleaningUp(t *testing.T) {
	execution := blockedAttachCleanup{
		managedExecAttach: managedExecAttach{me: &boxlite.ManagedExec{Done: make(chan struct{})}},
		streams:           newStubAttachExec(),
		cleaning:          make(chan struct{}),
		release:           make(chan struct{}),
	}
	t.Cleanup(withStubExec(t, "execution", execution))
	srv := newAttachServer(t)
	t.Cleanup(srv.Close)
	t.Cleanup(func() { close(execution.release) })

	first, _, err := dialAttach(t, srv, "execution")
	if err != nil {
		t.Fatalf("initial attach: %v", err)
	}
	first.Close()
	select {
	case <-execution.cleaning:
	case <-time.After(2 * time.Second):
		t.Fatal("runner did not observe the closed transport")
	}
	second, response, err := dialAttach(t, srv, "execution")
	if err == nil {
		second.Close()
		t.Fatal("expected refusal while the lost transport still holds the slot")
	}
	assertAttachRefusal(t, response, http.StatusServiceUnavailable, "upstream_unavailable")
}
