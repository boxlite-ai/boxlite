// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package apiclient

import (
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"reflect"
	"sync"
	"sync/atomic"
	"testing"

	api "github.com/boxlite-ai/boxlite/libs/api-client-go"
	"github.com/boxlite-ai/runner/cmd/runner/config"
)

func TestUpdateBoxStateAllocationRequests(t *testing.T) {
	t.Setenv("BOXLITE_API_URL", "http://127.0.0.1")
	t.Setenv("BOXLITE_RUNNER_TOKEN", "test-token")
	t.Setenv("RUNNER_DOMAIN", "runner.test")
	client, err := GetApiClient()
	if err != nil {
		t.Fatal(err)
	}
	for _, tc := range []struct {
		name string
		want map[string]any
	}{
		{"omitted", map[string]any{"state": "started"}},
		{"reported", map[string]any{"state": "started", "cpu": 2.0, "memoryMib": 2048.0, "disk": 20.0}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			var calls atomic.Int32
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				calls.Add(1)
				if r.Method != http.MethodPut || r.RequestURI != "/box/demo/state" {
					t.Errorf("unexpected request: %s %s", r.Method, r.RequestURI)
				}
				if r.Header.Get("Content-Type") != "application/json" ||
					r.Header.Get("Authorization") != "Bearer test-token" || r.Header.Get(BoxliteSourceHeader) != "runner" {
					t.Error("missing or incorrect Runner request headers")
				}
				var body map[string]any
				if err := json.NewDecoder(r.Body).Decode(&body); err != nil {
					t.Error(err)
				} else if !reflect.DeepEqual(body, tc.want) {
					t.Errorf("got %v, want %v", body, tc.want)
				}
				w.WriteHeader(http.StatusNoContent)
			}))
			defer server.Close()
			client.GetConfig().Servers = api.ServerConfigurations{{URL: server.URL}}
			dto := api.NewUpdateBoxStateDto("started")
			if tc.name == "reported" {
				dto.SetCpu(2)
				dto.SetMemoryMib(2048)
				dto.SetDisk(20)
			}
			if _, err := client.BoxAPI.UpdateBoxState(t.Context(), "demo").UpdateBoxStateDto(*dto).Execute(); err != nil {
				t.Fatal(err)
			}
			if n := calls.Load(); n != 1 {
				t.Fatalf("got %d requests, want one", n)
			}
		})
	}
}

func TestConcurrentRunnerAPIClients(t *testing.T) {
	t.Setenv("BOXLITE_API_URL", "http://127.0.0.1")
	t.Setenv("BOXLITE_RUNNER_TOKEN", "test-token")
	t.Setenv("RUNNER_DOMAIN", "runner.test")
	if _, err := config.GetConfig(); err != nil {
		t.Fatal(err)
	}
	var workers sync.WaitGroup
	start := make(chan struct{})
	for range 2 {
		workers.Go(func() {
			<-start
			client, err := GetApiClient()
			if err != nil || client.GetConfig().DefaultHeader[BoxliteSourceHeader] != "runner" {
				t.Errorf("construct Runner API client: %v", err)
			}
		})
	}
	close(start)
	workers.Wait()
}
