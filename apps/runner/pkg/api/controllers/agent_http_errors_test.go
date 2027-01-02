// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package controllers

import (
	"context"
	"encoding/json"
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync/atomic"
	"testing"

	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/gin-gonic/gin"
)

func TestAgentRespondRejectsMalformedEnvelopeBeforeLookup(t *testing.T) {
	router := gin.New()
	registerAgentRoutes(router.Group("/v1/boxes"), t.Context(), func(context.Context, string) (*boxlite.Box, error) {
		t.Error("invalid response reached box lookup")
		return nil, context.Canceled
	})
	for _, tc := range []struct{ name, body, message string }{
		{"truncated envelope", `{"response":{"type":"answer","text":"yes"}`, "incomplete JSON object"},
		{"truncated after comma", `{"response":{"type":"answer","text":"yes"},`, "incomplete JSON object"},
		{"truncated key", `{"respo`, "incomplete JSON object"},
		{"truncated before colon", `{"response"`, "incomplete JSON object"},
		{"truncated before value", `{"response":`, "incomplete JSON object"},
		{"truncated nested value", `{"response":{"type":"answer"`, "incomplete JSON object"},
		{"truncated string value", `{"response":{"type":"ans`, "incomplete JSON object"},
		{"unexpected field", `{"bogus":1}`, "unexpected or duplicate field"},
		{"duplicate field", `{"response":{"type":"answer","text":"yes"},"response":{"type":"answer","text":"no"}}`, "unexpected or duplicate field"},
		{"malformed value", `{"response":tru}`, "invalid JSON value"},
		{"trailing JSON", `{"response":{"type":"answer","text":"yes"}} extra`, "unexpected trailing JSON"},
		{"missing type", `{"response":{"approved":false}}`, "missing or invalid type"},
		{"non-string type", `{"response":{"type":true,"text":"yes"}}`, "missing or invalid type"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			req := httptest.NewRequest(http.MethodPost, "/v1/boxes/b/agents/a/requests/r/respond", strings.NewReader(tc.body))
			out := httptest.NewRecorder()
			router.ServeHTTP(out, req)
			if out.Code != http.StatusBadRequest || out.Header().Get("Connection") != "close" {
				t.Fatalf("status=%d headers=%v body=%s", out.Code, out.Header(), out.Body)
			}
			checkAgentJSON(t, out.Body.String(), `{"error":{"type":"InvalidArgumentError","code":"invalid_argument","message":"`+tc.message+`"}}`)
		})
	}
}

func TestAgentSteerLookupTimeout(t *testing.T) {
	router := gin.New()
	registerAgentRoutes(router.Group("/v1/boxes"), t.Context(), func(_ context.Context, id string) (*boxlite.Box, error) {
		if id != "box1" {
			t.Fatalf("lookup used box ID %q", id)
		}
		return nil, context.DeadlineExceeded
	})
	req := httptest.NewRequest(http.MethodPost, "/v1/boxes/box1/agents/a/turns/t/steer", strings.NewReader(`{"text":"pause"}`))
	req.Header.Set("X-Request-ID", "steer-test")
	out := httptest.NewRecorder()
	router.ServeHTTP(out, req)
	if out.Code != http.StatusServiceUnavailable {
		t.Fatalf("status=%d body=%s", out.Code, out.Body)
	}
	checkAgentJSON(t, out.Body.String(), `{"error":{"type":"UpstreamUnavailableError","code":"upstream_unavailable","message":"context deadline exceeded","request_id":"steer-test"}}`)
}

func TestAgentSnapshotsRejectUnknownRequestKind(t *testing.T) {
	requests := []boxlite.AgentRequest{{ID: "known", Kind: boxlite.AgentQuestion{Text: "continue?"}}, {ID: "unknown"}}
	if record, err := agentTurnRecord(&boxlite.AgentTurnStateWithPresence{Requests: requests}); err == nil || record != nil {
		t.Fatalf("expected no partial turn, got record=%v err=%v", record, err)
	}
	sdk := agentResourceSDK{state: func(*boxlite.Agent) (*boxlite.AgentStateWithPresence, error) {
		return &boxlite.AgentStateWithPresence{Requests: requests}, nil
	}}
	out := httptest.NewRecorder()
	c, _ := gin.CreateTestContext(out)
	c.Request = httptest.NewRequest(http.MethodPost, "/agents", nil)
	sdk.writeResource(c, nil, http.StatusCreated)
	if out.Code != http.StatusInternalServerError || out.Header().Get("Location") != "" {
		t.Fatalf("status=%d headers=%v body=%s", out.Code, out.Header(), out.Body)
	}
	checkAgentJSON(t, out.Body.String(), `{"error":{"type":"InternalError","code":"internal","message":"internal error"}}`)
}

func TestAgentResourceEmptyQueueIsArray(t *testing.T) {
	sdk := agentResourceSDK{state: func(*boxlite.Agent) (*boxlite.AgentStateWithPresence, error) {
		return &boxlite.AgentStateWithPresence{ID: "session"}, nil
	}}
	record, err := sdk.stateRecord(nil)
	if err != nil {
		t.Fatal(err)
	}
	queue, err := json.Marshal(record["queued_turn_ids"])
	if err != nil || string(queue) != "[]" {
		t.Fatalf("queued_turn_ids=%s err=%v, want []", queue, err)
	}
}

func TestAgentRuntimeClosedAfterMutation(t *testing.T) {
	const box = "/v1/boxes/box1"
	const agents = box + "/agents"
	const session = agents + "/session"
	for _, tc := range []struct{ name, path, body string }{
		{"before capabilities", agents, `{"agent":"opencode"}`},
		{"before turn snapshot", session + "/turns", `{"text":"hello"}`},
	} {
		t.Run(tc.name, func(t *testing.T) {
			var submissions atomic.Int32
			router, group, lookup, rt := agentSDKTestGroup(t, func(w http.ResponseWriter, r *http.Request) {
				w.Header().Set("Content-Type", "application/json")
				switch r.Method + " " + r.URL.Path {
				case "GET " + box:
					io.WriteString(w, sdkBoxRecord)
				case "GET " + session:
					io.WriteString(w, sdkAgentRecord)
				case "POST " + tc.path:
					submissions.Add(1)
					w.WriteHeader(http.StatusCreated)
					if tc.path == agents {
						io.WriteString(w, sdkAgentRecord)
					} else {
						io.WriteString(w, `{"id":"t","agent_id":"session","status":"queued","cursor":null,"result":null,"requests":[],"steering":[]}`)
					}
				default:
					t.Errorf("unexpected upstream request %s %s", r.Method, r.URL)
					http.NotFound(w, r)
				}
			})
			// Close only after the SDK returns a valid handle, before the next getter.
			sdk := agentResources()
			sdk.config = func(agent *boxlite.Agent) (*boxlite.AgentConfigWithPresence, error) {
				config, err := agent.ConfigWithPresence()
				if err != nil {
					t.Fatal(err)
				}
				return config, rt.Close()
			}
			sdk.register(group, lookup)
			group.POST("/:boxId/agents/:agentId/turns", func(c *gin.Context) {
				lookup.writeTurn(c, http.StatusCreated, func(ctx context.Context, agent *boxlite.Agent) (*boxlite.AgentTurn, error) {
					turn, err := agent.Send(ctx, "hello", boxlite.AgentSendOptions{})
					if err != nil {
						t.Fatal(err)
					}
					return turn, rt.Close()
				})
			})
			req := httptest.NewRequest(http.MethodPost, tc.path, strings.NewReader(tc.body))
			req.Header.Set("Authorization", "Bearer secret")
			out := httptest.NewRecorder()
			router.ServeHTTP(out, req)
			if submissions.Load() != 1 || out.Code != http.StatusServiceUnavailable || out.Header().Get("Location") != "" {
				t.Fatalf("submissions=%d status=%d headers=%v body=%s", submissions.Load(), out.Code, out.Header(), out.Body)
			}
			var envelope agentErrorResponse
			if err := json.Unmarshal(out.Body.Bytes(), &envelope); err != nil || envelope.Error.Code != "upstream_unavailable" || envelope.Error.Message != boxlite.ErrRuntimeClosed.Error() {
				t.Fatalf("expected runtime closed error, got %s", out.Body)
			}
		})
	}
}
