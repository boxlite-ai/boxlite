// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package controllers

import (
	"context"
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"testing"

	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/gin-gonic/gin"
)

func TestAgentErrorMapping(t *testing.T) {
	cases := []struct {
		err    error
		status int
		code   string
	}{
		{&boxlite.Error{Code: boxlite.ErrInvalidArgument}, 400, "invalid_argument"},
		{&boxlite.Error{Code: boxlite.ErrUnsupported}, 400, "unsupported"},
		{&boxlite.Error{Code: boxlite.ErrNotFound}, 404, "not_found"},
		{&boxlite.Error{Code: boxlite.ErrInvalidState}, 409, "invalid_state"},
		{&boxlite.Error{Code: boxlite.ErrSessionReaped}, 410, "session_reaped"},
		{&boxlite.Error{Code: boxlite.ErrExecution}, 422, "execution_failed"},
		{&boxlite.Error{Code: boxlite.ErrResourceExhausted}, 429, "resource_exhausted"},
		{&boxlite.Error{Code: boxlite.ErrNetwork}, 503, "network_unavailable"},
		{fmt.Errorf("wrapped: %w", boxlite.ErrRuntimeClosed), 503, "upstream_unavailable"},
		{context.DeadlineExceeded, 503, "upstream_unavailable"},
		{context.Canceled, 503, "upstream_unavailable"},
		{fmt.Errorf("unexpected"), 500, "internal"},
	}
	for _, tc := range cases {
		status, body := agentError(tc.err, "")
		if status != tc.status || body.Error.Code != tc.code {
			t.Errorf("error=%v: got %d %s, want %d %s", tc.err, status, body.Error.Code, tc.status, tc.code)
		}
		encoded, err := json.Marshal(body)
		if err != nil {
			t.Fatal(err)
		}
		var result map[string]map[string]any
		if err := json.Unmarshal(encoded, &result); err != nil {
			t.Fatal(err)
		}
		if _, ok := result["error"]["request_id"]; ok {
			t.Errorf("request_id unexpectedly included: %s", encoded)
		}
	}
	_, body := agentError(context.DeadlineExceeded, "req-1")
	if body.Error.RequestID == nil || *body.Error.RequestID != "req-1" {
		t.Fatalf("request id=%v", body.Error.RequestID)
	}
}

func TestAgentAuthenticationReturnsAgentEnvelope(t *testing.T) {
	router := gin.New()
	router.Use(AgentAuthentication("expected"))
	router.GET("/events", func(ctx *gin.Context) { ctx.Status(http.StatusNoContent) })
	response := httptest.NewRecorder()
	request := httptest.NewRequest(http.MethodGet, "/events", nil)
	request.Header.Set("X-Request-Id", "req-1")
	router.ServeHTTP(response, request)
	if response.Code != http.StatusUnauthorized {
		t.Fatalf("status=%d body=%s", response.Code, response.Body.String())
	}
	var body agentErrorResponse
	if err := json.Unmarshal(response.Body.Bytes(), &body); err != nil {
		t.Fatal(err)
	}
	if body.Error.Code != "unauthenticated" || body.Error.RequestID == nil || *body.Error.RequestID != "req-1" {
		t.Fatalf("body=%+v", body)
	}
}
