// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package api

import (
	"context"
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
	const listenerToken = "listener-test"
	t.Setenv("BOXLITE_LISTEN_HOST", "127.0.0.1")
	t.Setenv("BOXLITE_API_URL", "http://127.0.0.1")
	t.Setenv("BOXLITE_RUNNER_TOKEN", listenerToken)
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
	server := NewApiServer(ApiServerConfig{
		Logger:   slog.New(slog.NewTextHandler(io.Discard, nil)),
		ApiPort:  port,
		ApiToken: listenerToken,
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
			defer func() { server.Stop(); <-done }()
			if response.StatusCode != http.StatusOK {
				t.Fatalf("health status = %d", response.StatusCode)
			}
			for _, route := range []struct{ method, suffix string }{
				{http.MethodGet, ""},
				{http.MethodGet, "/status"},
				{http.MethodPut, "/snapshot"},
				{http.MethodPut, "/recovery"},
			} {
				for _, authorized := range []bool{false, true} {
					request, err := http.NewRequest(route.method, "http://"+address+"/v1/boxes/box1/network/outbound"+route.suffix, strings.NewReader(`{"mode":"disabled"}`))
					if err != nil {
						t.Fatal(err)
					}
					if route.method == http.MethodPut {
						request.Header.Set("If-Match", `"rev-a"`)
						request.Header.Set("X-Boxlite-Outbound-Revision", "rev-b")
					}
					if route.suffix == "/recovery" {
						request.Header.Set("X-Boxlite-Outbound-Boot", "boot-a")
					}
					want := http.StatusUnauthorized
					if authorized {
						request.Header.Set("Authorization", "Bearer "+listenerToken)
						want = http.StatusInternalServerError
					}
					result, err := client.Do(request)
					if err != nil {
						t.Fatal(err)
					}
					body, err := io.ReadAll(result.Body)
					result.Body.Close()
					if err != nil || result.StatusCode != want || result.Header.Get("ETag") != "" ||
						authorized && !strings.Contains(string(body), "runner instance not initialized") {
						t.Fatalf("%s %s authorized=%v: status=%d body=%s error=%v", route.method, route.suffix, authorized, result.StatusCode, body, err)
					}
				}
			}
			for _, tc := range []struct {
				token string
				want  int
			}{{"", http.StatusUnauthorized}, {"wrong", http.StatusUnauthorized}, {listenerToken, http.StatusBadRequest}} {
				request, err := http.NewRequest(http.MethodPut, "http://"+address+"/v1/boxes/box1/network/outbound/recovery", strings.NewReader(`{"mode":"disabled"}`))
				if err != nil {
					t.Fatal(err)
				}
				if tc.token != "" {
					request.Header.Set("Authorization", "Bearer "+tc.token)
				}
				result, err := client.Do(request)
				if err != nil {
					t.Fatal(err)
				}
				body, err := io.ReadAll(result.Body)
				result.Body.Close()
				if err != nil || result.StatusCode != tc.want || tc.want == http.StatusBadRequest && !strings.Contains(string(body), "one outbound boot identity is required") {
					t.Fatalf("recovery route response = %d %s, want %d, error = %v", result.StatusCode, body, tc.want, err)
				}
			}
			return
		}
		time.Sleep(10 * time.Millisecond)
	}
	t.Fatal("Runner listener did not become healthy")
}
