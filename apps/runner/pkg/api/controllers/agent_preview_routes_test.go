// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
package controllers

import (
	"context"
	"encoding/json"
	"net/http/httptest"
	"strings"
	"testing"

	managed "github.com/boxlite-ai/runner/pkg/boxlite"
	"github.com/gin-gonic/gin"
)

func TestAgentPreviewRouteValidation(t *testing.T) {
	router := gin.New()
	RegisterAgentRoutes(router.Group("/boxes"), context.Background())
	// With no Runner installed a valid request reaches the availability check.
	// Invalid input must fail before any Box lookup.
	for _, tc := range []struct {
		method, path, body string
		want               int
	}{
		{"GET", "/turns?pageSize=0", "", 400},
		{"GET", "/turns?pageSize=101", "", 400},
		{"GET", "/turns?pageSize=all", "", 400},
		{"GET", "/turns?order=random", "", 400},
		{"GET", "/turns?pageToken=" + strings.Repeat("x", 257), "", 400},
		{"GET", "/turns/msg_a/items?pageToken=-1", "", 400},
		{"GET", "/turns/msg_a/items?pageToken=msg_b", "", 400},
		{"PATCH", "", "{", 400},
		{"PATCH", "", `{"title":"  "}`, 400},
		{"PATCH", "", `{"title":"` + strings.Repeat("名", 121) + `"}`, 400},
		{"PATCH", "", strings.Repeat(" ", 4096) + `{"title":"ok"}`, 400},
		{"PATCH", "", `{"title":"` + strings.Repeat("名", 120) + `"}`, 503},
		{"GET", "/turns?pageSize=100&order=asc&pageToken=msg_b", "", 503},
		{"GET", "/turns/msg_a/items?pageSize=1&order=desc&pageToken=0", "", 503},
		{"POST", "/turns/msg_a/promote", "", 503},
		{"GET", "/status", "", 503},
	} {
		req := httptest.NewRequest(tc.method, "/boxes/b/agents/ses_1"+tc.path, strings.NewReader(tc.body))
		rec := httptest.NewRecorder()
		router.ServeHTTP(rec, req)
		if rec.Code != tc.want {
			t.Errorf("%s %.70s (body %d bytes): got %d, want %d", tc.method, tc.path, len(tc.body), rec.Code, tc.want)
		}
	}
}

func TestAgentPreviewStatusResponse(t *testing.T) {
	queue := []map[string]any{{"id": "first"}, {"id": "second"}}
	for _, tc := range []struct {
		page       managed.HistoryPage
		id, status string
	}{
		{managed.HistoryPage{}, "", "idle"},
		{managed.HistoryPage{Queue: queue}, "first", "queued"},
		{managed.HistoryPage{Turns: []managed.HistoryTurn{{ID: "latest", Status: "running"}, {ID: "older", Status: "completed"}}}, "latest", "running"},
	} {
		rec := httptest.NewRecorder()
		c, _ := gin.CreateTestContext(rec)
		c.Params = gin.Params{{Key: "agentId", Value: "codex_12345678-1234-4123-8123-123456789abc"}}
		writeSessionStatus(c, tc.page)
		var body struct{ ID, Status string }
		if err := json.Unmarshal(rec.Body.Bytes(), &body); err != nil || rec.Code != 200 || body.ID != tc.id || body.Status != tc.status {
			t.Errorf("status response: %d %s, error %v", rec.Code, rec.Body, err)
		}
	}
}
