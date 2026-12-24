// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package poller

import (
	"context"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"sync/atomic"
	"testing"
	"time"

	"github.com/boxlite-ai/runner/pkg/api/dto"
	bl "github.com/boxlite-ai/runner/pkg/boxlite"
	"github.com/google/uuid"
)

type proxyWorkerFunc func(context.Context, bl.ProxyTicket, func(any, any) error) error

func (f proxyWorkerFunc) ProxyWork(ctx context.Context, ticket bl.ProxyTicket, post func(any, any) error) error {
	return f(ctx, ticket, post)
}

func TestProxyPollDeliveryAndShutdown(t *testing.T) {
	token := uuid.NewString()
	ticket := bl.ProxyTicket{Box: "proxytest001", Runner: uuid.NewString(), Organization: uuid.NewString(), Attempt: uuid.NewString()}
	var delivered, confirmed atomic.Bool
	api := httptest.NewTLSServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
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
		if req.Action == "poll" && !delivered.Swap(true) {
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
	p := newProxyPoller(api.URL+"/api/", token, worker)
	p.http.Transport = api.Client().Transport
	p.run(ctx, intake)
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
		if newProxyPoller(bad, token, worker) != nil {
			t.Fatal("unsafe poll endpoint was accepted")
		}
	}
	p := newProxyPoller(api.URL, token, worker)
	p.http.Transport = api.Client().Transport
	if p.post(t.Context(), struct{}{}, &struct{}{}) != errProxyExchange || reached.Load() {
		t.Fatal("followed a redirect with runner authority")
	}
}
