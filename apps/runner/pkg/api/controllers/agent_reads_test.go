// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package controllers

import (
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
)

// Exercise each read through Go, C and the Rust REST backend.
func TestAgentReadsForwarding(t *testing.T) {
	const box = "/v1/boxes/box1"
	const agents = box + "/agents"
	const member = agents + "/ses_1"
	const resource = `{"id":"ses_1","agent":"opencode","state":null,"config":{"tools":[],"mcp":[]},"capabilities":{"operations":[],"input_kinds":[],"max_queued_turns":null,"max_pending_steering":null,"idempotency_retention_seconds":null}}`
	const state = `{"id":"ses_1","status":"busy","cursor":null,"active_turn_id":"msg_1","queued_turn_ids":["msg_2"],"requests":[],"steering":[]}`
	const list = `{"agents":[{"id":"ses_1","agent":"opencode","title":null}],"next_page_token":"more"}`
	const items = `{"items":[{"id":"msg_2:c","turn_id":"msg_1","parent_id":null,"type":"tool_call","status":"in_progress","text":null,"tool":{"name":"edit","kind":"edit","title":"a<b","input":{"n":9007199254740993},"output":null,"changes":[{"kind":"modify","path":"a","old_path":null,"patch":"@@"}]},"plan":null,"error":null,"truncated":false},{"id":"msg_2:p","turn_id":null,"parent_id":null,"type":"plan","status":"failed","text":null,"tool":null,"plan":[{"content":"x","status":"pending"}],"error":{"message":"m"},"truncated":true}],"next_page_token":null}`
	upstream := map[string]string{
		box:    strings.Replace(sdkBoxRecord, `"configured"`, `"running"`, 1),
		member: resource, member + "/state": state,
		agents + "?agent=opencode&pageSize=2&pageToken=a%2Bb": list,
		member + "/items?pageSize=100":                        items,
	}
	for path, want := range map[string]string{
		member + "/state": state,
		agents + "?pageToken=a%2Bb&agent=opencode&pageSize=2": list,
		member + "/items?pageSize=100":                        items,
	} {
		t.Run(path, func(t *testing.T) {
			router, group, lookup, _ := agentSDKTestGroup(t, func(w http.ResponseWriter, r *http.Request) {
				record, ok := upstream[r.URL.RequestURI()]
				if !ok || r.Method != http.MethodGet {
					t.Errorf("unexpected SDK request %s %s", r.Method, r.URL.RequestURI())
					http.NotFound(w, r)
					return
				}
				w.Header().Set("Content-Type", "application/json")
				io.WriteString(w, record)
			})
			registerAgentRoutes(group, t.Context(), lookup)
			out := agentRead(router, path)
			if out.Code != http.StatusOK {
				t.Fatalf("status %d: %s", out.Code, out.Body)
			}
			checkAgentJSON(t, out.Body.String(), want)
		})
	}
}

// The cloud proxy admits a running Box, which can stop before the read arrives.
func TestAgentReadsNeverReachAStoppedBox(t *testing.T) {
	const box = "/v1/boxes/box1"
	const codex = "/agents/codex_01950123-4567-7890-aaaa-0123456789ab"
	for _, path := range []string{
		"/agents?agent=opencode", "/agents?agent=codex", "/agents/ses_1/state", "/agents/ses_1/items",
		codex + "/state", codex + "/items",
	} {
		t.Run(path, func(t *testing.T) {
			router, group, lookup, _ := agentSDKTestGroup(t, func(w http.ResponseWriter, r *http.Request) {
				if r.URL.Path != box {
					t.Errorf("a stopped Box received %s %s", r.Method, r.URL)
				}
				w.Header().Set("Content-Type", "application/json")
				io.WriteString(w, strings.Replace(sdkBoxRecord, `"configured"`, `"stopped"`, 1))
			})
			registerAgentRoutes(group, t.Context(), lookup)
			out := agentRead(router, box+path)
			if out.Code != http.StatusConflict || !strings.Contains(out.Body.String(), "not running") {
				t.Fatalf("status %d: %s", out.Code, out.Body)
			}
		})
	}
}

func TestAgentReadsRefuseBadQueriesBeforeTheBox(t *testing.T) {
	router, group, lookup, _ := agentSDKTestGroup(t, func(_ http.ResponseWriter, r *http.Request) {
		t.Errorf("request reached the SDK: %s", r.URL)
	})
	registerAgentRoutes(group, t.Context(), lookup)
	const agents = "/v1/boxes/box1/agents"
	for _, path := range []string{
		agents, agents + "?agent=", agents + "?agent=a&agent=b", agents + "?agent=a&directory=/",
		agents + "/ses_1/items?pageSize=0", agents + "/ses_1/items?pageSize=101",
		agents + "/ses_1/items?pageSize=x", agents + "/ses_1/items?pageToken=", agents + "/ses_1/items?agent=a",
		agents + "/ses_1/state?pageSize=1",
	} {
		if out := agentRead(router, path); out.Code != http.StatusBadRequest || !strings.Contains(out.Body.String(), "invalid_argument") {
			t.Errorf("%s: %d %s", path, out.Code, out.Body)
		}
	}
}

func agentRead(router http.Handler, path string) *httptest.ResponseRecorder {
	out := httptest.NewRecorder()
	req := httptest.NewRequest(http.MethodGet, path, nil)
	req.Header.Set("Authorization", "Bearer secret")
	router.ServeHTTP(out, req)
	return out
}
