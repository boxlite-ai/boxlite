package main

import (
	"bufio"
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/http/httptest"
	"net/netip"
	"os"
	"strings"
	"testing"
	"time"

	"gvisor.dev/gvisor/pkg/tcpip"
)

func TestOutboundAddressRules(t *testing.T) {
	data, err := os.ReadFile("../../../../tests/fixtures/outbound/contract-v1.json")
	if err != nil {
		t.Fatal(err)
	}
	var fixtures struct {
		Addresses []struct {
			Rule, IP string
			Port     uint16
			Matches  bool
		} `json:"address_cases"`
	}
	if err := json.Unmarshal(data, &fixtures); err != nil || len(fixtures.Addresses) == 0 {
		t.Fatalf("address examples: %v", err)
	}
	for _, c := range fixtures.Addresses {
		r, err := parseOutboundRule(c.Rule)
		if err != nil || r.matches(netip.MustParseAddr(c.IP), "", c.Port) != c.Matches {
			t.Errorf("%+v: %v", c, err)
		}
	}
	for _, n := range []int{0, 1, 64, 65} {
		rules := make([]string, n)
		for i := range rules {
			rules[i] = "203.0.113.1:443"
		}
		for _, p := range []outboundPolicy{{Mode: "enabled", AllowNet: rules}, {Mode: "enabled", DenyNet: rules}} {
			if _, err := p.filter(true); err != nil {
				t.Errorf("%d rules: %v", n, err)
			}
		}
	}
}

func TestLongOutboundLists(t *testing.T) {
	p := outboundPolicy{Mode: "enabled", DenyNet: ruleList{}}
	for range 128 {
		p.AllowNet = append(p.AllowNet, "192.0.2.1")
		p.DenyNet = append(p.DenyNet, "192.0.2.2")
	}
	p.AllowNet = append(p.AllowNet, "203.0.113.7")
	p.DenyNet = append(p.DenyNet, "203.0.113.7:443")
	for _, replace := range []bool{false, true} {
		f, err := p.filter(replace)
		if err != nil {
			t.Fatal(err)
		}
		ip := net.ParseIP("203.0.113.7")
		if !f.admitsAddress(ip, 443) || !f.deniesAddress(ip, 443) || f.deniesAddress(ip, 80) {
			t.Fatal("lost final address or port rule")
		}
		bad := p
		bad.DenyNet = append(bad.DenyNet, "*.")
		if _, err := bad.filter(replace); err == nil {
			t.Fatal("accepted invalid final rule")
		}
	}
}

func BenchmarkOutboundScan(b *testing.B) {
	for _, target := range []struct{ kind, filler, last string }{
		{"TLS", "a", "b"},
		{"TCP", "::1", "::2"},
		{"UDP", "::1", "::2"},
	} {
		for _, full := range []bool{false, true} {
			p := outboundPolicy{Mode: "enabled", AllowNet: ruleList{}, DenyNet: ruleList{}}
			n := 64
			if full {
				empty, _ := json.Marshal(p)
				n = ((64 << 10) - len(empty) + 2) / (2 * (len(target.filler) + 3))
			}
			for range n {
				p.AllowNet = append(p.AllowNet, target.filler)
				p.DenyNet = append(p.DenyNet, target.filler)
			}
			for _, hit := range []bool{false, true} {
				if hit {
					p.AllowNet[n-1] = target.last
				}
				f, err := p.filter(true)
				if err != nil {
					b.Fatal(err)
				}
				b.Run(fmt.Sprintf("%s/%d/hit=%t", target.kind, n, hit), func(b *testing.B) {
					ip := net.ParseIP(target.last)
					dest := tcpip.AddrFromSlice(ip)
					name := observedName{name: target.last, tls: true}
					for b.Loop() {
						var ok bool
						switch target.kind {
						case "TLS":
							ok = !f.policy.deny.hostname(name, 443, true) && f.permitsName(name, 443)
						case "TCP":
							ok = decideTCPRoute(ip, 443, f, nil) == tcpRouteStandardForward
						case "UDP":
							ok = udpDestinationAllowed(dest, 443, f)
						}
						if ok != hit {
							b.Fatal("incorrect policy decision")
						}
					}
				})
			}
		}
	}
}

func TestOutboundStartupAndReplacement(t *testing.T) {
	for _, bad := range []string{`null`, `{"allow_net":[]}`, `{"deny_net":[]}`, `{"allow_net":[],"deny_net":null}`} {
		var cfg GvproxyConfig
		if json.Unmarshal([]byte(`{"allow_net":`+bad+"}"), &cfg) == nil {
			t.Fatalf("accepted %s", bad)
		}
	}
	const legacy = `{"allow_net":["api.example.com:8443"]}`
	const extended = `{"allow_net":{"allow_net":["api.example.com:8443"],"deny_net":[]}}`
	var old struct {
		Allow []string `json:"allow_net"`
	}
	if json.Unmarshal([]byte(legacy), &old) != nil || json.Unmarshal([]byte(extended), &old) == nil {
		t.Fatal("unexpected legacy decoder behavior")
	}
	for _, wire := range []string{legacy, extended} {
		var cfg GvproxyConfig
		if err := json.Unmarshal([]byte(wire), &cfg); err != nil {
			t.Fatal(err)
		}
		p := outboundPolicy{Mode: "enabled", AllowNet: cfg.AllowNet, DenyNet: cfg.DenyNet}
		for _, replacement := range []bool{false, true} {
			f, err := p.filter(replacement)
			if err != nil {
				t.Fatal(err)
			}
			for _, port := range []uint16{80, 443, 8443} {
				for _, tls := range []bool{true, false} {
					n := observedName{"api.example.com", tls}
					want := tls && port == 443 || !tls && port == 80
					if replacement || wire == extended {
						want = port == 8443
					}
					if f.permitsName(n, port) != want {
						t.Fatalf("wire=%s replace=%t port=%d tls=%t", wire, replacement, port, tls)
					}
				}
			}
		}
	}
}

func TestOutboundInternalAddressesAcrossReplacements(t *testing.T) {
	cfg := testGvproxyConfig()
	tap := startNetwork(t, []string{"a.example"})
	check := func(gateway, guest, host bool) {
		t.Helper()
		filter := tap.policy.active.Load().filter
		for ip, want := range map[string]bool{cfg.GatewayIP: gateway, cfg.GuestIP: guest, cfg.HostIP: host} {
			route := decideTCPRoute(net.ParseIP(ip), 8080, filter, nil)
			udp := udpDestinationAllowed(ipv4Addr(t, ip), 8080, filter)
			if (route == tcpRouteStandardForward) != want || udp != want {
				t.Errorf("%s:8080 TCP route %v UDP %v, want allowed=%v", ip, route, udp, want)
			}
		}
	}
	check(true, true, false)
	replacePolicy(t, tap, `{"mode":"enabled","allow_net":["b.example"]}`, http.StatusOK)
	check(true, true, false)
	replacePolicy(t, tap, fmt.Sprintf(`{"mode":"enabled","allow_net":["%s:8080"]}`, cfg.HostIP), http.StatusOK)
	check(false, false, true)
	replacePolicy(t, tap, fmt.Sprintf(`{"mode":"enabled","allow_net":["%s:8080"],"deny_net":["%s:8080"]}`, cfg.Subnet, cfg.GuestIP), http.StatusOK)
	check(true, false, true)
}

func TestOutboundRestorationAtWireLimit(t *testing.T) {
	tap := startNetwork(t, nil)
	const prior = `{"mode":"enabled","allow_net":["a.example%s"]}`
	const clear = `,"deny_net":[]}`
	padding := strings.Repeat(" ", (64<<10)-len(fmt.Sprintf(prior, ""))-len(clear)+1)
	ordinary := fmt.Sprintf(prior, padding)
	restore := strings.TrimSuffix(ordinary, "}") + clear
	replacePolicy(t, tap, ordinary, http.StatusOK)
	replacePolicy(t, tap, `{"mode":"enabled","deny_net":["a.example:443"]}`, http.StatusOK)
	before := tap.policy.active.Load()
	replacePolicy(t, tap, strings.Replace(restore, "a.example", "a.example ", 1), http.StatusBadRequest)
	ctx, cancel := context.WithCancel(context.Background())
	cancel()
	req := httptest.NewRequestWithContext(ctx, http.MethodPut, "/network/outbound", strings.NewReader(restore))
	w := httptest.NewRecorder()
	tap.policy.ServeHTTP(w, req)
	if w.Code != http.StatusServiceUnavailable || tap.policy.active.Load() != before {
		t.Fatalf("failed rollback changed policy or returned %d", w.Code)
	}
	replacePolicy(t, tap, restore, http.StatusOK)
	w = httptest.NewRecorder()
	tap.policy.ServeHTTP(w, httptest.NewRequest(http.MethodGet, "/network/outbound", nil))
	if w.Code != http.StatusOK || strings.TrimSuffix(w.Body.String(), "\n") != restore {
		t.Fatal("readback lost padding or the explicit clear")
	}
}

func TestOutboundDelayedOmission(t *testing.T) {
	tap := startNetwork(t, nil)
	reader, writer := io.Pipe()
	defer writer.Close()
	req := httptest.NewRequest(http.MethodPut, "/network/outbound", reader)
	done := make(chan int, 1)
	go func() {
		w := httptest.NewRecorder()
		tap.policy.ServeHTTP(w, req)
		done <- w.Code
	}()
	if _, err := io.WriteString(writer, `{"mode":"enabled","allow_net":["example.org:8443"]}`); err != nil {
		t.Fatal(err)
	}
	// A is waiting for EOF. Its caller stops waiting but the handler is still live.
	select {
	case <-done:
		t.Fatal("unframed policy was accepted")
	case <-time.After(20 * time.Millisecond):
	}
	replacePolicy(t, tap, `{"mode":"enabled","deny_net":["blocked.test"]}`, http.StatusOK)
	before := tap.policy.active.Load()
	writer.Close()
	select {
	case code := <-done:
		if code != http.StatusBadRequest || tap.policy.active.Load() != before {
			t.Fatalf("omission changed policy, status %d", code)
		}
	case <-time.After(time.Second):
		t.Fatal("delayed request stuck")
	}
	replacePolicy(t, tap, `{"mode":"enabled","deny_net":[]}`, http.StatusOK)
}

func TestOutboundUDPPortAndNameDenies(t *testing.T) {
	tap := startNetwork(t, nil)
	for _, deny := range []string{unlistedIP, "*.example.org"} {
		blocked, port := listenUDP(t)
		permitted, other := listenUDP(t)
		replacePolicy(t, tap, fmt.Sprintf(`{"mode":"enabled","deny_net":["%s:%d"]}`, deny, port), http.StatusOK)
		for _, dest := range []uint16{port, other} {
			tap.send(t, udpFrame(t, unlistedIP, dest, []byte(probePayload)))
		}
		_ = permitted.SetReadDeadline(time.Now().Add(forwardWindow))
		b := make([]byte, 100)
		n, _, err := permitted.ReadFrom(b)
		if err != nil || string(b[:n]) != probePayload {
			t.Fatalf("other port: %v", err)
		}
		assertDatagramDropped(t, blocked, "deny %s:%d", deny, port)
	}
}

func TestOutboundHTTPAuthority(t *testing.T) {
	for _, raw := range []string{"", "\x16", "\x16\x03\x01\x00\x00", "\x16\x03\x01\x00\x02x", "GET / HTTP/1.1\r\nHost: 192.0.2.1\r\n\r\n"} {
		if n := inspectName(bufio.NewReader(strings.NewReader(raw)), nil); n.name != "" {
			t.Errorf("unexpected authority %q for %q", n.name, raw)
		}
	}
	const req = "GET / HTTP/1.1\r\nHost: Api.Example.com:443\r\n"
	for _, raw := range []string{req, req + "Host: api.example.com\r\n\r\n", req + "Host: other.example\r\n\r\n", strings.Replace(req, "/", "http://other.example/", 1) + "\r\n", strings.Replace(req, "443", "bad", 1) + "\r\n", req + "X: " + strings.Repeat("a", 4096) + "\r\n\r\n", req + "\r\nbody"} {
		br := bufio.NewReader(strings.NewReader(raw))
		n := inspectName(br, nil)
		if (n.name == "api.example.com") != (raw == req+"\r\nbody") || n.tls {
			t.Errorf("name %+v for %.60s", n, raw)
		}
		if got, err := io.ReadAll(br); err != nil || string(got) != raw {
			t.Fatal("peek changed bytes")
		}
	}
	r, w := net.Pipe()
	defer r.Close()
	defer w.Close()
	_ = r.SetReadDeadline(time.Now().Add(100 * time.Millisecond))
	go func() { _, _ = io.WriteString(w, req) }()
	if n := inspectName(bufio.NewReader(r), nil); n.name != "" {
		t.Fatal("accepted incomplete request after timeout")
	}
}

func TestOutboundNameAndSecretRoutes(t *testing.T) {
	const name = "api.example.com"
	ip := net.ParseIP("198.51.100.7")
	matcher := NewSecretHostMatcher([]SecretConfig{{Name: "key", Hosts: []string{name}, Placeholder: "<S>", Headers: map[string]string{"Authorization": "Bearer {value}"}, Value: "v"}})
	blocked := outboundPolicy{Mode: "enabled", AllowNet: ruleList{name}, DenyNet: ruleList{"*.example.com:443"}}
	filter, err := blocked.filter(true)
	if err != nil {
		t.Fatal(err)
	}
	for _, n := range []observedName{{name, true}, {name, false}, {}} {
		if route, _ := decideTCPInspectRoute(n, ip, 443, filter, matcher); route != tcpInspectBlock {
			t.Fatalf("expected denial before secret injection for %+v, got %d", n, route)
		}
	}
	for _, allow := range []string{name, "*.example.com", name + ":8443"} {
		p := outboundPolicy{Mode: "enabled", AllowNet: ruleList{allow}, DenyNet: ruleList{"other.example"}}
		f, err := p.filter(true)
		if err != nil {
			t.Fatal(err)
		}
		for _, port := range []uint16{80, 443, 8443} {
			for _, tls := range []bool{true, false} {
				n := observedName{name, tls}
				route, _ := decideTCPInspectRoute(n, ip, port, f, nil)
				want := tls && port == 443 || !tls && port == 80
				if allow == name+":8443" {
					want = port == 8443
				}
				if (route == tcpInspectForward) != want {
					t.Errorf("%s port %d tls=%t route %d", allow, port, tls, route)
				}
				withSecret, _ := decideTCPInspectRoute(n, ip, port, f, matcher)
				if (withSecret == tcpInspectMitm) != (tls && port == 443) {
					t.Errorf("wrong secret route %d for %d tls=%t", withSecret, port, tls)
				}
			}
		}
	}
	for _, allow := range []ruleList{nil, {name + ":8443", "10.0.0.0/8:8443"}, {"10.0.0.0/8:443"}} {
		p := outboundPolicy{Mode: "enabled", AllowNet: allow, DenyNet: ruleList{"unrelated.example"}}
		f, err := p.filter(true)
		if err != nil {
			t.Fatal(err)
		}
		d, r := newTestEgressDialer(t, f, staticResolve("10.0.0.1", "198.51.100.7"))
		expected := "tcp4 198.51.100.7:443"
		if len(allow) == 1 {
			expected = "tcp4 10.0.0.1:443"
		}
		conn, err := d.DialHost(context.Background(), egressTarget{Hostname: name, Port: 443})
		if err != nil {
			t.Fatal(err)
		}
		conn.Close()
		if got := strings.Join(r.snapshot(), ","); got != expected {
			t.Errorf("allow %v got %s want %s", allow, got, expected)
		}
	}
}

func TestOutboundAddressRouteRequiresAssociation(t *testing.T) {
	p := outboundPolicy{Mode: "enabled", AllowNet: ruleList{"0.0.0.0/0"}, DenyNet: ruleList{"*.example.com:443"}}
	f, err := p.filter(true)
	if err != nil {
		t.Fatal(err)
	}
	ip := netip.MustParseAddr("198.51.100.7")
	target := egressTarget{Hostname: "elsewhere.test", PolicyIP: ip, ConnectionIP: ip, Port: 443}
	for _, answer := range []string{"198.51.100.8", "", "198.51.100.7", "error"} {
		res := staticResolve(answer)
		if answer == "" {
			res = staticResolve()
		}
		if answer == "error" {
			res = func(context.Context, string) ([]net.IP, error) { return nil, io.EOF }
		}
		d, r := newTestEgressDialer(t, f, res)
		conn, err := d.byAddress(target)(context.Background())
		if conn != nil {
			conn.Close()
		}
		if (err == nil) != (answer == ip.String()) || (len(r.snapshot()) > 0) != (err == nil) {
			t.Errorf("DNS %q: %v, %v", answer, err, r.snapshot())
		}
	}
	for _, name := range []string{"", "api.example.com"} {
		matcher := NewSecretHostMatcher([]SecretConfig{{Name: "key", Hosts: []string{"api.example.com"}, Placeholder: "<S>", Headers: map[string]string{"Authorization": "Bearer {value}"}, Value: "v"}})
		route, _ := decideTCPInspectRoute(observedName{name, true}, net.IP(ip.AsSlice()), 443, f, matcher)
		if route != tcpInspectBlock {
			t.Errorf("ambiguous or denied name %q granted %d", name, route)
		}
	}
}
