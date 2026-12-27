package main

import (
	"context"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"
)

func startManagedTap(t *testing.T, route *proxyDNSResolver, gate *recoveryGateID) (*guestTap, *gatewayDNS) {
	t.Helper()
	var gateway *gatewayDNS
	tap := startNetworkWithSeams(t, testGvproxyConfig(), networkSeams{beforeAttach: func(ctx context.Context, p *outboundPolicyController) {
		work := newDNSLookupWork(ctx)
		if route != nil {
			route.work = work
		}
		var err error
		gateway, err = p.installManagedNetwork(ctx, work, route, gate)
		if err != nil {
			t.Fatal(err)
		}
		t.Cleanup(gateway.server.close)
	}})
	return tap, gateway
}

func requireUnavailablePolicy(t *testing.T, tap *guestTap, state string) {
	t.Helper()
	get := httptest.NewRecorder()
	tap.policy.ServeHTTP(get, httptest.NewRequest(http.MethodGet, "/network/outbound", nil))
	if get.Code != http.StatusServiceUnavailable || get.Body.String() != "outbound policy application is "+state+"\n" {
		t.Fatalf("readback: %d %q", get.Code, get.Body)
	}
}

func TestManagedNICRetry(t *testing.T) {
	const (
		enable   = `{"mode":"enabled"}`
		explicit = `{"mode":"enabled","deny_net":[]}`
		disable  = `{"mode":"disabled"}`
	)
	for _, tc := range []struct {
		name, initial, failed, retry string
	}{
		{"disable", "", disable, explicit},
		{"legacy", disable, enable, enable},
		{"installed marker", `{"mode":"disabled","deny_net":[]}`, enable, explicit},
		{"attempted marker", disable, explicit, explicit},
	} {
		t.Run(tc.name, func(t *testing.T) {
			tap, _ := startManagedTap(t, nil, nil)
			if tc.initial != "" {
				replacePolicy(t, tap, tc.initial, http.StatusOK)
			}
			tap.policy.nic += 1000
			replacePolicy(t, tap, tc.failed, http.StatusInternalServerError)
			requireUnavailablePolicy(t, tap, "uncertain")
			if !tap.policy.active.Load().ingressClosed() {
				t.Fatal("interface failure opened guest traffic")
			}
			if tc.initial != "" && tc.retry == explicit {
				replacePolicy(t, tap, enable, http.StatusBadRequest)
			}
			replacePolicy(t, tap, tc.retry, http.StatusInternalServerError)
			tap.policy.nic -= 1000
			if tc.retry == explicit {
				replacePolicy(t, tap, enable, http.StatusBadRequest)
			}
			replacePolicy(t, tap, tc.retry, http.StatusOK)
			upstream, port := listenUDP(t)
			tap.send(t, udpFrame(t, unlistedIP, port, []byte(probePayload)))
			receivePolicyProbe(t, upstream, []byte(probePayload))
		})
	}
}

func TestManagedNICRetryCancellation(t *testing.T) {
	tap, _ := startManagedTap(t, nil, nil)
	failDisableNIC(t, tap)
	p := tap.policy
	p.nic -= 1000
	pause := pausedManagedEnable{nicOperations: p.nicOps, enter: make(chan struct{}), resume: make(chan struct{})}
	p.nicOps = pause
	ctx, cancel := context.WithTimeout(t.Context(), 3*time.Second)
	defer cancel()
	const body = `{"mode":"enabled","deny_net":[]}`
	result := make(chan int, 1)
	go func() {
		w := httptest.NewRecorder()
		p.ServeHTTP(w, httptest.NewRequestWithContext(ctx, http.MethodPut, "/network/outbound", strings.NewReader(body)))
		result <- w.Code
	}()
	select {
	case status := <-result:
		t.Fatalf("retry returned %d before enable", status)
	case <-ctx.Done():
		close(pause.resume)
		t.Fatal("retry did not reach enable")
	case <-pause.enter:
	}
	cancel()
	close(pause.resume)
	if status := <-result; status != http.StatusInternalServerError {
		t.Fatalf("cancelled retry returned %d", status)
	}
	requireUnavailablePolicy(t, tap, "uncertain")
	replacePolicy(t, tap, body, http.StatusConflict)
	upstream, port := listenUDP(t)
	tap.send(t, udpFrame(t, unlistedIP, port, []byte(probePayload)))
	assertDatagramDropped(t, upstream, "cancelled retry")
}

func TestManagedFailedDrainRejectsOrdinaryRetry(t *testing.T) {
	tap, _ := startManagedTap(t, nil, nil)
	old := tap.policy.active.Load()
	writer := old.udpRelay.generation
	if !writer.admit() {
		t.Fatal("could not start old guest write")
	}
	writer.finish(true)
	const explicit = `{"mode":"enabled","deny_net":[]}`
	replacePolicy(t, tap, explicit, http.StatusInternalServerError)
	replacePolicy(t, tap, explicit, http.StatusConflict)
	requireUnavailablePolicy(t, tap, "uncertain")
	if tap.policy.active.Load().dnsReplies != old.dnsReplies {
		t.Fatal("failed drain changed reply owner")
	}
}

func TestManagedUnbindDuringRecovery(t *testing.T) {
	id := recoveryGateID{Epoch: "boot", Generation: "recovery"}
	route := &proxyDNSResolver{binding: &managedProxyBinding{RegistrationID: "proxy", RegistrationRevision: "1", Epoch: id.Epoch}}
	tap, _ := startManagedTap(t, route, &id)
	p := tap.policy
	const ordinary = `{"mode":"enabled","deny_net":[]}`
	replacePolicy(t, tap, ordinary, http.StatusConflict)
	replacePolicy(t, tap, proxyUpdateBody(t, "enabled", id.Epoch, p.active.Load().attempt, "direct", nil), http.StatusOK)
	change := func(action, attempt string, want int) {
		t.Helper()
		request := recoveryGateRequest{recoveryGateID: id, Attempt: attempt, Action: action}
		p.mu.Lock()
		defer p.mu.Unlock()
		if got := p.changeRecoveryGate(t.Context(), request); got != want {
			t.Fatalf("%s %s: got %d, want %d", action, attempt, got, want)
		}
	}
	change("release", "direct", http.StatusConflict)
	change("settle_unbind", "old", http.StatusPreconditionFailed)
	replacePolicy(t, tap, ordinary, http.StatusConflict)
	change("settle_unbind", "direct", http.StatusNoContent)
	change("settle_unbind", "direct", http.StatusNoContent)
	if s := p.active.Load(); !s.ingressClosed() || s.recoveryGate.UnbindPending || s.udpRelay != nil {
		t.Fatal("settlement must clear only the unbind")
	}
	replacePolicy(t, tap, ordinary, http.StatusConflict)
	change("release", "direct", http.StatusNoContent)
	change("release", "direct", http.StatusNoContent)
	upstream, port := listenUDP(t)
	tap.send(t, udpFrame(t, unlistedIP, port, []byte(probePayload)))
	receivePolicyProbe(t, upstream, []byte(probePayload))
	change("seal", "direct", http.StatusNoContent)
	replacePolicy(t, tap, ordinary, http.StatusConflict)
}
