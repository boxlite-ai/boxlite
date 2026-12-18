// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package poller

import (
	"context"
	"encoding/base64"
	"encoding/json"
	"errors"
	"io"
	"net/http"
	"net/http/httptest"
	"slices"
	"strings"
	"testing"

	"github.com/boxlite-ai/runner/pkg/runner/v2/executor"
	"github.com/google/uuid"
)

type proxyTestExecutor struct{ started bool }

func (e *proxyTestExecutor) ExecuteProxyBoot(ctx context.Context, work executor.ProxyWork, authorize executor.ProxyAuthorize) (executor.ProxyBootResult, error) {
	e.started = true
	claim, err := work.Claim()
	if err != nil {
		return executor.ProxyBootResult{}, err
	}
	claim.NativeID = "native"
	_, err = authorize(ctx, claim)
	if err != nil {
		return executor.ProxyBootResult{}, err
	}
	return executor.ProxyBootResult{}, errors.New("private launch detail")
}

func TestProxyPollAndCompletion(t *testing.T) {
	token := uuid.NewString()
	work := executor.ProxyWork{ID: uuid.NewString(), RunnerID: uuid.NewString(), BoxID: "boxABC123456",
		Operation: "probe", Body: "{}", Nonce: base64.RawURLEncoding.EncodeToString(make([]byte, 32))}
	probe := work
	start := work
	start.Operation = "start"
	start.Body = `{"private":"configuration"}`
	worker := &proxyTestExecutor{}
	results := make(chan string, 2)
	claims := make(chan executor.ProxyClaim, 1)
	server := httptest.NewTLSServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Header.Get("Authorization") != "Bearer "+token || r.Method != "POST" {
			w.WriteHeader(http.StatusForbidden)
			return
		}
		switch r.URL.Path {
		case "/api/runners/protected-bootstrap/poll":
			var poll struct {
				Capabilities []string `json:"capabilities"`
			}
			if json.NewDecoder(r.Body).Decode(&poll) != nil || !slices.Contains(poll.Capabilities, "outbound-proxy-v1") {
				w.WriteHeader(http.StatusBadRequest)
				return
			}
			_ = json.NewEncoder(w).Encode(proxyPoll{Work: &probe})
		case "/api/runners/protected-bootstrap/authorize":
			var claim executor.ProxyClaim
			_ = json.NewDecoder(r.Body).Decode(&claim)
			claims <- claim
			_, _ = io.WriteString(w, "{}")
		case "/api/runners/protected-bootstrap/complete":
			raw, _ := io.ReadAll(r.Body)
			results <- string(raw)
			_, _ = io.WriteString(w, `{"accepted":true}`)
		default:
			w.WriteHeader(http.StatusNotFound)
		}
	}))
	defer server.Close()
	p := newProxyPoller(server.URL+"/api", token, worker)
	p.http.Transport = server.Client().Transport
	got, err := p.poll(t.Context())
	if err != nil || got == nil || *got != probe || p.handle(t.Context(), *got) != nil || worker.started {
		t.Fatal("probe did not complete independently of ordinary work")
	}
	if body := <-results; !strings.Contains(body, "live-binding-v1") {
		t.Fatal("missing live binding capability")
	}
	if err := p.handle(t.Context(), start); err != nil || !worker.started {
		t.Fatalf("start failed: %v", err)
	}
	want, _ := start.Claim()
	want.NativeID = "native"
	if got := <-claims; got != want {
		t.Fatal("authorization lost the native owner or request fingerprint")
	}
	if body := <-results; strings.Contains(body, "private") || !strings.Contains(body, `"result":null`) {
		t.Fatal("executor failure must be opaque")
	}
}

func TestProxyPollRejectsRedirectAndInsecureEndpoints(t *testing.T) {
	worker := &proxyTestExecutor{}
	for _, url := range []string{"http://runner.test", "https://user@host", "https://host/path?value", "https://host/#fragment"} {
		if newProxyPoller(url, "test", worker) != nil {
			t.Fatal("unsafe poll endpoint accepted")
		}
	}
	server := httptest.NewTLSServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path == "/redirected" {
			t.Error("followed a redirect with Runner authorization")
			return
		}
		http.Redirect(w, r, "/redirected", http.StatusTemporaryRedirect)
	}))
	defer server.Close()
	p := newProxyPoller(server.URL, uuid.NewString(), worker)
	p.http.Transport = server.Client().Transport
	if _, err := p.poll(t.Context()); !errors.Is(err, errProxyExchange) {
		t.Fatal("redirect must fail closed")
	}
}
