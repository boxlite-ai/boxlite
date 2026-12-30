// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package poller

import (
	"context"
	"encoding/json"
	"io"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"net/url"
	"sync/atomic"
	"testing"
	"time"

	apiclient "github.com/boxlite-ai/boxlite/libs/api-client-go"
)

// Exercise retries through the generated HTTP client. Each expected path also
// checks that a bad read cannot advance the scan or reach normal polling.
func TestStartupRecoveryReadFailures(t *testing.T) {
	job := apiclient.NewJob("worker", apiclient.JOBTYPE_CREATE_BOX, apiclient.JOBSTATUS_IN_PROGRESS, "BOX", "box", "2026-01-01T00:00:00Z")
	page := func(jobs ...apiclient.Job) *apiclient.PaginatedJobs {
		return apiclient.NewPaginatedJobs(jobs, float32(len(jobs)), 1, 1)
	}
	wrong := *job
	wrong.Id = "other"
	type reply struct {
		path   string
		status int
		body   any
	}
	listed := reply{"/jobs", 200, page(*job)}
	poll := reply{"/jobs/poll", 200, map[string]any{"jobs": []any{}}}
	for _, tc := range []struct {
		name         string
		replies      []reply
		capabilities []string
	}{
		{"already stopped", nil, nil},
		{"shutdown during list failure", []reply{{"/jobs", 503, nil}}, nil},
		{"shutdown during job lookup failure", []reply{listed, {"/jobs/worker", 503, nil}}, nil},
		{"invalid pages retry the same cursor", []reply{{"/jobs", 200, nil}, {"/jobs", 200, page(*job, *job)}, {"/jobs", 200, page()}, poll}, nil},
		{"invalid job reads retry and a deleted job is skipped", []reply{listed, {"/jobs/worker", 200, nil}, {"/jobs/worker", 200, wrong}, {"/jobs/worker", 404, nil}, poll}, nil},
		{"stale dual stack", []reply{listed, {"/jobs/worker", 404, nil}, poll}, []string{"extended-outbound", "checkpoint-migration-v2", "extended_dual_stack"}},
		{"capable startup reads", []reply{listed, {"/jobs/worker", 404, nil}, poll}, []string{"extended-outbound", "checkpoint-migration-v2"}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Setenv("BOXLITE_GCP_NETWORK", "")
			t.Setenv("BOXLITE_GUEST_DUAL_STACK", "")
			ctx, cancel := context.WithTimeout(t.Context(), 10*time.Second)
			defer cancel()
			intake, stopIntake := context.WithCancel(ctx)
			defer stopIntake()
			var count atomic.Int32
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				next := int(count.Add(1))
				if next > len(tc.replies) {
					t.Errorf("unexpected extra request %s", r.URL)
					stopIntake()
					return
				}
				response := tc.replies[next-1]
				query := r.URL.Query()
				if r.Method != "GET" || r.ContentLength > 0 {
					t.Errorf("unexpected request %s %s", r.Method, r.URL)
				}
				if len(tc.capabilities) == 0 {
					if query.Has("capabilities") {
						t.Errorf("unexpected capabilities: %s", r.URL)
					}
				} else if query.Get("capabilities") != "extended-outbound,checkpoint-migration-v2" {
					t.Errorf("missing live capability: %s", r.URL)
				}
				if r.URL.Path != response.path {
					t.Errorf("request %d path = %q, want %q", next, r.URL.Path, response.path)
					stopIntake()
					return
				}
				if response.path != "/jobs/poll" {
					if r.Header.Get("Accept") != "application/json" {
						t.Errorf("unexpected Accept on %s: %q", r.URL, r.Header.Get("Accept"))
					}
					want := url.Values{}
					if response.path == "/jobs" {
						want.Set("afterId", "00000000-0000-0000-0000-000000000000")
						want.Set("status", "IN_PROGRESS")
						want.Set("limit", "100")
						want.Set("page", "1")
					}
					if len(tc.capabilities) > 0 {
						want.Set("capabilities", "extended-outbound,checkpoint-migration-v2")
					}
					if query.Encode() != want.Encode() {
						t.Errorf("GET %s: want query %s", r.URL, want.Encode())
					}
				}
				w.Header().Set("Content-Type", "application/json")
				w.WriteHeader(response.status)
				if response.body != nil {
					_ = json.NewEncoder(w).Encode(response.body)
				}
				if next == len(tc.replies) {
					stopIntake()
				}
			}))
			cfg := apiclient.NewConfiguration()
			cfg.Servers = apiclient.ServerConfigurations{{URL: server.URL}}
			service := &Service{capabilities: tc.capabilities, log: slog.New(slog.NewTextHandler(io.Discard, nil)), client: apiclient.NewAPIClient(cfg)}
			if len(tc.replies) == 0 {
				stopIntake()
			}
			service.Start(ctx, intake)
			server.Close()
			if got := int(count.Load()); got != len(tc.replies) {
				t.Errorf("received %d requests, want %d", got, len(tc.replies))
			}
		})
	}
}
