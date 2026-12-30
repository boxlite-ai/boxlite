// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package controllers

import (
	"context"
	"encoding/json"
	"io"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"reflect"
	"strings"
	"sync"
	"testing"

	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/pkg/api/middlewares"
	"github.com/gin-gonic/gin"
	sloggin "github.com/samber/slog-gin"
)

const sdkBoxRecord = `{"box_id":"box1","name":"test","status":"configured","created_at":"2026-07-14T00:00:00Z","updated_at":"2026-07-14T00:00:00Z","pid":null,"image":"alpine","cpus":1,"memory_mib":256}`
const sdkAgentRecord = `{"id":"session","agent":"opencode","state":null,"config":{"tools":[],"mcp":[]},"capabilities":{"operations":["agent.send"],"input_kinds":["text"],"max_queued_turns":null,"max_pending_steering":null,"idempotency_retention_seconds":null}}`

// Only the SDK's upstream HTTP service is substituted; requests traverse the
// runner routes, Go binding, C ABI and Rust REST backend.
func newAgentSDKRouter(t *testing.T, upstream http.HandlerFunc) http.Handler {
	t.Helper()
	router, group, lookup, _ := agentSDKTestGroup(t, upstream)
	registerAgentRoutes(group, context.Background(), lookup)
	return router
}

func agentSDKTestGroup(t *testing.T, upstream http.HandlerFunc) (http.Handler, *gin.RouterGroup, agentBoxLookup, *boxlite.Runtime) {
	t.Helper()
	server := httptest.NewServer(upstream)
	t.Cleanup(server.Close)
	rt, err := boxlite.NewRest(boxlite.BoxliteRestOptions{URL: server.URL})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { rt.Close() })
	router := gin.New()
	handler := middlewares.WithAgentPathRouting(router)
	return handler, router.Group("/v1/boxes", AgentAuthentication("secret")), func(ctx context.Context, id string) (*boxlite.Box, error) {
		box, err := rt.Get(ctx, id)
		if err == nil {
			t.Cleanup(func() { box.Close() })
		}
		return box, err
	}, rt
}

func TestAgentPathParametersDecodeOnce(t *testing.T) {
	const boxLookup = "/v1/boxes/box+one"
	const agent = "/v1/boxes/box1/agents/session+one"
	const turn = agent + "/turns/t/1%2F"
	router := newAgentSDKRouter(t, func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		switch r.URL.Path {
		case boxLookup:
			io.WriteString(w, sdkBoxRecord)
		case agent:
			io.WriteString(w, strings.Replace(sdkAgentRecord, `"id":"session"`, `"id":"session+one"`, 1))
		case turn:
			io.WriteString(w, `{"id":"t/1%2F","agent_id":"session+one","status":"running","cursor":null,"result":null,"requests":[],"steering":[]}`)
		default:
			t.Errorf("unexpected upstream path %q", r.URL.Path)
			http.NotFound(w, r)
		}
	})
	req := httptest.NewRequest(http.MethodGet, boxLookup+"/ag%65nts/session+one/tur%6Es/t%2F1%252F", nil)
	req.Header.Set("Authorization", "Bearer secret")
	out := httptest.NewRecorder()
	router.ServeHTTP(out, req)
	if out.Code != http.StatusOK || !strings.Contains(out.Body.String(), `"id":"t/1%2F"`) {
		t.Fatalf("status=%d body=%s", out.Code, out.Body)
	}
}

func TestAgentRejectsNULInParentBoxBeforeLookup(t *testing.T) {
	router := newAgentSDKRouter(t, func(w http.ResponseWriter, r *http.Request) {
		t.Errorf("SDK lookup reached %q", r.URL.Path)
		http.NotFound(w, r)
	})
	for _, tc := range []struct{ method, path, body string }{
		{"GET", "/v1/boxes/box1%00suffix/agents/session", ""},
		{"POST", "/v1/boxes/box1%00suffix/agents", `{"agent":"opencode"}`},
	} {
		req := httptest.NewRequest(tc.method, tc.path, strings.NewReader(tc.body))
		req.Header.Set("Authorization", "Bearer secret")
		out := httptest.NewRecorder()
		router.ServeHTTP(out, req)
		if out.Code != http.StatusBadRequest || !strings.Contains(out.Body.String(), `"code":"invalid_argument"`) {
			t.Errorf("%s status=%d body=%s", tc.method, out.Code, out.Body)
		}
	}
}

func TestAgentJSONBodySizeLimit(t *testing.T) {
	const limit = 2 << 20
	const start, end = `{"text":"`, `"}`
	for _, tc := range []struct {
		name         string
		size, status int
		chunked      bool
	}{
		{"exact limit", limit, http.StatusNotFound, false},
		{"oversized with length", limit + 1, http.StatusRequestEntityTooLarge, false},
		{"oversized chunked", limit + 1, http.StatusRequestEntityTooLarge, true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			router := gin.New()
			group := router.Group("/v1/boxes", AgentAuthentication("secret"))
			lookups := 0
			registerAgentRoutes(group, context.Background(), func(context.Context, string) (*boxlite.Box, error) {
				lookups++
				return nil, &boxlite.Error{Code: boxlite.ErrNotFound, Message: "box not found"}
			})
			body := start + strings.Repeat("x", tc.size-len(start)-len(end)) + end
			req := httptest.NewRequest(http.MethodPost, "/v1/boxes/box1/agents/session/turns", strings.NewReader(body))
			req.Header.Set("Authorization", "Bearer secret")
			if tc.chunked {
				req.ContentLength = -1
				req.TransferEncoding = []string{"chunked"}
			}
			out := httptest.NewRecorder()
			router.ServeHTTP(out, req)
			wantLookups := 0
			if tc.status == http.StatusNotFound {
				wantLookups = 1
			}
			if out.Code != tc.status || lookups != wantLookups {
				t.Fatalf("status=%d lookups=%d body=%s", out.Code, lookups, out.Body)
			}
			if tc.status == http.StatusRequestEntityTooLarge && !strings.Contains(out.Body.String(), `"code":"resource_exhausted"`) {
				t.Fatalf("body=%s", out.Body)
			}
		})
	}
}

func TestAgentPOSTRejectsUnfinishedRequestBody(t *testing.T) {
	router := gin.New()
	router.Use(PreserveAgentResponseWriter, sloggin.New(slog.New(slog.DiscardHandler)))
	group := router.Group("/v1/boxes", AgentAuthentication("secret"))
	registerAgentRoutes(group, t.Context(), func(context.Context, string) (*boxlite.Box, error) {
		t.Error("invalid request reached the SDK lookup")
		return nil, &boxlite.Error{Code: boxlite.ErrNotFound, Message: "box not found"}
	})
	const request = "POST /v1/boxes/box1/agents/session/turns HTTP/1.1\r\n" +
		"Host: localhost\r\nContent-Length: 3\r\n"
	t.Run("invalid idempotency key", func(t *testing.T) {
		checkAgentHTTPRejectionCloses(t, router, request+
			"Authorization: Bearer secret\r\nIdempotency-Key: first\r\nIdempotency-Key: second\r\n\r\n",
			http.StatusBadRequest, "invalid_argument", "invalid idempotency key")
	})
	t.Run("unauthorized", func(t *testing.T) {
		checkAgentHTTPRejectionCloses(t, router, request+"Authorization: Bearer wrong\r\n\r\n",
			http.StatusUnauthorized, "unauthenticated", "unauthorized")
	})
}

func TestAgentTurnForwardingThroughSDK(t *testing.T) {
	const boxPath = "/v1/boxes/box1"
	const agentPath = boxPath + "/agents/session"
	const turns = agentPath + "/turns"
	const respond = agentPath + "/requests/req1/respond"
	const location = turns + "/t%2B%2F1"
	const queued = `{"id":"t+/1","agent_id":"session","status":"queued","cursor":null,"result":null,"requests":[],"steering":[]}`
	const finished = `{"id":"t+/1","agent_id":"session","status":"completed","cursor":"c1",
		"result":{"turn_id":"t+/1","status":"completed","outcome":"answer","text":"done","error":null,"data":{"n":9007199254740993},"usage":null,"artifacts":[]},
		"requests":[{"id":"q","turn_id":"t+/1","kind":{"type":"question","text":"","schema":null}},{"id":"p","turn_id":"t+/1","kind":{"type":"permission","tool":"tool","arguments":{"n":0}}}],
		"steering":[{"id":"s","turn_id":"t+/1","status":"applied"}]}`
	const send = `{"text":"","options":{"mode":"reject","data":{"n":9007199254740993,"child":null}}}`
	const chosen = `{"text":"hi","options":{"model":"p/m","reasoning":"high"}}`
	const failed = `{"id":"t+/1","agent_id":"session","status":"failed","cursor":null,
		"result":{"turn_id":"t+/1","status":"failed","outcome":null,"text":null,"error":"timeout","data":null,"usage":null,"artifacts":[]},
		"requests":[],"steering":[]}`
	const deny = `{"response":{"type":"permission","approved":false}}`
	const answer = `{"response":{"type":"answer","text":"yes","data":0}}`
	for _, tc := range []struct {
		name, method, path, input, remoteBody, snapshot, location string
		status                                                    int
	}{
		{"send", "POST", turns, send, send, queued, location, 201},
		{"default send", "POST", turns, `{"text":"hello"}`, `{"text":"hello"}`, queued, location, 201},
		{"send with a model", "POST", turns, chosen, chosen, queued, location, 201},
		{"get escaped turn", "GET", location, "", "", finished, "", 200},
		{"present empty result text", "GET", location, "", "", strings.Replace(finished, `"text":"done"`, `"text":""`, 1), "", 200},
		{"present empty cursor on send", "POST", turns, send, send, strings.Replace(queued, `"cursor":null`, `"cursor":""`, 1), location, 201},
		{"null result text and nonempty error", "GET", location, "", "", failed, "", 200},
		{"present empty error on respond", "POST", respond, deny, deny, strings.Replace(failed, `"error":"timeout"`, `"error":""`, 1), "", 200},
		{"deny", "POST", respond, deny, deny, queued, "", 200},
		{"answer", "POST", respond, answer, answer, finished, "", 200},
		{"unsupported response", "POST", respond, deny, deny, `{"error":{"message":"not supported","type":"UnsupportedError","code":"unsupported"}}`, "", 400},
		{"wrong turn", "GET", turns + "/other", "", "", `{"error":{"message":"no turn","type":"NotFoundError","code":"not_found"}}`, "", 404},
		{"send rejected", "POST", turns, send, send, `{"error":{"message":"agent busy","type":"InvalidStateError","code":"invalid_state"}}`, "", 409},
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
				case boxPath:
					io.WriteString(w, sdkBoxRecord)
				case agentPath:
					io.WriteString(w, sdkAgentRecord)
				case tc.path:
					if tc.method == "POST" {
						if r.Header.Get("Idempotency-Key") != "request-1" {
							t.Error("missing SDK retry key")
						}
						body, err := io.ReadAll(r.Body)
						if err != nil {
							t.Error(err)
						}
						checkAgentJSON(t, string(body), tc.remoteBody)
					}
					w.WriteHeader(tc.status)
					io.WriteString(w, tc.snapshot)
				default:
					http.NotFound(w, r)
				}
			})
			req := httptest.NewRequest(tc.method, tc.path, strings.NewReader(tc.input))
			req.Header.Set("Authorization", "Bearer secret")
			if tc.method == "POST" {
				req.Header.Set("Idempotency-Key", "request-1")
			}
			req.Header.Set("X-Request-ID", "trace")
			out := httptest.NewRecorder()
			router.ServeHTTP(out, req)
			if out.Code != tc.status || out.Header().Get("Location") != tc.location {
				t.Fatalf("status=%d location=%q body=%s", out.Code, out.Header().Get("Location"), out.Body)
			}
			if tc.status < 400 {
				checkAgentJSON(t, out.Body.String(), tc.snapshot)
			} else {
				var envelope agentErrorResponse
				want := map[int]string{400: "unsupported", 404: "not_found", 409: "invalid_state"}[tc.status]
				if err := json.Unmarshal(out.Body.Bytes(), &envelope); err != nil || envelope.Error.Code != want || envelope.Error.RequestID == nil || *envelope.Error.RequestID != "trace" {
					t.Errorf("error envelope: %s", out.Body)
				}
			}
			mu.Lock()
			defer mu.Unlock()
			if want := []string{"GET " + boxPath, "GET " + agentPath, tc.method + " " + tc.path}; !reflect.DeepEqual(calls, want) {
				t.Errorf("SDK calls %v, want %v", calls, want)
			}
		})
	}
}

func TestAgentTurnAuthenticationAndRetryKeyBeforeLookup(t *testing.T) {
	router := gin.New()
	registerAgentRoutes(router.Group("/v1/boxes", AgentAuthentication("secret")), context.Background(), func(context.Context, string) (*boxlite.Box, error) {
		t.Fatal("rejected request reached box lookup")
		return nil, nil
	})
	for _, tc := range []struct{ method, suffix, body string }{
		{"GET", "/turns/t", ""},
		{"POST", "/turns", `{"text":"go"}`},
		{"POST", "/requests/r/respond", `{"response":{"type":"permission","approved":false}}`},
	} {
		path := "/v1/boxes/b/agents/a" + tc.suffix
		out := httptest.NewRecorder()
		router.ServeHTTP(out, httptest.NewRequest(tc.method, path, strings.NewReader(tc.body)))
		if out.Code != 401 {
			t.Errorf("%s %s: %d", tc.method, path, out.Code)
		}
		if tc.method == "POST" {
			req := httptest.NewRequest(tc.method, path, strings.NewReader(tc.body))
			req.Header.Set("Authorization", "Bearer secret")
			req.Header.Add("Idempotency-Key", "one")
			req.Header.Add("Idempotency-Key", "two")
			out = httptest.NewRecorder()
			router.ServeHTTP(out, req)
			if out.Code != 400 {
				t.Errorf("%s duplicate retry key: %d", path, out.Code)
			}
		}
	}
}

func checkAgentJSON(t *testing.T, got, want string) {
	t.Helper()
	parse := func(s string) any {
		d := json.NewDecoder(strings.NewReader(s))
		d.UseNumber()
		var value any
		if err := d.Decode(&value); err != nil {
			t.Errorf("invalid JSON %q: %v", s, err)
		}
		return value
	}
	if !reflect.DeepEqual(parse(got), parse(want)) {
		t.Errorf("JSON = %s, want %s", got, want)
	}
}

func TestAgentTurnInputRejectedBeforeSDK(t *testing.T) {
	router := gin.New()
	registerAgentRoutes(router.Group("/v1/boxes", AgentAuthentication("secret")), context.Background(), func(context.Context, string) (*boxlite.Box, error) {
		t.Fatal("invalid request reached the SDK")
		return nil, nil
	})
	for path, bodies := range map[string][]string{
		"/turns":              {`{}`, `{"Text":"x"}`, `{"text":null}`, `{"text":"x"}{}`, `{"text":"x","options":null}`, `{"text":"x","options":{"model":""}}`, `{"text":"x","options":{"model":null}}`, `{"text":"x","options":{"reasoning":1}}`, `{"text":"x","options":{"mode":""}}`, `{"text":"x","options":{"mode":null}}`, `{"text":"x","options":{"other":0}}`},
		"/requests/r/respond": {`{"response":null}`, `{"response":{"type":"answer","text":"yes","approved":true}}`, `{"response":{"type":"permission"}}`, `{"response":{"type":"permission","approved":null}}`, `{"response":{"type":"permission","approved":false,"approved":true}}`, `{"response":{"type":"permission","approved":false,"data":null}}`, `{"response":{"type":"other"}}`},
	} {
		for _, body := range bodies {
			req := httptest.NewRequest("POST", "/v1/boxes/b/agents/a"+path, strings.NewReader(body))
			req.Header.Set("Authorization", "Bearer secret")
			out := httptest.NewRecorder()
			router.ServeHTTP(out, req)
			if out.Code != 400 || !strings.Contains(out.Body.String(), `"code":"invalid_argument"`) {
				t.Errorf("%s => %d %s", body, out.Code, out.Body)
			}
		}
	}
}

func TestAgentParentResolutionThroughSDK(t *testing.T) {
	const box = "/v1/boxes/box1"
	const agent = box + "/agents/session"
	const turn = agent + "/turns/t1"
	const missing = `{"error":{"code":"not_found","type":"NotFoundError","message":"missing resource"}}`
	const foreignTurn = `{"id":"t1","agent_id":"different","status":"running","cursor":null,"result":null,"requests":[],"steering":[]}`
	for _, tc := range []struct {
		name, method, path, input string
		calls                     []string
		lastResponse              string
		upstreamStatus, status    int
	}{
		{"missing box", "POST", "/v1/boxes/other/agents/session/close", "", []string{"GET /v1/boxes/other"}, missing, 404, 404},
		{"agent outside box", "POST", agent + "/close", "", []string{"GET " + box, "GET " + agent}, missing, 404, 404},
		{"turn snapshot belongs to another agent", "POST", turn + "/interrupt", "", []string{"GET " + box, "GET " + agent, "GET " + turn}, foreignTurn, 200, 500},
		{"request outside agent", "POST", agent + "/requests/r1/respond", `{"response":{"type":"answer","text":"yes"}}`,
			[]string{"GET " + box, "GET " + agent, "POST " + agent + "/requests/r1/respond"}, missing, 404, 404},
	} {
		t.Run(tc.name, func(t *testing.T) {
			var mu sync.Mutex
			var calls []string
			router := newAgentSDKRouter(t, func(w http.ResponseWriter, r *http.Request) {
				call := r.Method + " " + r.URL.Path
				mu.Lock()
				calls = append(calls, call)
				mu.Unlock()
				w.Header().Set("Content-Type", "application/json")
				switch call {
				case tc.calls[len(tc.calls)-1]:
					w.WriteHeader(tc.upstreamStatus)
					io.WriteString(w, tc.lastResponse)
				case "GET " + box:
					io.WriteString(w, sdkBoxRecord)
				case "GET " + agent:
					io.WriteString(w, sdkAgentRecord)
				default:
					t.Errorf("unexpected upstream call %s", call)
					http.NotFound(w, r)
				}
			})
			req := httptest.NewRequest(tc.method, tc.path, strings.NewReader(tc.input))
			req.Header.Set("Authorization", "Bearer secret")
			out := httptest.NewRecorder()
			router.ServeHTTP(out, req)
			var envelope agentErrorResponse
			code := map[int]string{404: "not_found", 500: "internal"}[tc.status]
			if err := json.Unmarshal(out.Body.Bytes(), &envelope); err != nil || out.Code != tc.status || envelope.Error.Code != code {
				t.Errorf("status %d body %s", out.Code, out.Body)
			}
			mu.Lock()
			defer mu.Unlock()
			if !reflect.DeepEqual(calls, tc.calls) {
				t.Errorf("SDK calls %v, want %v", calls, tc.calls)
			}
		})
	}
}

func TestAgentTurnLocationPreservesParentID(t *testing.T) {
	const box = "/v1/boxes/box1"
	const agentID = "session+one"
	const turns = box + "/agents/" + agentID + "/turns"
	const resource = `{"id":"session+one","agent":"opencode","state":null,"config":{"tools":[],"mcp":[]},"capabilities":{"operations":[],"input_kinds":[]}}`
	const turn = `{"id":"t/1","agent_id":"session+one","status":"queued","cursor":null,"result":null,"requests":[],"steering":[]}`
	router := newAgentSDKRouter(t, func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		switch r.Method + " " + r.URL.Path {
		case "GET " + box:
			io.WriteString(w, sdkBoxRecord)
		case "GET " + box + "/agents/" + agentID:
			io.WriteString(w, resource)
		case "POST " + turns, "GET " + turns + "/t/1":
			io.WriteString(w, turn)
		default:
			http.NotFound(w, r)
		}
	})
	do := func(method, path, body string) *httptest.ResponseRecorder {
		t.Helper()
		req := httptest.NewRequest(method, path, strings.NewReader(body))
		req.Header.Set("Authorization", "Bearer secret")
		out := httptest.NewRecorder()
		router.ServeHTTP(out, req)
		return out
	}
	created := do("POST", turns, `{"text":"hi"}`)
	location := created.Header().Get("Location")
	if created.Code != 201 || location == "" {
		t.Fatalf("send: %d %s", created.Code, created.Body)
	}
	got := do("GET", location, "")
	if got.Code != 200 {
		t.Fatalf("following Location %q: %d %s", location, got.Code, got.Body)
	}
	checkAgentJSON(t, got.Body.String(), turn)
}
