package main

import (
	"context"
	"errors"
	"io"
	"net"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync/atomic"
	"testing"
	"time"
)

func TestRegisteredProxyFiltersEachLookupBeforeDial(t *testing.T) {
	cfg := proxyTestConfig("http")
	var lookups, dials int
	connect, err := newRegisteredProxyConnector(cfg, proxyTestTLSName, cfg.endpoint.Port(), func(_ context.Context, host string) ([]net.IP, error) {
		if host != proxyTestTLSName+"." {
			t.Fatalf("unexpected bootstrap host %q", host)
		}
		lookups++
		answers := []net.IP{net.ParseIP("::ffff:127.0.0.1"), net.ParseIP("169.254.169.254"), net.ParseIP("192.168.0.2")}
		if lookups == 1 {
			answers = append(answers, net.ParseIP(cfg.endpoint.Addr().String()))
		}
		return answers, nil
	}, func(_ context.Context, network, address string) (net.Conn, error) {
		dials++
		if network != "tcp" || address != cfg.endpoint.String() {
			t.Fatalf("unexpected proxy dial %s %s", network, address)
		}
		return nil, errors.New("controlled refusal")
	})
	if err != nil {
		t.Fatal(err)
	}
	for i := 1; i <= 2; i++ {
		conn, err := connect(t.Context(), proxyTestTarget(proxyTestFirstIP))
		requireProxyFailure(t, conn, err, proxyUnreachable)
		if lookups != i || dials != 1 {
			t.Fatalf("connection %d made %d lookups and %d dials", i, lookups, dials)
		}
	}
}

func TestManagedSwitchCancelsOnlyUnfinishedTCP(t *testing.T) {
	entered := make(chan struct{})
	var calls atomic.Int32
	live, peer := net.Pipe()
	defer peer.Close()
	defer live.Close()
	a := &proxyDNSResolver{connect: func(ctx context.Context, _ egressTarget) (net.Conn, error) {
		if calls.Add(1) == 1 {
			return live, nil
		}
		close(entered)
		<-ctx.Done()
		return nil, ctx.Err()
	}}
	tap := startNetworkWithSeams(t, testGvproxyConfig(), networkSeams{beforeAttach: func(ctx context.Context, p *outboundPolicyController) {
		a.work = newDNSLookupWork(ctx)
		gateway, err := p.installManagedNetwork(ctx, a.work, a, nil)
		if err != nil {
			t.Fatal(err)
		}
		t.Cleanup(gateway.server.close)
	}})
	ctx, cancel := context.WithTimeout(t.Context(), 3*time.Second)
	defer cancel()
	target := proxyTestTarget(proxyTestFirstIP)
	dialA := tap.policy.active.Load().dialer.byAddress(target)
	established, err := dialA(ctx)
	if err != nil {
		t.Fatal(err)
	}
	done := make(chan error, 1)
	go func() { _, err := dialA(ctx); done <- err }()
	select {
	case <-entered:
	case <-ctx.Done():
		t.Fatal("second handshake did not begin")
	}
	var newDials atomic.Int32
	refused := errors.New("B refused")
	b := &proxyDNSResolver{work: a.work, connect: func(context.Context, egressTarget) (net.Conn, error) {
		newDials.Add(1)
		return nil, refused
	}}
	if err := replaceManagedRouteForTest(tap.policy, ctx, outboundPolicy{Mode: "enabled"}, "switch-b", b); err != nil {
		t.Fatal(err)
	}
	select {
	case err := <-done:
		if !errors.Is(err, context.Canceled) {
			t.Fatalf("unfinished dial returned %v", err)
		}
	case <-ctx.Done():
		t.Fatal("old setup survived cutover")
	}
	if _, err := dialA(ctx); !errors.Is(err, context.Canceled) {
		t.Fatal("retired dialer reused an old credential")
	}
	if _, err := tap.policy.active.Load().dialer.byAddress(target)(ctx); !errors.Is(err, refused) || newDials.Load() != 1 || calls.Load() != 2 {
		t.Fatalf("fresh flow did not use B alone: %v", err)
	}
	_ = established.SetDeadline(time.Now().Add(time.Second))
	go func() { _, _ = io.WriteString(peer, "ok") }()
	requireProxyBytes(t, established, "ok")
}

func TestManagedProxyChangeRequiresExplicitRouteAndPredecessor(t *testing.T) {
	tap := startNetworkWithSeams(t, testGvproxyConfig(), networkSeams{beforeAttach: func(ctx context.Context, p *outboundPolicyController) {
		gateway, err := p.installManagedNetwork(ctx, newDNSLookupWork(ctx), nil, nil)
		if err != nil {
			t.Fatal(err)
		}
		t.Cleanup(gateway.server.close)
	}})
	before := tap.policy.active.Load()
	gate := before.recoveryGate
	send := func(body string, want int) {
		t.Helper()
		w := httptest.NewRecorder()
		tap.policy.ServeHTTP(w, httptest.NewRequest(http.MethodPut, "/network/outbound", strings.NewReader(body)))
		if w.Code != want {
			t.Fatalf("got %d, want %d: %s", w.Code, want, w.Body)
		}
	}
	valid := proxyUpdateBody(t, "enabled", gate.Epoch, before.attempt, "new", nil)
	send(strings.Replace(valid, `,"route":null`, "", 1), http.StatusBadRequest)
	send(strings.Replace(valid, `"route":null`, `"route":"keep"`, 1), http.StatusPreconditionFailed)
	send(proxyUpdateBody(t, "enabled", gate.Epoch, "stale", "new", nil), http.StatusPreconditionFailed)
	if tap.policy.active.Load() != before {
		t.Fatal("refused change replaced route")
	}
	send(valid, http.StatusOK)
	send(valid, http.StatusPreconditionFailed)
}
func TestManagedFirstBindCancelsDirectSetup(t *testing.T) {
	started := make(chan struct{})
	var attempts atomic.Int32
	tap := startNetworkWithSeams(t, testGvproxyConfig(), networkSeams{
		dial: func(ctx context.Context, _, _ string) (net.Conn, error) {
			if attempts.Add(1) == 1 {
				close(started)
			}
			<-ctx.Done()
			return nil, ctx.Err()
		},
		beforeAttach: func(ctx context.Context, p *outboundPolicyController) {
			gateway, err := p.installManagedNetwork(ctx, newDNSLookupWork(ctx), nil, nil)
			if err != nil {
				t.Fatal(err)
			}
			t.Cleanup(gateway.server.close)
		},
	})
	ctx, cancel := context.WithTimeout(t.Context(), 3*time.Second)
	defer cancel()
	direct := tap.policy.active.Load().dialer.byAddress(proxyTestTarget(proxyTestFirstIP))
	finished := make(chan error, 1)
	go func() { _, err := direct(ctx); finished <- err }()
	select {
	case <-started:
	case <-ctx.Done():
		t.Fatal("direct connection did not start")
	}
	route := &proxyDNSResolver{work: tap.policy.dnsWork}
	if err := replaceManagedRouteForTest(tap.policy, ctx, outboundPolicy{Mode: "enabled"}, "first-bind", route); err != nil {
		t.Fatal(err)
	}
	select {
	case err := <-finished:
		if !errors.Is(err, context.Canceled) {
			t.Fatalf("direct setup returned %v", err)
		}
	case <-time.After(forwardWindow):
		t.Fatal("direct dial survived first bind")
	}
	if _, err := direct(ctx); !errors.Is(err, context.Canceled) || attempts.Load() != 1 {
		t.Fatal("stale callback dialed directly after binding")
	}
}

func TestManagedHostAliasNeverReachesProxy(t *testing.T) {
	checkManagedTargets(t, outboundPolicy{Mode: "enabled", UDP: "proxy"}, testGvproxyConfig().HostIP)
}

func TestManagedPortDenialsBeforeProxy(t *testing.T) {
	checkManagedTargets(t, outboundPolicy{
		Mode: "enabled", UDP: "proxy",
		AllowNet: ruleList{"93.184.216.0/24:8080", "93.184.216.0/24:8081"},
		DenyNet:  ruleList{"93.184.216.35:8080", "93.184.216.35:8081"},
	}, "93.184.216.35")
}

func checkManagedTargets(t *testing.T, policy outboundPolicy, denied string) {
	t.Helper()
	cfg := testGvproxyConfig()
	calls := make(chan string, 4)
	route := &proxyDNSResolver{
		binding: &managedProxyBinding{RegistrationID: "registration", Epoch: "boot"},
		connect: func(_ context.Context, target egressTarget) (net.Conn, error) {
			calls <- target.Protocol
			return nil, errors.New("refused")
		},
	}
	tap := startNetworkWithSeams(t, cfg, networkSeams{beforeAttach: func(ctx context.Context, p *outboundPolicyController) {
		route.work = newDNSLookupWork(ctx)
		gateway, err := p.installManagedNetwork(ctx, route.work, route, nil)
		if err != nil {
			t.Fatal(err)
		}
		t.Cleanup(gateway.server.close)
	}})
	if err := replaceManagedRouteForTest(tap.policy, t.Context(), policy, "bound", route); err != nil {
		t.Fatal(err)
	}
	installed := tap.policy.active.Load()
	release := recoveryGateRequest{recoveryGateID: installed.proxyUDP.recoveryGateID, Action: "release_udp", Attempt: installed.attempt, Binding: route.binding}
	if got := tap.policy.changeRecoveryGate(t.Context(), release); got != http.StatusNoContent {
		t.Fatalf("UDP release returned %d", got)
	}
	tap.send(t, tcpSynFrame(t, denied, 8080))
	tap.send(t, udpFrame(t, denied, 8081, []byte("denied")))
	select {
	case protocol := <-calls:
		t.Fatalf("denied %s reached %s connector", denied, protocol)
	case <-time.After(forwardWindow):
	}
	tap.send(t, tcpSynFrame(t, "93.184.216.34", 8080))
	tap.send(t, udpFrame(t, "93.184.216.34", 8081, []byte("permitted")))
	seen := map[string]bool{}
	for len(seen) < 2 {
		select {
		case protocol := <-calls:
			seen[protocol] = true
		case <-time.After(forwardWindow):
			t.Fatalf("public controls reached %v", seen)
		}
	}
}
