// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package poller

import (
	"context"
	"encoding/json"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	jobs "github.com/boxlite-ai/boxlite/libs/api-client-go"
	"github.com/boxlite-ai/runner/pkg/api/dto"
	bl "github.com/boxlite-ai/runner/pkg/boxlite"
	"github.com/google/uuid"
)

type proxyWorkerFunc func(context.Context, bl.ProxyTicket, func(any, any) error) error

func (f proxyWorkerFunc) ProxyWork(ctx context.Context, ticket bl.ProxyTicket, post func(any, any) error) error {
	return f(ctx, ticket, post)
}

func proxyTestAPI(address, token string) *jobs.APIClient {
	cfg := jobs.NewConfiguration()
	cfg.Servers[0].URL = address
	cfg.AddDefaultHeader("Authorization", "Bearer "+token)
	return jobs.NewAPIClient(cfg)
}

func TestProxyPollDeliveryAndShutdown(t *testing.T) {
	token := uuid.NewString()
	ticket := bl.ProxyTicket{Box: "proxytest001", Runner: uuid.NewString(), Organization: uuid.NewString(), Attempt: uuid.NewString()}
	var delivered, confirmed, legacy atomic.Bool
	api := httptest.NewTLSServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		switch r.URL.Path {
		case "/api/jobs":
			_ = json.NewEncoder(w).Encode(jobs.NewPaginatedJobs([]jobs.Job{}, 0, 1, 1))
			return
		case "/api/jobs/poll":
			if r.Method != "GET" || !strings.Contains(r.URL.Query().Get("capabilities"), dto.OutboundProxyCapability) {
				t.Error("missing proxy capability on the shared poll")
				w.WriteHeader(http.StatusBadRequest)
				return
			}
			batch := map[string]any{"jobs": []jobs.Job{}}
			if !delivered.Swap(true) {
				batch["proxyTicket"] = ticket
			}
			_ = json.NewEncoder(w).Encode(batch)
			return
		}
		var req struct {
			Action, Capability string
			Ticket             bl.ProxyTicket
		}
		if r.Method != "POST" || r.URL.Path != "/api/runners/proxy-work" || r.Header.Get("Authorization") != "Bearer "+token ||
			json.NewDecoder(r.Body).Decode(&req) != nil || req.Capability != dto.OutboundProxyCapability {
			t.Error("wrong endpoint, bearer or capability")
			w.WriteHeader(http.StatusBadRequest)
			return
		}
		if req.Action == "poll" {
			legacy.Store(true)
			json.NewEncoder(w).Encode(map[string]any{"ticket": ticket})
			return
		}
		if req.Action == "authorize" && req.Ticket == ticket {
			confirmed.Store(true)
		}
		json.NewEncoder(w).Encode(struct{}{})
	}))
	defer api.Close()
	ctx, cancel := context.WithTimeout(t.Context(), 5*time.Second)
	defer cancel()
	intake, stop := context.WithCancel(ctx)
	defer stop()
	worker := proxyWorkerFunc(func(job context.Context, got bl.ProxyTicket, post func(any, any) error) error {
		stop()
		if got != ticket || job.Err() != nil {
			t.Error("admitted work lost its owner or context")
		}
		return post(map[string]any{"action": "authorize", "ticket": got, "capability": dto.OutboundProxyCapability}, &struct{}{})
	})
	client := proxyTestAPI(api.URL+"/api", token)
	client.GetConfig().HTTPClient = api.Client()
	p := newProxyClient(client, worker)
	p.http.Transport = api.Client().Transport
	service := &Service{log: slog.Default(), client: client, proxy: p, pollLimit: 10, pollTimeout: time.Second}
	service.Start(ctx, intake)
	if legacy.Load() || !delivered.Load() {
		t.Fatal("proxy work did not use the ordinary V2 poll")
	}
	if !confirmed.Load() {
		t.Fatal("the admitted worker could not reauthorize after intake closed")
	}
}

func TestProxyPollRejectsRedirectAndInsecureConfig(t *testing.T) {
	var reached atomic.Bool
	api := httptest.NewTLSServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path == "/redirected" {
			reached.Store(true)
			return
		}
		http.Redirect(w, r, "/redirected", http.StatusTemporaryRedirect)
	}))
	defer api.Close()
	token := uuid.NewString()
	worker := proxyWorkerFunc(func(context.Context, bl.ProxyTicket, func(any, any) error) error { return nil })
	for _, bad := range []string{"http://example.org", "https://user@example.org", api.URL + "?query=1", api.URL + "#fragment"} {
		if newProxyClient(proxyTestAPI(bad, token), worker) != nil {
			t.Fatal("unsafe poll endpoint was accepted")
		}
	}
	p := newProxyClient(proxyTestAPI(api.URL, token), worker)
	p.http.Transport = api.Client().Transport
	if p.post(t.Context(), struct{}{}, &struct{}{}) != errProxyExchange || reached.Load() {
		t.Fatal("followed a redirect with runner authority")
	}
}

func TestProxyPollCoalescesOnlyInFlightTickets(t *testing.T) {
	release := make(chan struct{})
	var calls atomic.Int32
	worker := proxyWorkerFunc(func(context.Context, bl.ProxyTicket, func(any, any) error) error {
		calls.Add(1)
		<-release
		return errProxyExchange
	})
	p := newProxyClient(proxyTestAPI("https://example.org", uuid.NewString()), worker)
	ticket := map[string]any{"boxId": "first", "attempt": uuid.NewString(), "runnerId": uuid.NewString(), "organizationId": uuid.NewString()}
	for range cap(p.slots) {
		p.dispatch(t.Context(), ticket)
	}
	occupied := len(p.slots)
	ticket["boxId"] = "second"
	p.dispatch(t.Context(), ticket)
	close(release)
	p.active.Wait()
	if occupied != 1 || calls.Load() != 2 {
		t.Fatalf("one ticket occupied %d slots, two tickets ran %d times", occupied, calls.Load())
	}
	p.dispatch(t.Context(), ticket)
	p.active.Wait()
	if calls.Load() != 3 {
		t.Fatal("failed delivery was not retryable")
	}
}

func TestProxyPollBusyStillClaimsOrdinaryJobs(t *testing.T) {
	api := httptest.NewTLSServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		query := r.URL.Query()
		if query.Get("capabilities") != "extended-outbound" || query.Get("timeout") != "5" {
			t.Errorf("unexpected busy poll: %v", query)
		}
		w.Header().Set("Content-Type", "application/json")
		_ = json.NewEncoder(w).Encode(map[string]any{"jobs": []jobs.Job{{Id: "ordinary"}}})
	}))
	defer api.Close()
	client := proxyTestAPI(api.URL, uuid.NewString())
	client.GetConfig().HTTPClient = api.Client()
	release := make(chan struct{})
	worker := proxyWorkerFunc(func(ctx context.Context, ticket bl.ProxyTicket, post func(any, any) error) error {
		select {
		case <-release:
		case <-ctx.Done():
		}
		return nil
	})
	p := newProxyClient(client, worker)
	defer p.active.Wait()
	defer close(release)
	p.dispatch(t.Context(), map[string]any{"boxId": "incomplete"})
	if len(p.slots) != 0 {
		t.Fatal("incomplete ticket started work")
	}
	for range cap(p.slots) {
		p.dispatch(t.Context(), map[string]any{"boxId": uuid.NewString(), "attempt": uuid.NewString(), "runnerId": uuid.NewString(), "organizationId": uuid.NewString()})
	}
	service := Service{client: client, proxy: p, capabilities: []string{"extended-outbound"}, pollLimit: 10, pollTimeout: 30 * time.Second}
	batch, err := service.pollJobs(t.Context())
	if err != nil || len(batch.Jobs) != 1 || batch.Jobs[0].Id != "ordinary" {
		t.Fatalf("busy proxy workers blocked ordinary jobs: %v", err)
	}
}
