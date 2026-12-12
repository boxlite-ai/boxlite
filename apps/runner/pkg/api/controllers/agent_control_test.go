// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package controllers

import (
	"context"
	"io"
	"net/http"
	"net/http/httptest"
	"reflect"
	"strings"
	"sync"
	"testing"

	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/gin-gonic/gin"
)

func TestAgentControlThroughSDK(t *testing.T) {
	const box = "/v1/boxes/box1"
	const agent = box + "/agents/session"
	const turn = agent + "/turns/t%2B%2F1"
	const snapshot = `{"id":"t+/1","agent_id":"session","status":"running","cursor":null,"result":null,"requests":[],"steering":[]}`
	const receipt = `{"id":"s1","turn_id":"t+/1","status":"accepted"}`
	const unsupported = `{"error":{"code":"unsupported","type":"UnsupportedError","message":"unsupported control"}}`
	const missing = `{"error":{"code":"not_found","type":"NotFoundError","message":"unknown turn"}}`

	for _, tc := range []struct {
		name, path, input, body, reply string
		status                         int
		lookupTurn, missingTurn        bool
	}{
		{"close", agent + "/close", "", "{}", "", 204, false, false},
		{"interrupt", turn + "/interrupt", "{}", "{}", "", 204, true, false},
		{"steer with empty text", turn + "/steer", `{"text":""}`, `{"text":""}`, receipt, 200, true, false},
		{"close unsupported", agent + "/close", "{}", "{}", unsupported, 400, false, false},
		{"interrupt outside parent", turn + "/interrupt", "", "", missing, 404, true, true},
		{"steer outside parent", turn + "/steer", `{"text":"focus"}`, "", missing, 404, true, true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			var mu sync.Mutex
			var calls []string
			router := newAgentSDKRouter(t, func(w http.ResponseWriter, r *http.Request) {
				path := r.URL.EscapedPath()
				mu.Lock()
				calls = append(calls, r.Method+" "+path)
				mu.Unlock()
				w.Header().Set("Content-Type", "application/json")
				switch path {
				case box:
					io.WriteString(w, sdkBoxRecord)
				case agent:
					io.WriteString(w, sdkAgentRecord)
				case turn:
					if tc.missingTurn {
						w.WriteHeader(http.StatusNotFound)
						io.WriteString(w, missing)
						return
					}
					io.WriteString(w, snapshot)
				case tc.path:
					if key := r.Header.Get("Idempotency-Key"); key != "retry-1" {
						t.Errorf("forwarded key %q", key)
					}
					body, err := io.ReadAll(r.Body)
					if err != nil {
						t.Error(err)
					}
					checkAgentJSON(t, string(body), tc.body)
					w.WriteHeader(tc.status)
					if tc.reply != "" {
						io.WriteString(w, tc.reply)
					}
				default:
					http.NotFound(w, r)
				}
			})
			req := httptest.NewRequest(http.MethodPost, tc.path, strings.NewReader(tc.input))
			req.Header.Set("Authorization", "Bearer secret")
			req.Header.Set("Idempotency-Key", "retry-1")
			out := httptest.NewRecorder()
			router.ServeHTTP(out, req)
			if out.Code != tc.status {
				t.Fatalf("status=%d body=%s", out.Code, out.Body)
			}
			switch tc.status {
			case http.StatusBadRequest:
				checkAgentJSON(t, out.Body.String(), `{"error":{"code":"unsupported","type":"UnsupportedError","message":"unsupported: unsupported control"}}`)
			case http.StatusNotFound:
				checkAgentJSON(t, out.Body.String(), `{"error":{"code":"not_found","type":"NotFoundError","message":"not found: unknown turn"}}`)
			case http.StatusOK:
				checkAgentJSON(t, out.Body.String(), tc.reply)
			case http.StatusNoContent:
				if out.Body.Len() != 0 {
					t.Errorf("204 body=%q", out.Body.String())
				}
			}
			want := []string{"GET " + box, "GET " + agent}
			if tc.lookupTurn {
				want = append(want, "GET "+turn)
			}
			if !tc.missingTurn {
				want = append(want, "POST "+tc.path)
			}
			mu.Lock()
			defer mu.Unlock()
			if !reflect.DeepEqual(calls, want) {
				t.Errorf("SDK calls %v, want %v", calls, want)
			}
		})
	}
}

func TestAgentControlRejectsInvalidInputBeforeSubmission(t *testing.T) {
	router := gin.New()
	registerAgentRoutes(router.Group("/boxes"), context.Background(), func(context.Context, string) (*boxlite.Box, error) {
		t.Fatal("invalid input reached box lookup")
		return nil, nil
	})
	const agent = "/boxes/box/agents/agent"
	for _, tc := range []struct{ path, body, key string }{
		{"/close", "null", "valid"},
		{"/close", `{"unexpected":true}`, "valid"},
		{"/close", "{} {}", "valid"},
		{"/close", "[1]", "valid"},
		{"/turns/turn/interrupt", "{}", "bad key"},
		{"/close", "{}", strings.Repeat("k", 257)},
		{"/turns/turn/steer", `{"text":"focus"}`, "bad key"},
		{"/turns/turn/steer", `{}`, "valid"},
		{"/turns/turn/steer", `null`, "valid"},
		{"/turns/turn/steer", `{"text":null}`, "valid"},
		{"/turns/turn/steer", `{"text":"x","extra":true}`, "valid"},
		{"/turns/turn/steer", `{"text":"x"}{}`, "valid"},
		{"/turns/turn/steer", `{"Text":"x"}`, "valid"},
		{"/turns/turn/steer", `{"text":"one","text":"two"}`, "valid"},
	} {
		req := httptest.NewRequest(http.MethodPost, agent+tc.path, strings.NewReader(tc.body))
		req.Header.Set("Idempotency-Key", tc.key)
		out := httptest.NewRecorder()
		router.ServeHTTP(out, req)
		if out.Code != http.StatusBadRequest || !strings.Contains(out.Body.String(), `"code":"invalid_argument"`) {
			t.Errorf("%s %s: status=%d body=%s", tc.path, tc.body, out.Code, out.Body)
		}
	}
}
