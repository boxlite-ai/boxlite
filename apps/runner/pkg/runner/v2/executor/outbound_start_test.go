// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package executor

import (
	"context"
	"encoding/json"
	"errors"
	"io"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"sync"
	"testing"
	"testing/synctest"
	"time"

	api "github.com/boxlite-ai/boxlite/libs/api-client-go"
	sdk "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/pkg/api/dto"
	"github.com/google/uuid"
	"go.opentelemetry.io/otel/trace"
)

type policyBackend struct {
	*fakeBackend
	calls     int
	fail      bool
	saved     sdk.BoxInfo
	reads     int
	fault     int
	permanent bool
	delay     time.Duration
}

func (b *policyBackend) SavedBoxInfo(context.Context, string) (*sdk.BoxInfo, error) {
	b.reads++
	if b.reads == b.fault || b.permanent {
		return nil, &sdk.Error{Code: sdk.ErrDatabase, Message: "state read"}
	}
	return &b.saved, nil
}
func (b *policyBackend) Info(ctx context.Context) (*sdk.BoxInfo, error) {
	return b.SavedBoxInfo(ctx, "")
}
func (b *policyBackend) Create(ctx context.Context, d dto.CreateBoxDTO) (string, string, error) {
	b.calls++
	time.Sleep(b.delay)
	if d.OutboundEnabled == nil || !*d.OutboundEnabled || !slices.Equal(d.OutboundDenyNet, []string{"example.org:443"}) {
		return "", "", errors.New("missing policy")
	}
	o := dto.StartupObservationFrom(ctx)
	if err := o.Before(ctx, b); err != nil {
		return "", "", err
	}
	b.saved.State = sdk.StateRunning
	b.saved.StartedAt = b.saved.StartedAt.Add(time.Minute)
	o.After(ctx, b)
	return b.saved.ID, "daemon", nil
}
func (b *policyBackend) Start(ctx context.Context, _ string, _ dto.StartBoxOptions) (string, error) {
	b.calls++
	if b.fail {
		return "", errors.New("private detail")
	}
	o := dto.StartupObservationFrom(ctx)
	if err := o.Before(ctx, b); err != nil {
		return "", err
	}
	if b.saved.State == sdk.StateConfigured {
		b.saved.State = sdk.StateRunning
	}
	b.saved.StartedAt = b.saved.StartedAt.Add(time.Minute)
	o.After(ctx, b)
	return "daemon", nil
}

func TestExtendedStartupShutdownDuringAssignment(t *testing.T) {
	recorder := recordJobSpans(t)
	job := directCreateJob()
	job.SetUpdatedAt(time.Now().Format(time.RFC3339Nano))
	job.SetPayload(`{"id":"box-1","outbound":{"mode":"enabled","allow_net":[],"deny_net":["example.org:443"]}}`)
	shutdown, cancel := context.WithCancel(t.Context())
	defer cancel()
	cfg := api.NewConfiguration()
	cfg.Servers = api.ServerConfigurations{{URL: "http://runner-report.test"}}
	var assignment trace.SpanContext
	cfg.HTTPClient = &http.Client{Transport: jobStatusRoundTripper(func(r *http.Request) (*http.Response, error) {
		assignment = trace.SpanContextFromContext(r.Context())
		cancel()
		if r.Method != http.MethodGet || !errors.Is(r.Context().Err(), context.Canceled) {
			t.Fatal("shutdown did not stop the assignment read")
		}
		return nil, context.Canceled
	})}
	e := &Executor{client: api.NewAPIClient(cfg), log: slog.New(slog.DiscardHandler), reportCtx: shutdown}
	e.execute(t.Context(), job, nil)
	if !assignment.IsValid() {
		t.Fatal("missing assignment context")
	}
	for _, span := range recorder.Ended() {
		if span.Name() == "job.status_report" {
			t.Fatal("reported an unclaimed job")
		}
	}
}

func TestExtendedStartupClock(t *testing.T) {
	for _, scenario := range []string{"direct", "poll", "undated_ack", "invalid_ack"} {
		t.Run(scenario, func(t *testing.T) {
			synctest.Test(t, func(t *testing.T) {
				recorder := recordJobSpans(t)
				job := directCreateJob()
				job.ResourceId = "box-1"
				job.SetUpdatedAt(time.Now().Add(-8 * time.Minute).Format(time.RFC3339Nano))
				job.SetPayload(`{"id":"box-1","outbound":{"mode":"enabled","allow_net":[],"deny_net":["example.org:443"]}}`)
				wire := *job
				b := &policyBackend{fakeBackend: &fakeBackend{calls: &callLog{}}, delay: 2 * time.Minute,
					saved: sdk.BoxInfo{ID: "native", State: sdk.StateStopped, StartedAt: time.Now(), Network: &sdk.NetworkInfo{Outbound: sdk.OutboundNetworkInfo{Mode: sdk.NetworkModeEnabled, DenyNet: []string{"example.org:443"}}}}}
				var statuses []api.JobStatus
				fallback := scenario == "undated_ack" || scenario == "invalid_ack"
				if fallback {
					b.fail = true
					job.Type = api.JOBTYPE_START_BOX
					wire.Type = job.Type
				}
				cfg := api.NewConfiguration()
				cfg.Servers = api.ServerConfigurations{{URL: "http://runner-report.test"}}
				var assignment trace.SpanContext
				cfg.HTTPClient = &http.Client{Transport: jobStatusRoundTripper(func(r *http.Request) (*http.Response, error) {
					if r.Method == http.MethodGet && len(statuses) == 0 {
						assignment = trace.SpanContextFromContext(r.Context())
					}
					reply := wire
					if r.Method != http.MethodGet {
						var update api.UpdateJobStatus
						if err := json.NewDecoder(r.Body).Decode(&update); err != nil {
							t.Fatal(err)
						}
						statuses = append(statuses, update.Status)
						if fallback && len(statuses) == 2 {
							return jobStatusResponse(r, 409, "")
						}
						reply.Payload = nil
						reply.SetUpdatedAt(time.Now().Format(time.RFC3339Nano))
						if scenario == "undated_ack" {
							reply.UpdatedAt = nil
						}
						if scenario == "invalid_ack" {
							reply.SetUpdatedAt("invalid")
						}
					}
					response, _ := jobStatusResponse(r, 200, "")
					data, err := json.Marshal(reply)
					if err != nil {
						t.Fatal(err)
					}
					response.Body = io.NopCloser(strings.NewReader(string(data)))
					return response, nil
				})}
				e := &Executor{client: api.NewAPIClient(cfg), backend: b, log: slog.New(slog.DiscardHandler), reportCtx: t.Context(), jobcache: newJobCache(5*time.Minute, 2, time.Now)}
				var entry *jobCacheEntry
				if scenario != "poll" {
					entry, _, _ = e.jobcache.register(job.Id)
				}
				e.execute(t.Context(), job, entry)
				var reports int
				for _, span := range recorder.Ended() {
					if span.Name() == "job" && span.SpanContext().SpanID() != assignment.SpanID() {
						t.Error("startup assignment lost the Job parent")
					}
					if span.Name() == "job.status_report" && span.Parent().SpanID() == assignment.SpanID() {
						reports++
					}
				}
				if reports != 2 {
					t.Errorf("got %d status reports under the Job, want claim and terminal", reports)
				}
				want := []api.JobStatus{api.JOBSTATUS_IN_PROGRESS, api.JOBSTATUS_COMPLETED}
				if fallback {
					want[1] = api.JOBSTATUS_FAILED
					_, result, _ := e.jobcache.snapshot(entry)
					if result == nil {
						t.Fatal("missing cached failure")
					}
					time.Sleep(2 * time.Minute)
					job.SetUpdatedAt(time.Now().Format(time.RFC3339Nano))
					e.retryDirectReport(t.Context(), job, entry, result)
				}
				if b.calls != 1 || !slices.Equal(statuses, want) {
					t.Fatalf("starts=%d statuses=%v want %v", b.calls, statuses, want)
				}
			})
		})
	}
}

func TestExtendedStartupReportsAfterRouteLoss(t *testing.T) {
	t.Setenv("GCP_PROJECT_ID", "")
	t.Setenv("BOXLITE_GCP_NETWORK", "")
	if err := os.Unsetenv("BOXLITE_GCP_NETWORK"); err != nil {
		t.Fatal(err)
	}
	for _, kind := range []api.JobType{api.JOBTYPE_CREATE_BOX, api.JOBTYPE_START_BOX} {
		t.Run(string(kind), func(t *testing.T) {
			h := newHarness(t, nil)
			e := h.executor
			b := &policyBackend{fakeBackend: h.backend, saved: sdk.BoxInfo{
				ID: "native", State: sdk.StateStopped, StartedAt: time.Now(),
				Network: &sdk.NetworkInfo{Outbound: sdk.OutboundNetworkInfo{
					Mode: sdk.NetworkModeEnabled, AllowNet: []string{"2001:db8::1"}, DenyNet: []string{"example.org:443"},
				}},
			}}
			e.backend = b
			job := directCreateJob()
			job.Type, job.ResourceId = kind, "box-1"
			job.SetUpdatedAt(time.Now().Format(time.RFC3339Nano))
			job.SetPayload(`{"id":"box-1","outbound":{"mode":"enabled","allow_net":["2001:db8::1"],"deny_net":["example.org:443"]}}`)
			var statuses []api.JobStatus
			var gets int
			cfg := api.NewConfiguration()
			cfg.Servers = api.ServerConfigurations{{URL: "http://runner-report.test"}}
			cfg.HTTPClient = &http.Client{Transport: jobStatusRoundTripper(func(r *http.Request) (*http.Response, error) {
				if r.Method == http.MethodGet {
					gets++
					if !slices.Contains(strings.Split(r.URL.Query().Get("capabilities"), ","), dto.DualStackCapability) {
						return jobStatusResponse(r, 404, "")
					}
				} else {
					var update api.UpdateJobStatus
					if err := json.NewDecoder(r.Body).Decode(&update); err != nil {
						t.Fatal(err)
					}
					statuses = append(statuses, update.Status)
				}
				data, err := json.Marshal(job)
				if err != nil {
					t.Fatal(err)
				}
				response, _ := jobStatusResponse(r, 200, "")
				response.Body = io.NopCloser(strings.NewReader(string(data)))
				return response, nil
			})}
			e.client = api.NewAPIClient(cfg)
			t.Setenv("BOXLITE_GUEST_DUAL_STACK", "1")
			result := e.runStartup(t.Context(), job, startupPolicy(job))
			if result == nil || result.status != api.JOBSTATUS_COMPLETED {
				t.Fatalf("startup did not complete: %+v", result)
			}
			t.Setenv("BOXLITE_GUEST_DUAL_STACK", "")
			if err := e.updateJobStatus(t.Context(), job, result); err != nil {
				t.Fatalf("cannot report verified startup after route loss: %v", err)
			}
			if gets != 2 || b.calls != 1 || !slices.Equal(statuses, []api.JobStatus{api.JOBSTATUS_IN_PROGRESS, api.JOBSTATUS_COMPLETED}) {
				t.Fatalf("GETs=%d starts=%d statuses=%v", gets, b.calls, statuses)
			}
		})
	}
}

func TestExtendedStartupReads(t *testing.T) {
	for _, tc := range []struct {
		name                          string
		httpFault, status, localFault int
		gets, reads, starts           int
	}{
		{"memory_restore", 0, 0, 0, 2, 5, 1},
		{"assignment", 1, 429, 0, 3, 5, 1},
		{"outage", -1, 503, 0, 2, 0, 0},
		{"lost_connection", 1, 0, 0, 3, 5, 1},
		{"confirmation", 2, 503, 0, 3, 5, 1},
		{"confirmation_twice", 2, 503, 0, 4, 5, 1},
		{"forbidden", 1, 403, 0, 1, 0, 0},
		{"preflight", 0, 0, 1, 2, 6, 1},
		{"before", 0, 0, 2, 2, 6, 1},
		{"after", 0, 0, 3, 2, 6, 1},
		{"saved", 0, 0, 4, 2, 6, 1},
		{"terminal", 0, 0, 5, 2, 6, 1},
		{"corrupt", 0, 0, -1, 1, 2, 0},
	} {
		t.Run(tc.name, func(t *testing.T) {
			h := newHarness(t, nil)
			e := h.executor
			b := &policyBackend{fakeBackend: h.backend, fault: tc.localFault, permanent: tc.localFault < 0,
				saved: sdk.BoxInfo{ID: "native", State: sdk.StateStopped, StartedAt: time.Now(),
					Network: &sdk.NetworkInfo{Outbound: sdk.OutboundNetworkInfo{Mode: sdk.NetworkModeEnabled, DenyNet: []string{"example.org:443"}}}}}
			if tc.name == "memory_restore" {
				b.saved.State = sdk.StateConfigured
				b.saved.StartedAt = time.Time{}
			}
			e.backend = b
			job := directCreateJob()
			job.Type, job.ResourceId = api.JOBTYPE_START_BOX, "box-1"
			job.SetUpdatedAt(time.Now().Format(time.RFC3339Nano))
			job.SetPayload(`{"id":"box-1","outbound":{"mode":"enabled","allow_net":[],"deny_net":["example.org:443"]}}`)
			wire := *job
			var gets int
			var statuses []api.JobStatus
			var mu sync.Mutex
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				mu.Lock()
				defer mu.Unlock()
				reply := wire
				if r.Method == http.MethodGet {
					gets++
					if gets == tc.httpFault || tc.httpFault < 0 || (tc.name == "confirmation_twice" && gets == 3) {
						if tc.status == 0 {
							panic(http.ErrAbortHandler)
						}
						w.WriteHeader(tc.status)
						return
					}
				} else {
					var update api.UpdateJobStatus
					if err := json.NewDecoder(r.Body).Decode(&update); err != nil {
						t.Error(err)
					}
					statuses = append(statuses, update.Status)
					reply.Payload = nil
				}
				w.Header().Set("Content-Type", "application/json")
				json.NewEncoder(w).Encode(reply)
			}))
			defer server.Close()
			cfg := api.NewConfiguration()
			cfg.Servers = api.ServerConfigurations{{URL: server.URL}}
			e.client = api.NewAPIClient(cfg)
			e.execute(t.Context(), job, nil)
			mu.Lock()
			defer mu.Unlock()
			want := []api.JobStatus{api.JOBSTATUS_IN_PROGRESS, api.JOBSTATUS_COMPLETED}
			if tc.status == 403 || tc.httpFault < 0 {
				want = nil
			}
			if b.permanent {
				want[1] = api.JOBSTATUS_FAILED
			}
			if gets != tc.gets || b.reads != tc.reads || b.calls != tc.starts || !slices.Equal(statuses, want) {
				t.Fatalf("GETs=%d reads=%d starts=%d statuses=%v, want %d/%d/%d %v", gets, b.reads, b.calls, statuses, tc.gets, tc.reads, tc.starts, want)
			}
		})
	}
}

func TestExtendedStartupRecovery(t *testing.T) {
	for _, scenario := range []string{"direct", "poll", "expired", "lost_ack", "ack_restart_empty", "ack_restart_full", "noop", "immediate_exit", "exited", "replaced", "lost_failure", "lost_result", "full_cache", "old_result", "retry", "undated"} {
		t.Run(scenario, func(t *testing.T) {
			ackRestart := scenario == "ack_restart_empty" || scenario == "ack_restart_full"
			h := newHarness(t, nil)
			e := h.executor
			e.checkpointWorkDir = filepath.Join(h.workDir, "checkpoints")
			b := &policyBackend{fakeBackend: h.backend, fail: scenario == "lost_failure", saved: sdk.BoxInfo{ID: "native", State: sdk.StateStopped, StartedAt: time.Now(), Network: &sdk.NetworkInfo{Outbound: sdk.OutboundNetworkInfo{Mode: sdk.NetworkModeEnabled, DenyNet: []string{"example.org:443"}}}}}
			e.backend = b
			job := directCreateJob()
			job.Id = uuid.NewString()
			job.SetUpdatedAt(time.Now().Format(time.RFC3339Nano))
			job.SetPayload(`{"id":"box-1","outbound":{"mode":"enabled","allow_net":[],"deny_net":["example.org:443"]}}`)
			job.ResourceId = "box-1"
			if b.fail || scenario == "ack_restart_full" || scenario == "noop" || scenario == "immediate_exit" {
				job.Type = api.JOBTYPE_START_BOX
			}
			if scenario == "noop" {
				b.saved.State = sdk.StateRunning
			}
			if scenario == "old_result" {
				job.SetUpdatedAt(time.Now().Add(-time.Hour).Format(time.RFC3339Nano))
			}
			if scenario == "undated" {
				job.UpdatedAt = nil
			}
			wire := *job
			var mu sync.Mutex
			var statuses []api.JobStatus
			recovered := make(chan struct{}, 1)
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				mu.Lock()
				defer mu.Unlock()
				if r.Method == "GET" {
					if scenario == "expired" {
						wire.Status = api.JOBSTATUS_FAILED
					}
					if !strings.Contains(r.URL.Query().Get("capabilities"), dto.ExtendedOutboundCapability) {
						t.Error("missing capability")
					}
				} else {
					var body api.UpdateJobStatus
					if err := json.NewDecoder(r.Body).Decode(&body); err != nil {
						t.Error(err)
					}
					statuses = append(statuses, body.Status)
					if body.Status == api.JOBSTATUS_FAILED {
						if body.GetErrorMessage() != "extended startup failed" || body.GetResultMetadata() != "" {
							t.Error("unsafe failure report")
						}
						if ackRestart || scenario == "lost_result" || scenario == "full_cache" {
							recovered <- struct{}{}
						}
					}
					if ackRestart && body.Status == api.JOBSTATUS_IN_PROGRESS {
						// The first response is lost after commit. Reclaim is refused.
						if len(statuses) == 1 {
							panic(http.ErrAbortHandler)
						}
						w.WriteHeader(http.StatusConflict)
						return
					}
					if scenario == "retry" && len(statuses) == 2 {
						w.WriteHeader(503)
						return
					}
					if scenario == "lost_ack" || (len(statuses) == 2 && (scenario == "exited" || scenario == "replaced" || scenario == "lost_failure" || scenario == "lost_result" || scenario == "full_cache")) {
						w.WriteHeader(409)
						return
					}
				}
				w.Header().Set("Content-Type", "application/json")
				response := wire
				if r.Method != http.MethodGet {
					response.Payload = nil
				}
				json.NewEncoder(w).Encode(response)
			}))
			defer server.Close()
			cfg := api.NewConfiguration()
			cfg.Servers = api.ServerConfigurations{{URL: server.URL}}
			e.client = api.NewAPIClient(cfg)
			ctx := t.Context()
			cache := e.directJobCache()
			var entry *jobCacheEntry
			if scenario != "poll" {
				entry, _, _ = cache.register(job.Id)
			}
			e.execute(ctx, job, entry)
			want := []api.JobStatus{api.JOBSTATUS_IN_PROGRESS, api.JOBSTATUS_COMPLETED}
			count := 1
			switch scenario {
			case "lost_ack", "expired", "old_result", "undated":
				count = 0
				want = nil
				if scenario == "lost_ack" {
					want = []api.JobStatus{api.JOBSTATUS_IN_PROGRESS}
				}
				if _, fresh, _ := cache.register(job.Id); !fresh {
					t.Error("unconfirmed claim retained its cache slot")
				}
			case "noop":
				count = 0
				want[1] = api.JOBSTATUS_FAILED
			case "retry":
				want = append(want, api.JOBSTATUS_COMPLETED)
			case "lost_failure", "exited", "replaced":
				if scenario == "exited" {
					b.saved.State = sdk.StateStopped
					want = append(want, api.JOBSTATUS_COMPLETED)
				} else if scenario == "replaced" {
					b.saved.StartedAt = b.saved.StartedAt.Add(time.Minute)
				} else {
					want[1] = api.JOBSTATUS_FAILED
					want = append(want, api.JOBSTATUS_FAILED)
				}
				done, result, sent := cache.snapshot(entry)
				if !done || sent || result == nil {
					t.Fatal("no retryable result")
				}
				if b.fail && (result.errorMessage == nil || *result.errorMessage != "extended startup failed" || result.resultMetadata != nil) {
					t.Fatal("failure cached with private details")
				}
				job.Payload = nil
				job.SetUpdatedAt(time.Now().Add(-time.Hour).Format(time.RFC3339Nano))
				e.retryDirectReport(ctx, job, entry, result)
			case "lost_result", "full_cache", "ack_restart_empty", "ack_restart_full":
				restart := &Executor{client: e.client, log: e.log, reportCtx: ctx, backend: b, jobcache: newJobCache(time.Minute, 1, time.Now)}
				var busy *jobCacheEntry
				if scenario == "full_cache" || scenario == "ack_restart_full" {
					busy, _, _ = restart.jobcache.register("busy")
				}
				next := wire
				restart.Recover(ctx, &next)
				select {
				case <-recovered:
				case <-time.After(2 * time.Second):
					t.Fatal("unconfirmed result did not fail on restart")
				}
				if ackRestart {
					count = 0
					want[1] = api.JOBSTATUS_IN_PROGRESS
				}
				if busy != nil {
					if got, fresh, err := restart.jobcache.register("busy"); err != nil || got != busy || fresh {
						t.Fatal("recovery evicted an active job")
					}
				}
				want = append(want, api.JOBSTATUS_FAILED)
			}
			mu.Lock()
			defer mu.Unlock()
			if b.calls != count || !slices.Equal(statuses, want) {
				t.Fatalf("calls=%d statuses=%v want %d %v", b.calls, statuses, count, want)
			}
			if _, err := os.Stat(filepath.Join(h.workDir, "outbound-starts")); !os.IsNotExist(err) {
				t.Fatal("created startup files")
			}
		})
	}
}
