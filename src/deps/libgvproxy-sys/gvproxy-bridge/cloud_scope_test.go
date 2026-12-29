package main

import (
	"context"
	"encoding/json"
	"errors"
	"io"
	"net"
	"net/http"
	"net/http/httptest"
	"net/netip"
	"strings"
	"syscall"
	"testing"
	"time"
)

func TestManagedProbePressure(t *testing.T) {
	for _, cause := range []string{"descriptors", "scan slots"} {
		t.Run(cause, func(t *testing.T) {
			verify := func(context.Context) error { return syscall.EMFILE }
			if cause == "scan slots" {
				for range cap(deliveryScans) {
					deliveryScans <- struct{}{}
					defer func() { <-deliveryScans }()
				}
				verify = func(context.Context) error { return nil }
				d := egressDialer{guard: platformGuard{cloud: true}}
				target := egressTarget{ConnectionIP: netip.MustParseAddr("2001:db8::1")}
				_, err := d.scopedDial(t.Context(), target, func() (net.Conn, error) {
					t.Fatal("dialed without verification")
					return nil, nil
				})
				if err == nil || !strings.Contains(err.Error(), "capacity") {
					t.Fatalf("expected saturated probes to reject setup, got %v", err)
				}
			}
			for _, read := range []bool{false, true} {
				host, server := net.Pipe()
				defer server.Close()
				guest, client := net.Pipe()
				defer client.Close()
				conn := &cloudScopedConn{Conn: host, verify: verify}
				bindCloudPeer(conn, guest)
				for _, c := range []net.Conn{host, server, client} {
					_ = c.SetDeadline(time.Now().Add(time.Second))
				}
				var n int
				var err error
				if read {
					go func() { _, _ = server.Write([]byte("reply")) }()
					n, err = conn.Read(make([]byte, 5))
				} else {
					n, err = conn.Write([]byte("request"))
				}
				if n != 0 || err == nil || (cause == "descriptors" && !errors.Is(err, syscall.EMFILE)) {
					t.Fatalf("unchecked I/O: %d, %v", n, err)
				}
				for _, peer := range []net.Conn{server, client} {
					if _, err := peer.Read(make([]byte, 1)); err != io.EOF {
						t.Fatalf("peer did not see closure: %v", err)
					}
				}
			}
		})
	}
}

func TestScopeCancellationDoesNotWaitForInterfaceScan(t *testing.T) {
	started, release := make(chan struct{}), make(chan struct{})
	defer close(release)
	ctx, cancel := context.WithCancel(t.Context())
	defer cancel()
	result := make(chan error, 1)
	go func() {
		result <- boundedScan(ctx, deliveryScans, func(context.Context) error {
			close(started)
			<-release
			return nil
		})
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

func TestCompactRunnerScope(t *testing.T) {
	for _, extra := range []string{"", `,"cloud_run":"10.2.0.0/16","instance":"old"`} {
		var scope cloudScope
		if err := json.Unmarshal([]byte(`{"version":1,"stage":"dev","box":"box1","runner":"10.0.0.0/16"`+extra+`}`), &scope); err != nil {
			t.Fatal(err)
		}
		if err := scope.validate(); err != nil {
			t.Fatal(err)
		}
		data, err := json.Marshal(scope)
		if err != nil || strings.Contains(string(data), "cloud_run") || strings.Contains(string(data), "instance") {
			t.Fatalf("unexpected live scope %s: %v", data, err)
		}
	}
}

func TestManagedScopeBoundaries(t *testing.T) {
	cfg := testGvproxyConfig()
	cfg.CloudScope = &cloudScope{Version: 1, Stage: "dev", Box: "test",
		Runner: "127.0.0.1/32", RunnerIPv6: "2600:1900::/64"}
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
		"2600:2d00:2:1100::", "2600:2d00:2:2100::",
	} {
		if qualified.denies(netip.MustParseAddr(literal)) {
			t.Errorf("deployment scope overrode policy for %s", literal)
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
	for _, literal := range []string{"2600:1900::12", "fd12::2", "2002::1"} {
		ip := netip.MustParseAddr(literal)
		for _, protocol := range []string{"udp", "tcp"} {
			target := egressTarget{PolicyIP: ip, ConnectionIP: ip, Port: 443, Protocol: protocol}
			if _, err := d.dialTarget(t.Context(), protocol, target); err == nil || calls != 0 {
				t.Fatalf("%s %s reached connector", literal, protocol)
			}
		}
	}
	private := netip.MustParseAddr("10.1.0.4")
	target := egressTarget{PolicyIP: private, ConnectionIP: private, Port: 443}
	if _, err = d.byAddress(target)(t.Context()); !errors.Is(err, unavailable) || calls != 1 {
		t.Fatalf("unexpected private dial %v, calls %d", err, calls)
	}
	d.resolve = staticResolve("::ffff:169.254.169.254")
	target.Hostname = "api.example.com"
	if _, err = d.byName(target)(t.Context()); err == nil || calls != 1 {
		t.Fatal("metadata redial reached transport")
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
