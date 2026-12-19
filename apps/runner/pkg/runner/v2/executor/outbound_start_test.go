// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package executor

import (
	"context"
	"encoding/json"
	"errors"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"sync"
	"testing"
	"time"

	api "github.com/boxlite-ai/boxlite/libs/api-client-go"
	sdk "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/pkg/api/dto"
	"github.com/google/uuid"
)

type policyBackend struct {
	*fakeBackend
	calls int
	fail  bool
	saved sdk.BoxInfo
}

func (b *policyBackend) SavedBoxInfo(context.Context, string) (*sdk.BoxInfo, error) {
	return &b.saved, nil
}
func (b *policyBackend) Info(context.Context) (*sdk.BoxInfo, error) { return &b.saved, nil }
func (b *policyBackend) Create(ctx context.Context, d dto.CreateBoxDTO) (string, string, error) {
	b.calls++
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
func (b *policyBackend) Start(ctx context.Context, _ string, _ *string, _ map[string]string) (string, error) {
	b.calls++
	if b.fail {
		return "", errors.New("private detail")
	}
	o := dto.StartupObservationFrom(ctx)
	if err := o.Before(ctx, b); err != nil {
		return "", err
	}
	b.saved.StartedAt = b.saved.StartedAt.Add(time.Minute)
	o.After(ctx, b)
	return "daemon", nil
}

func TestExtendedStartupRecovery(t *testing.T) {
	for _, scenario := range []string{"direct", "poll", "expired", "lost_ack", "noop", "immediate_exit", "exited", "replaced", "lost_failure", "lost_result", "full_cache", "old_result", "retry"} {
		t.Run(scenario, func(t *testing.T) {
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
			if b.fail || scenario == "noop" || scenario == "immediate_exit" {
				job.Type = api.JOBTYPE_START_BOX
			}
			if scenario == "noop" {
				b.saved.State = sdk.StateRunning
			}
			if scenario == "old_result" {
				job.SetUpdatedAt(time.Now().Add(-time.Hour).Format(time.RFC3339Nano))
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
						if scenario == "lost_result" || scenario == "full_cache" {
							recovered <- struct{}{}
						}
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
				json.NewEncoder(w).Encode(wire)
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
			case "lost_ack", "expired", "old_result":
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
				e.retryDirectReport(ctx, job, entry, result)
			case "lost_result", "full_cache":
				restart := &Executor{client: e.client, log: e.log, reportCtx: ctx, backend: b, jobcache: newJobCache(time.Minute, 1, time.Now)}
				if scenario == "full_cache" {
					restart.jobcache.register("busy")
				}
				next := wire
				restart.Recover(ctx, &next)
				select {
				case <-recovered:
				case <-time.After(2 * time.Second):
					t.Fatal("unconfirmed result did not fail on restart")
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
