package main

import (
	"context"
	"errors"
	"net"
	"net/netip"
	"sync/atomic"
	"testing"
	"time"

	tapdns "github.com/containers/gvisor-tap-vsock/pkg/services/dns"
	"github.com/containers/gvisor-tap-vsock/pkg/types"
	"github.com/miekg/dns"
)

func TestManagedDialerCachesOnlySuccessfulFamilies(t *testing.T) {
	for _, mode := range []string{"ipv4", "dual", "empty", "failure"} {
		t.Run(mode, func(t *testing.T) {
			const host = "service.example"
			var a, aaaa atomic.Int32
			lookup := func(_ context.Context, family, _ string) ([]net.IP, error) {
				if family == "ip4" {
					a.Add(1)
					return []net.IP{net.ParseIP("203.0.113.8")}, nil
				}
				aaaa.Add(1)
				switch mode {
				case "dual":
					return []net.IP{net.ParseIP("2606:4700::8")}, nil
				case "failure":
					return nil, context.DeadlineExceeded
				default:
					return nil, nil
				}
			}
			controller := outboundPolicyController{
				config:    &types.Configuration{Subnet: "192.168.127.0/24"},
				transport: egressTransport{resolve: func(ctx context.Context, name string) ([]net.IP, error) { return lookup(ctx, "ip4", name) }, resolveFamily: lookup},
			}
			filter, err := (&outboundPolicy{Mode: "enabled", DenyNet: []string{"203.0.113.8:80", "[2606:4700::8]:80"}}).filter(true)
			if err != nil {
				t.Fatal(err)
			}
			d, err := controller.newDialer(filter)
			if err != nil {
				t.Fatal(err)
			}
			d.nativeReady = func() bool { return mode != "ipv4" }
			want := 1
			if mode == "dual" {
				want = 2
			}
			ips, err := d.candidates(t.Context(), host, 443)
			if err != nil || len(ips) != want {
				t.Fatalf("initial lookup: %v %v", ips, err)
			}
			if ips, err := d.candidates(t.Context(), host, 80); err == nil {
				t.Fatalf("cached answers bypassed port denial: %v", ips)
			}
			expected := map[string]int32{"ipv4": 0, "dual": 1, "empty": 2, "failure": 2}
			if a.Load() != 1 || aaaa.Load() != expected[mode] {
				t.Fatalf("queries: A=%d AAAA=%d, want A=1 AAAA=%d", a.Load(), aaaa.Load(), expected[mode])
			}
		})
	}
}

func TestDirectLookupCapacity(t *testing.T) {
	work := newDNSLookupWork(t.Context())
	for range dnsConcurrentLookups {
		_, done, err := work.begin(t.Context())
		if err != nil {
			t.Fatal(err)
		}
		defer done()
	}
	var calls atomic.Int32
	resolve := func(context.Context, string) ([]net.IP, error) {
		calls.Add(1)
		return nil, nil
	}
	for _, ready := range []bool{false, true} {
		s := outboundSnapshot{dialer: &egressDialer{
			nativeReady: func() bool { return ready },
			resolve:     resolve,
			resolveFamily: func(ctx context.Context, _, host string) ([]net.IP, error) {
				return resolve(ctx, host)
			},
		}}
		s.configureResolution(work)
		if _, err := s.dialer.lookup(t.Context(), "service.example"); !errors.Is(err, errDNSLookupCapacity) || calls.Load() != 0 {
			t.Errorf("ready=%v saturated lookup started %d calls, err=%v", ready, calls.Load(), err)
		}
	}
}

func TestDirectLookupRetirement(t *testing.T) {
	ctx, cancel := context.WithTimeout(t.Context(), 3*time.Second)
	defer cancel()
	work := newDNSLookupWork(ctx)
	started := make(chan struct{}, 2)
	var dials atomic.Int32
	d, err := (egressTransport{
		resolveFamily: func(query context.Context, _, _ string) ([]net.IP, error) {
			started <- struct{}{}
			<-query.Done()
			return []net.IP{net.ParseIP("93.184.216.34")}, nil
		},
		dial: func(context.Context, string, string) (net.Conn, error) {
			dials.Add(1)
			return nil, errors.New("unexpected dial")
		},
	}).newDialer(nil, "192.168.127.0/24")
	if err != nil {
		t.Fatal(err)
	}
	d.nativeReady = func() bool { return true }
	s := outboundSnapshot{dialer: d}
	s.configureResolution(work)
	done := make(chan error, 1)
	go func() {
		_, err := s.dialer.DialHost(ctx, egressTarget{Hostname: "service.example", Port: 443})
		done <- err
	}()
	for range 2 {
		select {
		case <-started:
		case <-ctx.Done():
			t.Fatal("both family resolvers must start")
		}
	}
	if err := s.retire(ctx, nil); err != nil {
		t.Fatal(err)
	}
	select {
	case err := <-done:
		if !errors.Is(err, context.Canceled) || dials.Load() != 0 || len(work.slots) != 0 {
			t.Fatalf("after retirement: %v, dials=%d, slots=%d", err, dials.Load(), len(work.slots))
		}
	case <-time.After(500 * time.Millisecond):
		t.Fatal("route retirement did not cancel both family lookups")
	}
}

func TestDirectLookupPartialAnswer(t *testing.T) {
	for _, slow := range []string{"ip4", "ip6"} {
		t.Run(slow, func(t *testing.T) {
			ctx, cancel := context.WithTimeout(t.Context(), 3*time.Second)
			defer cancel()
			work := newDNSLookupWork(ctx)
			release := make(chan struct{})
			want := net.ParseIP("93.184.216.34")
			if slow == "ip4" {
				want = net.ParseIP("2606:4700::8")
			}
			s := outboundSnapshot{dialer: &egressDialer{
				nativeReady: func() bool { return true },
				resolveFamily: func(query context.Context, family, _ string) ([]net.IP, error) {
					if family != slow {
						return []net.IP{want}, nil
					}
					<-query.Done()
					select {
					case <-release:
					case <-ctx.Done():
					}
					return nil, query.Err()
				},
			}}
			s.configureResolution(work)
			parent, stop := context.WithTimeout(ctx, 600*time.Millisecond)
			defer stop()
			ips, err := s.dialer.lookup(parent, "service.example")
			if err != nil || len(ips) != 1 || !ips[0].Equal(want) {
				t.Fatalf("partial answer: %v %v", ips, err)
			}
			if n := len(work.slots); n != 1 {
				t.Errorf("canceled worker holds %d slots, want 1", n)
			}
			done := make(chan error, 1)
			go func() { done <- s.retire(ctx, nil) }()
			<-s.dnsReplies.sealed
			select {
			case err := <-done:
				close(release)
				t.Fatalf("retired before resolver returned: %v", err)
			case <-time.After(50 * time.Millisecond):
			}
			close(release)
			if err := <-done; err != nil || len(work.slots) != 0 {
				t.Fatalf("retirement: %v, slots=%d", err, len(work.slots))
			}
		})
	}
}

type countingResolver struct{ calls atomic.Int32 }

func (r *countingResolver) ResolveDNS(context.Context, dns.Question) ([]dns.RR, int) {
	r.calls.Add(1)
	return nil, dns.RcodeServerFailure
}

func TestOrdinaryLocalAAAA(t *testing.T) {
	ip := net.IPv4(192, 0, 2, 4)
	for name, ready := range map[string]func() bool{"absent": nil, "disabled": func() bool { return false }, "ready": func() bool { return true }} {
		t.Run(name, func(t *testing.T) {
			for _, root := range []bool{false, true} {
				zones := []types.Zone{
					{Name: "internal.", Records: []types.Record{{Name: "host", IP: ip}}},
					{Name: "default.test.", DefaultIP: ip},
				}
				if root {
					zones = append(zones, types.Zone{Name: ".", DefaultIP: ip})
				}
				upstream := new(countingResolver)
				udp, err := net.ListenPacket("udp4", "127.0.0.1:0")
				if err != nil {
					t.Fatal(err)
				}
				defer udp.Close()
				server, err := tapdns.NewWithResolver(t.Context(), udp, nil, zones, upstream, ready)
				if err != nil {
					t.Fatal(err)
				}
				go func() { _ = server.Serve() }()
				check := func(host string, code int) {
					t.Helper()
					reply, err := dns.Exchange(new(dns.Msg).SetQuestion(host, dns.TypeAAAA), udp.LocalAddr().String())
					if err != nil || reply.Rcode != code || len(reply.Answer) != 0 {
						t.Errorf("%s root=%v want rcode %d, got %v %v", host, root, code, reply, err)
					}
				}
				check("HoSt.INTERNAL.", dns.RcodeSuccess)
				check("missing.internal.", dns.RcodeNameError)
				check("internal.", dns.RcodeNameError)
				check("default.test.", dns.RcodeSuccess)
				local, err := dns.Exchange(new(dns.Msg).SetQuestion("default.test.", dns.TypeA), udp.LocalAddr().String())
				if err != nil {
					t.Fatal(err)
				}
				requireGatewayDNSAddress(t, local, ip.String())
				if root {
					check(".", dns.RcodeSuccess)
					check("notinternal.", dns.RcodeSuccess)
				}
				if upstream.calls.Load() != 0 {
					t.Errorf("forwarded %d local queries", upstream.calls.Load())
				}
				if !root && name == "ready" {
					check("notinternal.", dns.RcodeServerFailure)
					if upstream.calls.Load() != 1 {
						t.Error("expected one external query")
					}
				}
			}
		})
	}
}

func TestGuestAAAA(t *testing.T) {
	endpoint := startTestCloudResolver(t, func(_ string, q *dns.Msg) *dns.Msg {
		answer := new(dns.Msg).SetReply(q)
		switch q.Question[0].Name {
		case "native.test.":
			rr, _ := dns.NewRR("native.test. 30 IN AAAA 2001:db8::1")
			answer.Answer = []dns.RR{rr}
		case "missing.test.":
			answer.Rcode = dns.RcodeNameError
		case "timeout.test.":
			return nil
		}
		return answer
	})
	resolver := &cloudDNSResolver{endpoint: endpoint}
	udp, err := net.ListenPacket("udp4", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	defer udp.Close()
	zones := []types.Zone{{Name: "internal.", Records: []types.Record{{Name: "ipv4", IP: net.IPv4(192, 0, 2, 1)}}}}
	server, err := tapdns.NewWithResolver(t.Context(), udp, nil, zones, resolver, func() bool { return true })
	if err != nil {
		t.Fatal(err)
	}
	go func() { _ = server.Serve() }()
	for _, tc := range []struct {
		host         string
		rcode, count int
	}{
		{"ipv4.internal.", dns.RcodeSuccess, 0},
		{"missing.internal.", dns.RcodeNameError, 0},
		{"ipv4.test.", dns.RcodeSuccess, 0},
		{"missing.test.", dns.RcodeNameError, 0},
		{"native.test.", dns.RcodeSuccess, 1},
		{"timeout.test.", dns.RcodeServerFailure, 0},
	} {
		t.Run(tc.host, func(t *testing.T) {
			client := dns.Client{Timeout: 6 * time.Second}
			m, _, err := client.Exchange(new(dns.Msg).SetQuestion(tc.host, dns.TypeAAAA), udp.LocalAddr().String())
			if err != nil || m.Rcode != tc.rcode || len(m.Answer) != tc.count {
				t.Fatalf("AAAA reply %v, %v", m, err)
			}
		})
	}
}

func TestCloudDNSTruncationAndCancellation(t *testing.T) {
	entered := make(chan struct{}, 1)
	answer := testRR(t, "retry.example.net. 30 IN AAAA 2001:db8::23")
	endpoint := startTestCloudResolver(t, func(network string, q *dns.Msg) *dns.Msg {
		if q.Question[0].Name == "cancel.example.net." {
			entered <- struct{}{}
			return nil
		}
		reply := new(dns.Msg).SetReply(q)
		if network == "udp" {
			reply.Truncated = true
		} else {
			reply.Answer = []dns.RR{answer}
		}
		return reply
	})
	resolver := &cloudDNSResolver{endpoint: endpoint}
	question := func(name string) dns.Question {
		return dns.Question{Name: name, Qtype: dns.TypeAAAA, Qclass: dns.ClassINET}
	}
	ips, err := resolver.query(t.Context(), question("retry.example.net."))
	if err != nil || len(ips.Answer) != 1 || ips.Answer[0].String() != answer.String() {
		t.Fatalf("TCP fallback: addresses=%v err=%v", ips, err)
	}

	ctx, cancel := context.WithCancel(t.Context())
	defer cancel()
	done := make(chan error, 1)
	go func() {
		_, err := resolver.query(ctx, question("cancel.example.net."))
		done <- err
	}()
	select {
	case <-entered:
	case <-time.After(forwardWindow):
		t.Fatal("the resolver did not receive the query")
	}
	cancel()
	select {
	case err := <-done:
		if !errors.Is(err, context.Canceled) {
			t.Fatalf("canceled lookup: %v", err)
		}
	case <-time.After(time.Second):
		t.Fatal("cancellation did not interrupt the pending DNS exchange")
	}
}

func startTestCloudResolver(t *testing.T, reply func(string, *dns.Msg) *dns.Msg) netip.AddrPort {
	t.Helper()
	tcp, port := listenTCP(t)
	udp, err := net.ListenUDP("udp4", &net.UDPAddr{IP: net.IPv4(127, 0, 0, 1), Port: int(port)})
	if err != nil {
		t.Fatal(err)
	}
	readyUDP, readyTCP := make(chan struct{}), make(chan struct{})
	handler := func(network string) dns.Handler {
		return dns.HandlerFunc(func(w dns.ResponseWriter, request *dns.Msg) {
			if answer := reply(network, request); answer != nil {
				_ = w.WriteMsg(answer)
			}
		})
	}
	udpServer := &dns.Server{PacketConn: udp, Handler: handler("udp"), NotifyStartedFunc: func() { close(readyUDP) }}
	tcpServer := &dns.Server{Listener: tcp, Handler: handler("tcp"), NotifyStartedFunc: func() { close(readyTCP) }}
	for _, server := range []*dns.Server{udpServer, tcpServer} {
		go func() {
			if err := server.ActivateAndServe(); err != nil {
				t.Error(err)
			}
		}()
	}
	for _, ready := range []chan struct{}{readyUDP, readyTCP} {
		select {
		case <-ready:
		case <-time.After(forwardWindow):
			t.Fatal("test resolver did not start")
		}
	}
	t.Cleanup(func() {
		ctx, cancel := context.WithTimeout(context.Background(), forwardWindow)
		defer cancel()
		if err := udpServer.ShutdownContext(ctx); err != nil {
			t.Error(err)
		}
		if err := tcpServer.ShutdownContext(ctx); err != nil {
			t.Error(err)
		}
	})
	return tcp.Addr().(*net.TCPAddr).AddrPort()
}

func testRR(t *testing.T, record string) dns.RR {
	t.Helper()
	rr, err := dns.NewRR(record)
	if err != nil {
		t.Error(err)
	}
	return rr
}
