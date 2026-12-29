package main

import (
	"context"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"
)

func TestManagedRecoveryGateCanceledSealStopsRepliesBeforeDNSDrains(t *testing.T) {
	id := recoveryGateID{Epoch: "epoch", Generation: "generation"}
	tap := startNetworkWithSeams(t, testGvproxyConfig(), networkSeams{beforeAttach: func(ctx context.Context, p *outboundPolicyController) {
		gateway, err := p.installManagedNetwork(ctx, newDNSLookupWork(ctx), nil, &id)
		if err != nil {
			t.Fatal(err)
		}
		t.Cleanup(gateway.server.close)
	}})
	p := tap.policy
	attempt := p.active.Load().attempt
	change := func(ctx context.Context, action string) int {
		body, err := json.Marshal(recoveryGateRequest{recoveryGateID: id, Attempt: attempt, Action: action})
		if err != nil {
			t.Fatal(err)
		}
		w := httptest.NewRecorder()
		p.ServeHTTP(w, httptest.NewRequestWithContext(ctx, http.MethodPut, outboundRecoveryGatePath, strings.NewReader(string(body))))
		return w.Code
	}
	if code := change(t.Context(), "release"); code != http.StatusNoContent {
		t.Fatalf("release returned %d", code)
	}

	upstream, port := listenUDP(t)
	tap.send(t, udpFrame(t, unlistedIP, port, []byte("request")))
	_ = upstream.SetReadDeadline(time.Now().Add(forwardWindow))
	_, peer, err := upstream.ReadFrom(make([]byte, 64))
	if err != nil {
		t.Fatal(err)
	}
	reply := func(payload string) (string, bool) {
		t.Helper()
		if _, err := upstream.WriteTo([]byte(payload), peer); err != nil {
			t.Fatal(err)
		}
		return readManagedGuestUDP(tap, port, guestSrcPort)
	}
	if got, ok := reply("control"); !ok || got != "control" {
		t.Fatalf("missing UDP control reply, got %q", got)
	}

	lookup, finish, err := p.active.Load().lookups.begin(t.Context())
	if err != nil {
		t.Fatal(err)
	}
	done := make(chan int, 1)
	ctx, cancel := context.WithCancel(t.Context())
	defer cancel()
	go func() { done <- change(ctx, "seal") }()
	select {
	case <-lookup.Done():
	case <-time.After(forwardWindow):
		finish()
		t.Fatal("seal did not cancel the admitted lookup")
	}
	cancel()
	if code := <-done; code != http.StatusServiceUnavailable {
		t.Errorf("canceled seal returned %d", code)
	}
	w := httptest.NewRecorder()
	p.ServeHTTP(w, httptest.NewRequest(http.MethodGet, outboundRecoveryGatePath, nil))
	var status struct {
		State string        `json:"application_state"`
		Gate  *recoveryGate `json:"recovery_gate"`
	}
	if err := json.Unmarshal(w.Body.Bytes(), &status); err != nil || status.Gate == nil ||
		!status.Gate.Closed || status.Gate.Sealed || status.State != "uncertain" {
		t.Errorf("interrupted drain reported %s", w.Body)
	}
	if got, ok := reply("late"); ok {
		t.Errorf("UDP reached guest after interrupted seal: %q", got)
	}
	finish()
	if code := change(t.Context(), "release"); code != http.StatusConflict {
		t.Fatalf("delayed release returned %d", code)
	}
	if code := change(t.Context(), "seal"); code != http.StatusNoContent {
		t.Fatalf("seal retry returned %d", code)
	}
	final := p.active.Load()
	if !final.recoveryGate.Sealed || final.state != "confirmed" || final.udpRelay != nil {
		t.Fatal("seal retry did not finish retirement")
	}
}
