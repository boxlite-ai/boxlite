package main

import (
	"context"
	"errors"
	"net"
	"net/http"
	"net/http/httptest"
	"net/netip"
	"strings"
	"testing"
	"time"
)

func TestScopeCancellationDoesNotWaitForInterfaceScan(t *testing.T) {
	started, release := make(chan struct{}), make(chan struct{})
	defer close(release)
	ctx, cancel := context.WithCancel(t.Context())
	defer cancel()
	result := make(chan error, 1)
	go func() {
		result <- withCloudScope(ctx, func(context.Context) error {
			close(started)
			<-release
			return nil
		}, nil)
	}()
	<-started
	cancel()
	select {
	case err := <-result:
		if !errors.Is(err, context.Canceled) {
			t.Fatalf("accepted canceled scan: %v", err)
		}
	case <-time.After(500 * time.Millisecond):
		t.Fatal("blocked interface scan kept the caller waiting")
	}
}

func TestManagedScopeBoundaries(t *testing.T) {
	cfg := testGvproxyConfig()
	cfg.CloudScope = &cloudScope{Version: 1, Stage: "dev", Box: "test", Instance: strings.Repeat("0", 32),
		Runner: "127.0.0.1/32", CloudRun: "198.51.100.0/24", ManagedProxy: "10.0.1.0/24", GKEPods: "10.1.0.0/16", GKEServices: "10.2.0.0/16", PrivateServices: "10.3.0.0/16", RunnerIPv6: "2600:1900::/64"}
	if err := cfg.preparePlatformScope(); err != nil {
		t.Fatal(err)
	}
	// Exercise both ends of the private and restricted Google API ranges
	// with a qualified device. Otherwise every IPv6 destination is blocked.
	qualified := cfg.guard
	qualified.uplink.device = "runner0"
	for _, literal := range []string{
		"199.36.153.4", "199.36.153.11", "::ffff:199.36.153.7",
		"2600:2d00:2:1000::", "2600:2d00:2:10ff:ffff:ffff:ffff:ffff",
		"2600:2d00:2:2000::", "2600:2d00:2:20ff:ffff:ffff:ffff:ffff",
	} {
		if !qualified.denies(netip.MustParseAddr(literal)) {
			t.Errorf("managed API address %s allowed", literal)
		}
	}
	for _, literal := range []string{"2600:2d00:2:1100::", "2600:2d00:2:2100::"} {
		if qualified.denies(netip.MustParseAddr(literal)) {
			t.Errorf("address outside managed API ranges %s blocked", literal)
		}
	}
	policy := outboundPolicy{Mode: "enabled", AllowNet: []string{"0.0.0.0/0", "::/0"}}
	filter, err := policy.filter(true)
	if err != nil {
		t.Fatal(err)
	}
	d, err := newEgressDialer(filter, cfg.Subnet)
	if err != nil {
		t.Fatal(err)
	}
	d.guard = cfg.guard
	calls := 0
	unavailable := errors.New("connector failed")
	d.connect = func(_ context.Context, _ egressTarget) (net.Conn, error) { calls++; return nil, unavailable }
	d.dial = func(_ context.Context, _, _ string) (net.Conn, error) {
		t.Fatal("direct fallback")
		return nil, unavailable
	}
	for _, literal := range []string{"127.0.0.1", "::ffff:169.254.169.254", "10.1.0.4", "100.64.0.1", "199.36.153.8", "198.51.100.8", "2600:1900::12", "fd12::2", "2002::1"} {
		ip := netip.MustParseAddr(literal)
		for _, protocol := range []string{"udp", "tcp"} {
			target := egressTarget{PolicyIP: ip, ConnectionIP: ip, Port: 443, Protocol: protocol}
			if _, err := d.dialTarget(t.Context(), protocol, target); err == nil || calls != 0 {
				t.Fatalf("%s %s reached connector", literal, protocol)
			}
		}
	}
	public := netip.MustParseAddr("203.0.113.45")
	target := egressTarget{PolicyIP: public, ConnectionIP: public, Port: 443}
	if _, err = d.byAddress(target)(t.Context()); !errors.Is(err, unavailable) || calls != 1 {
		t.Fatalf("unexpected public dial %v, calls %d", err, calls)
	}
	d.resolve = staticResolve("::ffff:169.254.169.254", "198.51.100.7")
	target.Hostname = "api.example.com"
	if _, err = d.byName(target)(t.Context()); err == nil || calls != 1 {
		t.Fatal("protected redial reached transport")
	}
	link := guestLink{guard: d.guard}
	check := func(want int) {
		w := httptest.NewRecorder()
		link.ServeHTTP(w, httptest.NewRequest("GET", "/network/guest-link", nil))
		if w.Code != want {
			t.Fatalf("scope check %d want %d", w.Code, want)
		}
	}
	check(http.StatusOK)
	cfg.CloudScope.Runner = "192.0.2.0/24"
	check(http.StatusServiceUnavailable)
	cfg.CloudScope.Runner = ""
	if err := cfg.preparePlatformScope(); err == nil {
		t.Fatal("missing managed subnet accepted")
	}
}
