// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package controllers

import (
	"context"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/gin-gonic/gin"
)

type agentReadDeadlineWriter struct {
	http.ResponseWriter
	requestContext context.Context
	test           *testing.T
}

func (w agentReadDeadlineWriter) SetReadDeadline(deadline time.Time) error {
	if err := http.NewResponseController(w.ResponseWriter).SetReadDeadline(deadline); err != nil {
		w.test.Errorf("set HTTP read deadline: %v", err)
		return err
	}
	// Let net/http finish its background read before the handler writes the error.
	select {
	case <-w.requestContext.Done():
	case <-time.After(time.Second):
		w.test.Error("read deadline did not cancel the request context")
	}
	return nil
}

func TestAgentCloseWritesValidationErrorAfterReadDeadline(t *testing.T) {
	router := gin.New()
	router.Use(PreserveAgentResponseWriter)
	registerAgentRoutes(router.Group("/v1/boxes", AgentAuthentication("secret")), t.Context(),
		func(context.Context, string) (*boxlite.Box, error) {
			t.Error("invalid close reached the SDK")
			return nil, nil
		})
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		router.ServeHTTP(agentReadDeadlineWriter{w, r.Context(), t}, r)
	}))
	defer server.Close()

	req, err := http.NewRequest(http.MethodPost, server.URL+"/v1/boxes/box/agents/session/close", strings.NewReader("{} {}"))
	if err != nil {
		t.Fatal(err)
	}
	req.Header.Set("Authorization", "Bearer secret")
	client := server.Client()
	client.Timeout = 3 * time.Second
	resp, err := client.Do(req)
	if err != nil {
		t.Fatal(err)
	}
	defer resp.Body.Close()

	if resp.StatusCode != http.StatusBadRequest {
		t.Fatalf("status=%d, want %d", resp.StatusCode, http.StatusBadRequest)
	}
	var body agentErrorResponse
	if err := json.NewDecoder(resp.Body).Decode(&body); err != nil || body.Error.Code != "invalid_argument" {
		t.Fatalf("error=%+v decode=%v", body.Error, err)
	}
}
