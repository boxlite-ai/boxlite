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

	apiclient "github.com/boxlite-ai/boxlite/libs/api-client-go"
	"github.com/boxlite-ai/runner/pkg/api/dto"
)

func TestStartupRecoveryCapabilities(t *testing.T) {
	for _, caps := range [][]string{nil, {dto.BoxResizeCapability, dto.RuntimeMountsCapability}} {
		api := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			want := "afterId=00000000-0000-0000-0000-000000000000&limit=100&page=1&status=IN_PROGRESS"
			if len(caps) > 0 {
				want = "afterId=00000000-0000-0000-0000-000000000000&capabilities=box-resize%2Cruntime-mounts&limit=100&page=1&status=IN_PROGRESS"
			}
			if r.Method != http.MethodGet || r.URL.Path != "/jobs" || r.URL.RawQuery != want || r.Header.Get("Accept") != "application/json" {
				t.Errorf("unexpected startup request: %s %s, Accept %q", r.Method, r.URL, r.Header.Get("Accept"))
			}
			w.Header().Set("Content-Type", "application/json")
			_, _ = io.WriteString(w, `{"items":[],"total":0,"page":1,"totalPages":0}`)
		}))
		defer api.Close()
		useTestRunnerAPI(t, api.URL)
		service, err := NewService(&PollerServiceConfig{Capabilities: caps, Logger: slog.Default()})
		if err != nil {
			t.Fatal(err)
		}
		if _, err := service.listStartupJobs(t.Context()); err != nil {
			t.Fatal(err)
		}
	}
}

func TestReplacementRunnerSkipsUnsupportedJobs(t *testing.T) {
	var future apiclient.JobType
	if err := json.Unmarshal([]byte(`"FUTURE_OPERATION"`), &future); err != nil {
		t.Fatal(err)
	}
	service := Service{capabilities: []string{dto.BoxResizeCapability}}
	if service.canRecover(future) || service.canRecover(apiclient.JOBTYPE_MOUNT_VOLUME) || service.canRecover(apiclient.JOBTYPE_UNMOUNT_VOLUME) {
		t.Fatal("replacement Runner would execute an unsupported job")
	}
	if !service.canRecover(apiclient.JOBTYPE_RESIZE_BOX) || !service.canRecover(apiclient.JOBTYPE_START_BOX) {
		t.Fatal("replacement Runner skipped a supported job")
	}
}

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
		if r.URL.Path == "/jobs" {
			declared <- r.URL.Query().Get("capabilities")
			w.Header().Set("Content-Type", "application/json")
			_ = json.NewEncoder(w).Encode(map[string]any{"items": []any{}, "total": 0, "page": 1, "totalPages": 0})
			return
		}
		if r.URL.Path == "/jobs/active" {
			declared <- r.Header.Get("X-BoxLite-Runner-Capabilities")
			w.WriteHeader(http.StatusNotFound)
			return
		}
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

	const want = "filestore,direct-create-v1,volume-mount-options,sync-exec,checkpoint-migration,extended-outbound,box-resize,runtime-mounts"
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

func TestMigrationStartupUsesAdvertisedCapabilities(t *testing.T) {
	current := &Service{capabilities: dto.CompiledCapabilities()}
	older := &Service{capabilities: []string{"checkpoint-migration"}}
	for _, kind := range []apiclient.JobType{
		apiclient.JOBTYPE_EXPORT_BOX, apiclient.JOBTYPE_IMPORT_BOX,
		apiclient.JOBTYPE_ROLLBACK_EXPORT_BOX, apiclient.JOBTYPE_ROLLBACK_IMPORT_BOX,
		apiclient.JOBTYPE_DISCARD_EXPORTED_BOX,
	} {
		if !current.canRecover(kind) {
			t.Errorf("current runner skipped %s on startup", kind)
		}
		if older.canRecover(kind) {
			t.Errorf("old protocol accepted %s on startup", kind)
		}
	}
}
