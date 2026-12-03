package api

import (
	"context"
	"crypto/tls"
	"encoding/json"
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"

	"github.com/boxlite-ai/runner/pkg/api/middlewares"
	"github.com/gin-gonic/gin"
)

func TestProtectedReadinessRequiresNativeRuntime(t *testing.T) {
	const challenge = "8137cc0d-5d3f-43b8-aa32-b9304740269e"
	results := make(chan bool, 1)
	control := httptest.NewTLSServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		var result struct {
			Ready bool `json:"ready"`
		}
		if err := json.NewDecoder(r.Body).Decode(&result); err != nil {
			t.Error(err)
		}
		results <- result.Ready
		w.WriteHeader(http.StatusNoContent)
	}))
	defer control.Close()
	cfg := NewProtectedBootConfig(control.URL+"/api", "test-token")
	cfg.client.Transport = control.Client().Transport
	job := protectedJob{ID: challenge, BoxID: challenge}
	job.Command.Operation = "readiness"
	job.Command.Challenge = challenge
	cfg.runProtectedJob(context.Background(), nil, job, true, challenge)
	select {
	case ready := <-results:
		if ready {
			t.Fatal("the Runner advertised readiness without a native runtime")
		}
	default:
		t.Fatal("the Runner did not return the readiness result")
	}
}

func TestProtectedUDPPolicySurvivesRunnerAuthorization(t *testing.T) {
	var job protectedJob
	const command = `{"command":{"operation":"prepare","key":{"policy":{"revision":"rev","policy":{"mode":"enabled","allow_net":[],"udp":"proxy"}}}}}`
	if err := json.Unmarshal([]byte(command), &job); err != nil {
		t.Fatal(err)
	}
	key := job.Command.Key
	normalizeProtectedKey(&key)
	control := httptest.NewTLSServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		var request struct {
			Key struct {
				Policy struct {
					Policy map[string]json.RawMessage `json:"policy"`
				} `json:"policy"`
			} `json:"key"`
		}
		if err := json.NewDecoder(r.Body).Decode(&request); err != nil {
			t.Error(err)
		}
		if actual := request.Key.Policy.Policy["udp"]; string(actual) != `"proxy"` {
			t.Errorf("Runner authorized policy UDP mode %q, want proxy", actual)
		}
		w.WriteHeader(http.StatusNoContent)
	}))
	defer control.Close()
	cfg := NewProtectedBootConfig(control.URL+"/api", "test-token")
	cfg.client.Transport = control.Client().Transport
	if _, err := cfg.protectedJobRequest(t.Context(), http.MethodPost, "job/authorize", map[string]any{"key": key}, nil, false); err != nil {
		t.Fatal(err)
	}
}

type unreadBody struct{ t *testing.T }

func (b unreadBody) Read([]byte) (int, error) {
	b.t.Error("request body was read before transport authority was established")
	return 0, io.EOF
}

type trackedBootBody struct {
	io.Reader
	read bool
}

func (b *trackedBootBody) Read(p []byte) (int, error) {
	b.read = true
	return b.Reader.Read(p)
}

func TestProtectedBootAcceptsCloudBoxIdentifier(t *testing.T) {
	const token = "fixture"
	cfg := NewProtectedBootConfig("https://control.example/api", token)
	engine := gin.New()
	registerProtectedBoot(engine.Group("/", middlewares.AuthMiddleware(token)), cfg, 0, true)
	for _, boxID := range []string{"aB0cD1eF2gH3", "597da250-c3f6-4276-a0c2-25657a8fdeda", "invalid!id"} {
		t.Run(boxID, func(t *testing.T) {
			body := &trackedBootBody{Reader: strings.NewReader(`{`)}
			req := httptest.NewRequest(http.MethodPost, "https://runner.example.com/v1/boxes/"+boxID+"/network/outbound/bootstrap", body)
			req.Header.Set("Authorization", "Bearer "+token)
			req.Header.Set("X-BoxLite-Runner-Id", "8137cc0d-5d3f-43b8-aa32-b9304740269e")
			res := httptest.NewRecorder()
			engine.ServeHTTP(res, req)
			wantRead := boxID != "invalid!id"
			if res.Code != http.StatusBadRequest || body.read != wantRead {
				t.Fatalf("HTTP status %d, read body %t, want %d and %t", res.Code, body.read, http.StatusBadRequest, wantRead)
			}
		})
	}
}

func TestProtectedBootRejectsBeforeReadingRoute(t *testing.T) {
	cfg := NewProtectedBootConfig("https://control.example/api", "test-token")
	for _, tt := range []struct {
		name                                  string
		version                               int
		configuredTLS, liveTLS, authenticated bool
		want                                  int
	}{
		{"plaintext", 0, true, false, true, http.StatusForbidden},
		{"wrong bearer", 0, true, true, false, http.StatusUnauthorized},
		{"http listener", 0, false, true, true, http.StatusNotFound},
		{"V2", 2, true, true, true, http.StatusNotFound},
	} {
		t.Run(tt.name, func(t *testing.T) {
			engine := gin.New()
			engine.Use(func(ctx *gin.Context) {
				ctx.Next()
				if len(ctx.Errors) > 0 && !ctx.Writer.Written() {
					ctx.Status(http.StatusUnauthorized)
				}
			})
			protected := engine.Group("/", middlewares.AuthMiddleware("test-token"))
			registerProtectedBoot(protected, cfg, tt.version, tt.configuredTLS)
			req := httptest.NewRequest(http.MethodPost, "/v1/boxes/597da250-c3f6-4276-a0c2-25657a8fdeda/network/outbound/bootstrap", unreadBody{t})
			if tt.liveTLS {
				req.TLS = &tls.ConnectionState{}
			}
			if tt.authenticated {
				req.Header.Set("Authorization", "Bearer test-token")
			}
			res := httptest.NewRecorder()
			engine.ServeHTTP(res, req)
			if res.Code != tt.want {
				t.Fatalf("HTTP status %d, want %d", res.Code, tt.want)
			}
		})
	}
}

func TestProtectedBootCapabilityUsesOrdinaryRunnerIdentity(t *testing.T) {
	const runnerID = "8137cc0d-5d3f-43b8-aa32-b9304740269e"
	control := httptest.NewTLSServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path != "/api/runners/protected-bootstrap/identity" || r.Header.Get("Authorization") != "Bearer test-token" {
			w.WriteHeader(http.StatusForbidden)
			return
		}
		_, _ = io.WriteString(w, `{"runner_id":"`+runnerID+`"}`)
	}))
	defer control.Close()
	cfg := NewProtectedBootConfig(control.URL+"/api", "test-token")
	cfg.client.Transport = control.Client().Transport
	engine := gin.New()
	registerProtectedBoot(engine.Group("/", middlewares.AuthMiddleware("test-token")), cfg, 0, true)
	for id, status := range map[string]int{runnerID: http.StatusOK, "wrong-runner": http.StatusForbidden} {
		req := httptest.NewRequest(http.MethodGet, "https://runner.example.com/v1/outbound-proxy/bootstrap", nil)
		req.Header.Set("Authorization", "Bearer test-token")
		req.Header.Set("X-BoxLite-Runner-Id", id)
		res := httptest.NewRecorder()
		engine.ServeHTTP(res, req)
		if res.Code != status {
			t.Fatalf("capability for %s returned %d, want %d", id, res.Code, status)
		}
	}
}

func TestProtectedBootEpochRoutesRejectBeforeReadingBody(t *testing.T) {
	const token = "fixture"
	cfg := NewProtectedBootConfig("https://control.example/api", token)
	for _, test := range []struct {
		name, scheme string
		version      int
		token        string
		status       int
	}{
		{"plaintext", "http", 0, token, http.StatusForbidden},
		{"wrong token", "https", 0, "wrong", http.StatusUnauthorized},
		{"V2", "https", 2, token, http.StatusNotFound},
	} {
		t.Run(test.name, func(t *testing.T) {
			engine := gin.New()
			engine.Use(func(ctx *gin.Context) {
				ctx.Next()
				if len(ctx.Errors) > 0 && !ctx.Writer.Written() {
					ctx.Status(http.StatusUnauthorized)
				}
			})
			registerProtectedBoot(engine.Group("/", middlewares.AuthMiddleware(token)), cfg, test.version, true)
			for _, suffix := range []string{"/bootstrap/prepare", "/bootstrap/retire", "/bootstrap/release-gate", "/bootstrap/seal-gate", "/managed-route"} {
				req := httptest.NewRequest(http.MethodPost, test.scheme+"://runner.example/v1/boxes/597da250-c3f6-4276-a0c2-25657a8fdeda/network/outbound"+suffix, unreadBody{t})
				req.Header.Set("Authorization", "Bearer "+test.token)
				res := httptest.NewRecorder()
				engine.ServeHTTP(res, req)
				if res.Code != test.status {
					t.Errorf("%s returned %d, want %d", suffix, res.Code, test.status)
				}
			}
		})
	}
}
