// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package poller

import (
	"encoding/json"
	"io"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"os"
	"slices"
	"strings"
	"testing"
	"time"

	"github.com/boxlite-ai/runner/pkg/api/dto"
)

// The poll is the claim: a queued mount-options create must only return to a
// poll that itself declares the capability, because the stored report can
// outlive the binary that wrote it — a same-ID rollback keeps the report
// capable while the polling binary no longer is.
func TestPollDeclaresCompiledCapabilities(t *testing.T) {
	t.Setenv("GCP_PROJECT_ID", "")
	t.Setenv("BOXLITE_GUEST_DUAL_STACK", "")
	t.Setenv("BOXLITE_GCP_NETWORK", "")
	if err := os.Unsetenv("BOXLITE_GCP_NETWORK"); err != nil {
		t.Fatal(err)
	}
	declared := make(chan string, 2)
	api := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path != "/jobs/poll" {
			w.WriteHeader(http.StatusNotFound)
			return
		}
		declared <- r.URL.Query().Get("capabilities")
		w.Header().Set("Content-Type", "application/json")
		_ = json.NewEncoder(w).Encode(map[string]any{"jobs": []any{}})
	}))
	defer api.Close()

	useTestRunnerAPI(t, api.URL)
	service, err := NewService(&PollerServiceConfig{
		PollTimeout:  time.Second,
		PollLimit:    10,
		Capabilities: append(dto.CompiledCapabilities(), dto.OutboundProxyCapability),
		Logger:       slog.New(slog.NewTextHandler(io.Discard, nil)),
	})
	if err != nil {
		t.Fatal(err)
	}

	jobs, err := service.pollJobs(t.Context())
	if err != nil {
		t.Fatalf("pollJobs failed: %v", err)
	}
	if len(jobs.Jobs) != 0 {
		t.Fatalf("jobs = %v, want none", jobs)
	}

	const want = "filestore,direct-create-v1,volume-mount-options,sync-exec,checkpoint-migration,extended-outbound"
	if got := <-declared; got != want {
		t.Fatalf("poll capabilities = %q, want %q", got, want)
	}
	for _, enabled := range []string{"1", "0", "1"} {
		t.Setenv("BOXLITE_GUEST_DUAL_STACK", enabled)
		if _, err := service.pollJobs(t.Context()); err != nil {
			t.Fatal(err)
		}
		got := strings.Split(<-declared, ",")
		if slices.Contains(got, "extended_dual_stack") != (enabled == "1") {
			t.Fatalf("live capability did not follow %s: %v", enabled, got)
		}
	}
}

// A runner binary that compiles no capabilities must not send the parameter
// at all — an old runtime polls exactly that way, and the absence is what
// keeps capability-gated jobs away from it.
func TestPollWithoutCapabilitiesOmitsTheParameter(t *testing.T) {
	requested := make(chan *http.Request, 2)
	api := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path != "/jobs/poll" {
			w.WriteHeader(http.StatusNotFound)
			return
		}
		requested <- r.Clone(r.Context())
		w.Header().Set("Content-Type", "application/json")
		_ = json.NewEncoder(w).Encode(map[string]any{"jobs": []any{}})
	}))
	defer api.Close()

	useTestRunnerAPI(t, api.URL)
	service, err := NewService(&PollerServiceConfig{
		PollTimeout: time.Second,
		PollLimit:   10,
		Logger:      slog.New(slog.NewTextHandler(io.Discard, nil)),
	})
	if err != nil {
		t.Fatal(err)
	}

	if _, err := service.pollJobs(t.Context()); err != nil {
		t.Fatalf("pollJobs failed: %v", err)
	}

	close(requested)
	req := <-requested
	if got := req.URL.Query().Get("capabilities"); got != "" {
		t.Fatalf("capabilities = %q, want the parameter omitted", got)
	}
}
