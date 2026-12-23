// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0-only

package healthcheck

import (
	"context"
	"encoding/json"
	"io"
	"log/slog"
	"net/http"
	"strings"
	"testing"
	"testing/synctest"
	"time"

	api "github.com/boxlite-ai/boxlite/libs/api-client-go"
	"github.com/boxlite-ai/runner/internal/metrics"
	blclient "github.com/boxlite-ai/runner/pkg/boxlite"
)

// A runner on a virtualization-less host cannot construct a real runtime, so
// the send-path tests that build on testutil.NewLocalClient skip there — which
// left the handback's wire path uncovered in CI. This test drives
// sendHealthcheck with a zero-value client: Ping fails on the nil runtime
// handle, serviceHealth degrades, and the request still goes out with the
// curated handback learned. The collector is primed on virtual time; its
// alloc-snapshot ticker never fires inside that window, so the zero-value
// client is never dereferenced by the collector.
func TestSendHealthcheckWithoutRuntimeStillLearnsCuratedRefs(t *testing.T) {
	log := slog.New(slog.DiscardHandler)
	collector := metrics.NewCollector(metrics.CollectorConfig{
		Logger: log, Boxlite: &blclient.Client{}, BoxliteHomeDir: t.TempDir(), WindowSize: 1,
		CPUUsageSnapshotInterval: time.Second, AllocatedResourcesSnapshotInterval: time.Minute,
	})
	synctest.Test(t, func(t *testing.T) {
		ctx, cancel := context.WithCancel(t.Context())
		defer cancel()
		collector.Start(ctx)
		synctest.Wait()
		time.Sleep(time.Second)
		synctest.Wait()
	})

	var report api.RunnerHealthcheck
	cfg := api.NewConfiguration()
	cfg.Servers[0].URL = "http://api.test"
	cfg.HTTPClient = &http.Client{Transport: heartbeatTransport(func(req *http.Request) (*http.Response, error) {
		if err := json.NewDecoder(req.Body).Decode(&report); err != nil {
			t.Fatal(err)
		}
		body := `{"curatedImageRefs":["wire-a","wire-b"]}`
		return &http.Response{
			StatusCode: http.StatusOK,
			Body:       io.NopCloser(strings.NewReader(body)),
			Header:     http.Header{"Content-Type": {"application/json"}},
		}, nil
	})}
	s := Service{log: log, client: api.NewAPIClient(cfg), boxlite: &blclient.Client{}, collector: collector, timeout: 30 * time.Second}

	if err := s.sendHealthcheck(t.Context()); err != nil {
		t.Fatal(err)
	}
	if got := s.CuratedImageRefs(); len(got) != 2 || got[0] != "wire-a" || got[1] != "wire-b" {
		t.Fatalf("CuratedImageRefs = %v, want the wire handback cached", got)
	}
	if len(report.ServiceHealth) != 1 || report.ServiceHealth[0].Healthy {
		t.Fatalf("expected degraded runtime health without a runtime: %+v", report.ServiceHealth)
	}
}
