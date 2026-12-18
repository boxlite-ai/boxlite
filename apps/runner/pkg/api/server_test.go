// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package api

import (
	"bytes"
	"context"
	"encoding/json"
	"io"
	"log/slog"
	"net"
	"net/http"
	"strings"
	"testing"
	"time"

	"github.com/boxlite-ai/runner/cmd/runner/config"
)

func TestApiServerRejectsOccupiedListener(t *testing.T) {
	t.Setenv("BOXLITE_LISTEN_HOST", "127.0.0.1")
	held, err := net.Listen("tcp4", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	defer held.Close()
	server := NewApiServer(ApiServerConfig{
		Logger:  slog.New(slog.NewTextHandler(io.Discard, nil)),
		ApiPort: held.Addr().(*net.TCPAddr).Port,
	})
	err = server.Start(context.Background())
	if err == nil || !strings.Contains(err.Error(), "already in use") {
		t.Fatalf("Start on an occupied address = %v", err)
	}
}

func TestApiServerListensOnConfiguredHost(t *testing.T) {
	t.Setenv("BOXLITE_LISTEN_HOST", "127.0.0.1")
	t.Setenv("BOXLITE_API_URL", "http://127.0.0.1")
	t.Setenv("BOXLITE_RUNNER_TOKEN", "listener-test")
	t.Setenv("RUNNER_DOMAIN", "127.0.0.1")
	t.Setenv("ENVIRONMENT", "production")
	if _, err := config.GetConfig(); err != nil {
		t.Fatal(err)
	}
	held, err := net.Listen("tcp4", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	address := held.Addr().String()
	port := held.Addr().(*net.TCPAddr).Port
	held.Close()
	var requestLogs bytes.Buffer
	server := NewApiServer(ApiServerConfig{
		Logger:      slog.New(slog.NewJSONHandler(&requestLogs, nil)),
		ApiPort:     port,
		ApiToken:    "listener-test",
		LogRequests: true,
	})
	done := make(chan error, 1)
	go func() { done <- server.Start(context.Background()) }()
	client := &http.Client{Timeout: time.Second}
	deadline := time.Now().Add(5 * time.Second)
	for time.Now().Before(deadline) {
		select {
		case err := <-done:
			t.Fatalf("Start exited before readiness: %v", err)
		default:
		}
		response, err := client.Get("http://" + address + "/")
		if err == nil {
			response.Body.Close()
			t.Run("route contracts", func(t *testing.T) {
				testRunnerRouteContracts(t, client, "http://"+address)
			})
			server.Stop()
			select {
			case <-server.streamCtx.Done():
			default:
				t.Fatal("Stop did not signal agent streams")
			}
			<-done
			if !strings.Contains(requestLogs.String(), `"params":{"boxId":"a+b,c"}`) {
				t.Error("Box route did not preserve the literal plus in a+b,c")
			}
			if response.StatusCode != http.StatusOK {
				t.Fatalf("health status = %d", response.StatusCode)
			}
			return
		}
		time.Sleep(10 * time.Millisecond)
	}
	t.Fatal("Runner listener did not become healthy")
}

func testRunnerRouteContracts(t *testing.T, client *http.Client, baseURL string) {
	t.Helper()
	for _, tc := range []struct {
		name, method, path, token, body string
		status                          int
		code                            string
		agent                           bool
	}{
		{"box info", "GET", "/boxes/box", "", "", 401, "unauthenticated", false},
		{"escaped box name", "GET", "/boxes/a+b%2Cc", "", "", 401, "unauthenticated", false},
		{"exec", "POST", "/v1/boxes/box/exec", "", "", 401, "unauthenticated", false},
		{"encoded static segment", "GET", "/v1/boxes/box/%65xecutions", "", "", 401, "unauthenticated", false},
		{"encoded slash in legacy route", "GET", "/v1/boxes/box%2Fother/executions", "", "", 404, "", false},
		{"encoded slash across route boundary", "GET", "/v1/boxes/box%2Fagents/session", "", "", 404, "", false},
		{"files", "GET", "/v1/boxes/box/files?path=%2Ftmp%2Ffile", "", "", 401, "unauthenticated", false},
		{"agent events", "GET", "/v1/boxes/box/agents/a%2Fb/events", "", "", 401, "unauthenticated", true},
		{"agent turn", "GET", "/v1/boxes/box/agents/agent/turns/turn", "wrong", "", 401, "unauthenticated", true},
		{"agent close", "POST", "/v1/boxes/box/agents/agent/close", "listener-test", "{} {}", 400, "invalid_argument", true},
		{"agent send", "POST", "/v1/boxes/box/agents/agent/turns", "listener-test", "{}", 400, "invalid_argument", true},
		{"agent respond", "POST", "/v1/boxes/box/agents/agent/requests/r%2F1/respond", "listener-test", "{}", 400, "invalid_argument", true},
		{"agent steer", "POST", "/v1/boxes/box/agents/agent/turns/t%2F1/steer", "listener-test", "{}", 400, "invalid_argument", true},
		{"agent interrupt", "POST", "/v1/boxes/box/agents/agent/turns/turn/interrupt", "listener-test", "null", 400, "invalid_argument", true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			req, err := http.NewRequest(tc.method, baseURL+tc.path, strings.NewReader(tc.body))
			if err != nil {
				t.Fatal(err)
			}
			if tc.token != "" {
				req.Header.Set("Authorization", "Bearer "+tc.token)
			}
			req.Header.Set("X-Request-Id", "route-trace")
			response, err := client.Do(req)
			if err != nil {
				t.Fatal(err)
			}
			defer response.Body.Close()
			if response.StatusCode != tc.status {
				t.Fatalf("status=%d want=%d", response.StatusCode, tc.status)
			}
			if tc.status == http.StatusNotFound {
				return
			}
			var body struct {
				Code  string `json:"code"`
				Error *struct {
					Code      string `json:"code"`
					RequestID string `json:"request_id"`
				} `json:"error"`
			}
			if err := json.NewDecoder(response.Body).Decode(&body); err != nil {
				t.Fatal(err)
			}
			if tc.agent {
				if body.Error == nil || body.Error.Code != tc.code || body.Error.RequestID != "route-trace" {
					t.Errorf("agent error = %+v", body.Error)
				}
			} else if body.Error != nil || body.Code != tc.code {
				t.Errorf("runner error = %+v", body)
			}
		})
	}
}
