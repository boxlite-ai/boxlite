// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0-only

package healthcheck

import (
	"context"
	"encoding/json"
	"log/slog"
	"net/http"
	"testing"
	"testing/synctest"
	"time"

	api "github.com/boxlite-ai/boxlite/libs/api-client-go"
	"github.com/boxlite-ai/runner/internal/metrics"
	blclient "github.com/boxlite-ai/runner/pkg/boxlite"
)

type heartbeatTransport func(*http.Request) (*http.Response, error)

func (f heartbeatTransport) RoundTrip(req *http.Request) (*http.Response, error) { return f(req) }

func TestHeartbeatIncludesMetricsForHealthyRuntime(t *testing.T) {
	home := t.TempDir()
	client, err := blclient.NewClient(t.Context(), blclient.ClientConfig{HomeDir: home})
	if err != nil {
		t.Fatal(err)
	}
	defer client.Close()
	log := slog.New(slog.DiscardHandler)
	collector := metrics.NewCollector(metrics.CollectorConfig{
		Logger: log, Boxlite: client, BoxliteHomeDir: home, WindowSize: 1,
		CPUUsageSnapshotInterval: time.Second, AllocatedResourcesSnapshotInterval: time.Minute,
	})
	// Prime the CPU ring on virtual time. Ping starts a long-lived native
	// event loop, so keep the runtime call outside the synctest bubble.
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
		return &http.Response{StatusCode: http.StatusNoContent, Body: http.NoBody}, nil
	})}
	s := Service{log: log, client: api.NewAPIClient(cfg), boxlite: client, collector: collector, timeout: 30 * time.Second}
	if err := s.sendHealthcheck(t.Context()); err != nil {
		t.Fatal(err)
	}
	if len(report.ServiceHealth) != 1 || !report.ServiceHealth[0].Healthy || report.ServiceHealth[0].ErrorReason != nil {
		t.Fatalf("runtime health: %+v", report.ServiceHealth)
	}
	if report.Metrics == nil || report.Metrics.Cpu <= 0 || report.Metrics.DiskGiB <= 0 || report.Metrics.CurrentStartedBoxes != 0 {
		t.Fatalf("metrics for empty runtime: %+v", report.Metrics)
	}
}

func TestHeartbeatReportsRuntimeFailureWithoutMetricsAndRetries(t *testing.T) {
	client, err := blclient.NewClient(t.Context(), blclient.ClientConfig{HomeDir: t.TempDir()})
	if err != nil {
		t.Fatal(err)
	}
	if err := client.Close(); err != nil {
		t.Fatal(err)
	}
	synctest.Test(t, func(t *testing.T) {
		ctx, cancel := context.WithCancel(t.Context())
		defer cancel()
		cfg := api.NewConfiguration()
		cfg.Servers[0].URL = "http://api.test"
		var reports []api.RunnerHealthcheck
		cfg.HTTPClient = &http.Client{Transport: heartbeatTransport(func(req *http.Request) (*http.Response, error) {
			var report api.RunnerHealthcheck
			if err := json.NewDecoder(req.Body).Decode(&report); err != nil {
				t.Fatal(err)
			}
			reports = append(reports, report)
			if len(reports) < 3 {
				return &http.Response{StatusCode: http.StatusServiceUnavailable, Body: http.NoBody}, nil
			}
			cancel()
			return &http.Response{StatusCode: http.StatusNoContent, Body: http.NoBody}, nil
		})}
		log := slog.New(slog.DiscardHandler)
		// Leave the CPU sampler stopped. The collector exhausts its own 30s
		// budget on the virtual clock before the request deadline.
		s := Service{
			log: log, client: api.NewAPIClient(cfg), boxlite: client,
			collector: metrics.NewCollector(metrics.CollectorConfig{Logger: log, WindowSize: 1}),
			interval:  time.Minute, timeout: 45 * time.Second,
			domain: "runner.test", tlsEnabled: true, apiPort: 443, proxyPort: 8443,
		}
		s.Start(ctx)
		if len(reports) != 3 {
			t.Fatalf("got %d reports, want initial plus two retries", len(reports))
		}
		for _, report := range reports {
			if report.GetApiUrl() != "https://runner.test:443" || report.GetProxyUrl() != "https://runner.test:8443" {
				t.Fatalf("unexpected endpoints: %s %s", report.GetApiUrl(), report.GetProxyUrl())
			}
			if report.Metrics != nil || len(report.ServiceHealth) != 1 {
				t.Fatalf("unexpected degraded report: %+v", report)
			}
			health := report.ServiceHealth[0]
			if health.ServiceName != "boxlite" || health.Healthy || health.GetErrorReason() == "" {
				t.Fatalf("missing runtime failure: %+v", health)
			}
		}
	})
}
