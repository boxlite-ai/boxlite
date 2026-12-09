// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package controllers

import (
	"context"
	"encoding/json"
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

func TestAgentCreateInput(t *testing.T) {
	omitted, err := readAgentCreate(strings.NewReader(`{"agent":"opencode"}`))
	if err != nil || omitted.Cwd != nil || omitted.Config.Model != nil {
		t.Fatalf("omitted options: %+v, %v", omitted, err)
	}
	input := `{"agent":"","options":{"cwd":"","config":{"model":"","reasoning":null,"instructions":"","tools":[],"mcp":["a",""],"permissions":{"n":9007199254740993,"v":null},"limits":false,"output_schema":null}}}`
	request, err := readAgentCreate(strings.NewReader(input))
	if err != nil {
		t.Fatal(err)
	}
	if request.Agent != "" || request.Cwd == nil || *request.Cwd != "" {
		t.Fatalf("create options: %+v", request)
	}
	body, err := json.Marshal(request.Config)
	if err != nil {
		t.Fatal(err)
	}
	checkAgentJSON(t, string(body), `{"model":"","instructions":"","tools":[],"mcp":["a",""],"permissions":{"n":9007199254740993,"v":null},"limits":false}`)
}

func TestAgentDiscoveryAtSDKBoundary(t *testing.T) {
	const collection = "/v1/boxes/box1/agents"
	const agent = collection + "/session"
	router := newAgentSDKRouter(t, func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		switch r.URL.Path {
		case "/v1/boxes/box1":
			io.WriteString(w, sdkBoxRecord)
		case collection:
			if r.URL.Query().Get("pageToken") != "a+b/c" || r.URL.Query().Get("pageSize") != "1" {
				t.Errorf("SDK pagination = %s", r.URL.RawQuery)
			}
			io.WriteString(w, `{"agents":[]}`)
		case agent:
			if r.Method == http.MethodDelete {
				w.WriteHeader(http.StatusNoContent)
			} else {
				io.WriteString(w, sdkAgentRecord)
			}
		case agent + "/turns":
			io.WriteString(w, `{"turns":[]}`)
		default:
			t.Errorf("unexpected SDK route %s", r.URL)
		}
	})
	for _, tc := range []struct {
		method, path, body string
		status             int
	}{
		{"GET", collection + "?pageSize=1&pageToken=a%2Bb%2Fc", `{"agents":[]}`, 200},
		{"GET", agent + "/turns", `{"turns":[]}`, 200}, {"DELETE", agent, "", 204},
	} {
		req := httptest.NewRequest(tc.method, tc.path, nil)
		req.Header.Set("Authorization", "Bearer secret")
		out := httptest.NewRecorder()
		router.ServeHTTP(out, req)
		if out.Code != tc.status || out.Body.String() != tc.body {
			t.Errorf("%s %s: %d %s", tc.method, tc.path, out.Code, out.Body)
		}
	}
}

func TestAgentListRejectsInvalidPaginationBeforeLookup(t *testing.T) {
	router := gin.New()
	registerAgentRoutes(router.Group("/v1/boxes", AgentAuthentication("secret")), t.Context(), func(context.Context, string) (*boxlite.Box, error) {
		t.Fatal("invalid request reached the SDK")
		return nil, nil
	})
	for _, path := range []string{"/v1/boxes/b/agents", "/v1/boxes/b/agents/a/turns"} {
		for _, query := range []string{"pageSize=0", "pageSize=1001", "pageSize=x", "pageSize=1&pageSize=2", "pageToken=", "pageToken=a&pageToken=b", "pageToken=%", "extra=1"} {
			req := httptest.NewRequest("GET", path+"?"+query, nil)
			req.Header.Set("Authorization", "Bearer secret")
			out := httptest.NewRecorder()
			router.ServeHTTP(out, req)
			var e agentErrorResponse
			if out.Code != 400 || json.Unmarshal(out.Body.Bytes(), &e) != nil || e.Error.Code != "invalid_argument" {
				t.Errorf("%s?%s: %d %s", path, query, out.Code, out.Body)
			}
		}
	}
}

func TestAgentCreateInstructionsAtSDKBoundary(t *testing.T) {
	for _, tc := range []struct{ name, config, want string }{
		{"omitted", `{}`, ""},
		{"null", `{"instructions":null}`, ""},
		{"empty string", `{"instructions":""}`, `""`},
		{"nonempty string", `{"instructions":"be concise"}`, `"be concise"`},
	} {
		t.Run(tc.name, func(t *testing.T) {
			const path = "/v1/boxes/box1/agents"
			router := newAgentSDKRouter(t, func(w http.ResponseWriter, r *http.Request) {
				w.Header().Set("Content-Type", "application/json")
				switch r.URL.Path {
				case "/v1/boxes/box1":
					io.WriteString(w, sdkBoxRecord)
				case path:
					var body struct {
						Options struct{ Config map[string]json.RawMessage }
					}
					if err := json.NewDecoder(r.Body).Decode(&body); err != nil {
						t.Error(err)
					}
					if got := string(body.Options.Config["instructions"]); got != tc.want {
						t.Errorf("upstream instructions = %q, want %q", got, tc.want)
					}
					w.WriteHeader(http.StatusCreated)
					io.WriteString(w, sdkAgentRecord)
				default:
					t.Errorf("unexpected SDK path %s", r.URL.Path)
					http.NotFound(w, r)
				}
			})
			req := httptest.NewRequest(http.MethodPost, path, strings.NewReader(`{"agent":"opencode","options":{"config":`+tc.config+`}}`))
			req.Header.Set("Authorization", "Bearer secret")
			out := httptest.NewRecorder()
			router.ServeHTTP(out, req)
			if out.Code != http.StatusCreated {
				t.Fatalf("create returned %d: %s", out.Code, out.Body)
			}
		})
	}
}

func TestAgentResourceRejectedBeforeSDK(t *testing.T) {
	router := gin.New()
	group := router.Group("/v1/boxes", AgentAuthentication("secret"))
	agentResourceSDK{}.register(group, func(context.Context, string) (*boxlite.Box, error) {
		t.Fatal("lookup before authorization and validation")
		return nil, nil
	})
	const path = "/v1/boxes/box1/agents"
	type testCase struct {
		method, path, body, token string
		status                    int
	}
	cases := []testCase{
		{"POST", path, "{}", "", 401},
		{"GET", path + "/session", "", "", 401},
	}
	for _, body := range []string{
		`{}`, `{"agent":null}`, `{"Agent":"a"}`, `{"agent":"a","x":1}`, `{"agent":"a"}{}`,
		`{"agent":"a","agent":"b"}`, `{"agent":"a","options":null}`, `{"agent":"a","options":{"cwd":null}}`,
		`{"agent":"a","options":{"Cwd":""}}`, `{"agent":"a","options":{"config":null}}`,
	} {
		cases = append(cases, testCase{"POST", path, body, "Bearer secret", 400})
	}
	for _, config := range []string{`{"model":1}`, `{"instructions":false}`, `{"mcp":null}`, `{"tools":[null]}`, `{"tools":[1]}`, `{"tools":[],"tools":[]}`, `{"extra":1}`} {
		body := `{"agent":"a","options":{"config":` + config + `}}`
		cases = append(cases, testCase{"POST", path, body, "Bearer secret", 400})
	}
	for _, tc := range cases {
		out := httptest.NewRecorder()
		req := httptest.NewRequest(tc.method, tc.path, strings.NewReader(tc.body))
		req.Header.Set("Authorization", tc.token)
		router.ServeHTTP(out, req)
		var envelope agentErrorResponse
		if err := json.Unmarshal(out.Body.Bytes(), &envelope); err != nil || out.Code != tc.status || envelope.Error.Code == "" {
			t.Errorf("%s %s: %d %s", tc.method, tc.body, out.Code, out.Body)
		}
	}
	out := httptest.NewRecorder()
	req := httptest.NewRequest("POST", path, strings.NewReader(`{"agent":"a"}`))
	req.Header.Set("Authorization", "Bearer secret")
	req.Header.Add("Idempotency-Key", "one")
	req.Header.Add("Idempotency-Key", "two")
	router.ServeHTTP(out, req)
	if out.Code != 400 {
		t.Errorf("duplicate key: %d %s", out.Code, out.Body)
	}
}

// Exercise identities, config and snapshot fields through Go, C and the Rust REST backend.
func TestAgentResourceForwarding(t *testing.T) {
	const boxPath = "/v1/boxes/box1"
	const collection = boxPath + "/agents"
	const member = collection + "/s%2B%2F1"
	const create = `{"agent":"opencode","options":{"cwd":"","config":{"instructions":"","permissions":{"a":false},"limits":0,"tools":[],"mcp":[]}}}`
	const stateRecord = `{"id":"s+/1","status":"busy","cursor":"c","active_turn_id":"turn","queued_turn_ids":["next"],"requests":[{"id":"req","turn_id":"turn","kind":{"type":"question","text":"continue?","schema":null}}],"steering":[]}`
	const config = `{"model":"test","reasoning":"","tools":[],"mcp":[],"permissions":{"n":9007199254740993}}`
	const caps = `{"operations":["agent.send"],"input_kinds":["text"],"max_queued_turns":0,"max_pending_steering":null,"idempotency_retention_seconds":0.125}`

	for _, tc := range []struct {
		name, method, path, input, state string
		count, status                    int
		fail                             string
	}{
		{"create without state", "POST", collection, create, "null", 1, 201, ""},
		{"get resolves each time", "GET", member, "", stateRecord, 2, 200, ""},
		{"empty cursor", "GET", member, "", strings.Replace(stateRecord, `"cursor":"c","active_turn_id":"turn"`, `"cursor":"","active_turn_id":null`, 1), 1, 200, ""},
		{"empty active turn", "GET", member, "", strings.Replace(stateRecord, `"cursor":"c","active_turn_id":"turn"`, `"cursor":null,"active_turn_id":""`, 1), 1, 200, ""},
		{"wrong agent", "GET", member, "", "null", 1, 404, "resolve"},
		{"box missing", "GET", member, "", "null", 1, 404, "box"},
		{"create in missing box", "POST", collection, create, "null", 1, 404, "box"},
		{"create conflict", "POST", collection, create, "null", 1, 409, "resolve"},
		{"state unavailable after create", "POST", collection, create, "null", 1, 503, "state"},
		{"unsupported config after create", "POST", collection, create, "null", 1, 400, "metadata"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			resource := `{"id":"s+/1","agent":"opencode","state":` + tc.state + `,"config":` + config + `,"capabilities":` + caps + `}`
			var mu sync.Mutex
			var calls []string
			router, group, lookup, _ := agentSDKTestGroup(t, func(w http.ResponseWriter, r *http.Request) {
				path := r.URL.EscapedPath()
				mu.Lock()
				calls = append(calls, r.Method+" "+path)
				mu.Unlock()
				w.Header().Set("Content-Type", "application/json")
				switch path {
				case boxPath:
					if tc.fail == "box" {
						w.WriteHeader(404)
						io.WriteString(w, `{"error":{"code":"not_found","type":"NotFoundError","message":"no box"}}`)
						return
					}
					io.WriteString(w, sdkBoxRecord)
				case tc.path:
					if r.Method == "POST" {
						body, err := io.ReadAll(r.Body)
						if err != nil || r.Header.Get("Idempotency-Key") != "resource-key" {
							t.Errorf("upstream create key=%q err=%v", r.Header.Get("Idempotency-Key"), err)
						}
						checkAgentJSON(t, string(body), create)
					}
					if tc.fail == "resolve" {
						w.WriteHeader(tc.status)
						if tc.status == 409 {
							io.WriteString(w, `{"error":{"code":"invalid_state","type":"InvalidStateError","message":"conflict"}}`)
						} else {
							io.WriteString(w, `{"error":{"code":"not_found","type":"NotFoundError","message":"no agent"}}`)
						}
						return
					}
					io.WriteString(w, resource)
				default:
					t.Errorf("unexpected SDK path %s", path)
					http.NotFound(w, r)
				}
			})
			sdk := agentResources()
			if tc.fail == "state" {
				sdk.state = func(*boxlite.Agent) (*boxlite.AgentStateWithPresence, error) { return nil, context.DeadlineExceeded }
			}
			if tc.fail == "metadata" {
				sdk.config = func(*boxlite.Agent) (*boxlite.AgentConfigWithPresence, error) {
					return nil, &boxlite.Error{Code: boxlite.ErrUnsupported, Message: "config unsupported"}
				}
			}
			sdk.register(group, lookup)
			var wantCalls []string
			for range tc.count {
				req := httptest.NewRequest(tc.method, tc.path, strings.NewReader(tc.input))
				req.Header.Set("Authorization", "Bearer secret")
				req.Header.Set("Idempotency-Key", "resource-key")
				req.Header.Set("X-Request-ID", "trace")
				out := httptest.NewRecorder()
				router.ServeHTTP(out, req)
				wantCalls = append(wantCalls, "GET "+boxPath)
				if tc.fail != "box" {
					wantCalls = append(wantCalls, tc.method+" "+tc.path)
				}
				wantLocation := ""
				if tc.status == 201 {
					wantLocation = member
				}
				if out.Code != tc.status || out.Header().Get("Location") != wantLocation {
					t.Fatalf("status=%d location=%q body=%s", out.Code, out.Header().Get("Location"), out.Body)
				}
				if tc.fail == "" {
					checkAgentJSON(t, out.Body.String(), resource)
				} else {
					var envelope agentErrorResponse
					want := map[int]string{404: "not_found", 400: "unsupported", 409: "invalid_state", 503: "upstream_unavailable"}[tc.status]
					if err := json.Unmarshal(out.Body.Bytes(), &envelope); err != nil || envelope.Error.Code != want || envelope.Error.RequestID == nil || *envelope.Error.RequestID != "trace" {
						t.Errorf("error envelope: %s", out.Body)
					}
				}
			}
			mu.Lock()
			defer mu.Unlock()
			if !reflect.DeepEqual(calls, wantCalls) {
				t.Errorf("SDK calls %v, want %v", calls, wantCalls)
			}
		})
	}
}
