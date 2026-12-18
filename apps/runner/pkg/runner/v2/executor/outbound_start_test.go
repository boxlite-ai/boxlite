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
	for _, scenario := range []string{"direct", "expired", "handoff", "missing", "executing", "noop", "immediate_exit", "exited", "poll", "lost_ack", "old_result", "lost_failure", "lost_success", "replaced"} {
		t.Run(scenario, func(t *testing.T) {
			h := newHarness(t, nil)
			e := h.executor
			e.checkpointWorkDir = filepath.Join(h.workDir, "checkpoints")
			b := &policyBackend{fakeBackend: h.backend, fail: scenario == "lost_failure", saved: sdk.BoxInfo{ID: "native", State: sdk.StateRunning, StartedAt: time.Now(), Network: &sdk.NetworkInfo{Outbound: sdk.OutboundNetworkInfo{Mode: sdk.NetworkModeEnabled, DenyNet: []string{"example.org:443"}}}}}
			if scenario != "noop" {
				b.saved.State = sdk.StateStopped
			}
			e.backend = b
			job := directCreateJob()
			job.Id = uuid.NewString()
			job.SetPayload(`{"id":"box-1","outbound":{"mode":"enabled","allow_net":[],"deny_net":["example.org:443"]}}`)
			job.ResourceId = "box-1"
			if b.fail || scenario == "noop" || scenario == "immediate_exit" {
				job.Type = api.JOBTYPE_START_BOX
			}
			if scenario == "old_result" {
				job.SetUpdatedAt(time.Now().Add(-time.Hour).Format(time.RFC3339Nano))
			}
			wire := *job
			var mu sync.Mutex
			var statuses []api.JobStatus
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				mu.Lock()
				defer mu.Unlock()
				if r.Method == "GET" {
					if scenario == "expired" {
						wire.Status = api.JOBSTATUS_FAILED
					}
					if !strings.Contains(r.URL.Query().Get("capabilities"), dto.ExtendedOutboundCapability) {
						t.Error("missing live capability")
					}
				} else {
					var body api.UpdateJobStatus
					if err := json.NewDecoder(r.Body).Decode(&body); err != nil {
						t.Error(err)
					}
					statuses = append(statuses, body.Status)
					if scenario == "expired" || (len(statuses) == 1 && (scenario == "exited" || strings.HasPrefix(scenario, "lost") || scenario == "replaced")) {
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
			p := startupPolicy(job)
			path, err := e.startupFile(job.Id)
			if err != nil || p == nil {
				t.Fatal(err)
			}
			if scenario == "poll" {
				e.execute(ctx, job, nil)
			} else if scenario == "direct" || scenario == "expired" || scenario == "lost_ack" {
				entry, _, _ := e.directJobCache().register(job.Id)
				e.execute(ctx, job, entry)
			} else {
				if scenario != "missing" {
					if err := e.HandoffStartup(job); err != nil {
						t.Fatal(err)
					}
					if scenario == "executing" {
						rec := newRecord(job, p)
						rec.Phase = "executing"
						if err = rec.save(path, false); err != nil {
							t.Fatal(err)
						}
					}
					if err = e.HandoffStartup(job); !os.IsExist(err) {
						t.Fatalf("overwrote handoff: %v", err)
					}
				}
				e.execute(context.WithValue(ctx, startupRecoveryKey{}, true), job, nil)
			}
			if scenario == "exited" {
				b.saved.State = sdk.StateStopped
			}
			if scenario == "replaced" {
				b.saved.ID = "other"
			}
			if b.fail {
				data, err := os.ReadFile(path)
				if err != nil || strings.Contains(string(data), "private detail") || !strings.Contains(string(data), "failed") {
					t.Fatal("missing sanitized failure evidence", err)
				}
			}
			// Simulate loss of all process memory, including the direct dispatch cache.
			restart := &Executor{client: e.client, log: e.log, backend: b, checkpointWorkDir: e.checkpointWorkDir}
			restart.RetryStartupReports(ctx)
			mu.Lock()
			defer mu.Unlock()
			expected := []api.JobStatus{api.JOBSTATUS_COMPLETED}
			count := 1
			switch scenario {
			case "lost_ack":
				expected = []api.JobStatus{api.JOBSTATUS_IN_PROGRESS, api.JOBSTATUS_IN_PROGRESS, api.JOBSTATUS_COMPLETED}
			case "direct", "poll":
				expected = []api.JobStatus{api.JOBSTATUS_IN_PROGRESS, api.JOBSTATUS_COMPLETED}
			case "expired":
				expected = []api.JobStatus{api.JOBSTATUS_IN_PROGRESS}
				count = 0
			case "noop":
				expected = []api.JobStatus{api.JOBSTATUS_FAILED}
				count = 0
			case "executing":
				expected = []api.JobStatus{api.JOBSTATUS_FAILED}
				count = 0
			case "missing":
				expected = nil
				count = 0
			case "lost_failure":
				expected = []api.JobStatus{api.JOBSTATUS_FAILED, api.JOBSTATUS_FAILED}
			case "lost_success", "exited":
				expected = []api.JobStatus{api.JOBSTATUS_COMPLETED, api.JOBSTATUS_COMPLETED}
			case "replaced":
				if _, err := os.Stat(path); err != nil {
					t.Fatal("discarded uncertain evidence")
				}
			}
			if b.calls != count || !slices.Equal(statuses, expected) {
				t.Fatalf("calls=%d statuses=%v want %d %v", b.calls, statuses, count, expected)
			}
		})
	}
}
