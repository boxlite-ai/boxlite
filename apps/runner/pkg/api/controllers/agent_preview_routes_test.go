// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
package controllers

import (
	"context"
	"net/http/httptest"
	"strings"
	"testing"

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
		{"PATCH", "", "{", 400},
		{"PATCH", "", `{"title":"  "}`, 400},
		{"PATCH", "", `{"title":"` + strings.Repeat("名", 121) + `"}`, 400},
		{"PATCH", "", strings.Repeat(" ", 4096) + `{"title":"ok"}`, 400},
		{"PATCH", "", `{"title":"` + strings.Repeat("名", 120) + `"}`, 503},
		{"POST", "/turns/msg_a/promote", "", 503},
		{"POST", "/turns/msg_a/remove", "", 503},
		{"GET", "/status", "", 404},
		{"GET", "/turns", "", 404},
		{"GET", "/turns/msg_a/items", "", 404},
	} {
		req := httptest.NewRequest(tc.method, "/boxes/b/agents/ses_1"+tc.path, strings.NewReader(tc.body))
		rec := httptest.NewRecorder()
		router.ServeHTTP(rec, req)
		if rec.Code != tc.want {
			t.Errorf("%s %.70s (body %d bytes): got %d, want %d", tc.method, tc.path, len(tc.body), rec.Code, tc.want)
		}
	}
}
