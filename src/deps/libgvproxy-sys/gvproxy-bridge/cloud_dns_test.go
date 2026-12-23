package main

import (
	"context"
	"errors"
	"net"
	"net/netip"
	"sync"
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
			ip4 := testRR(t, host+". 30 IN A 203.0.113.8")
			ip6 := testRR(t, host+". 30 IN AAAA 2606:4700::8")
			endpoint, _ := startTestCloudResolver(t, func(_ string, q *dns.Msg) *dns.Msg {
				reply := new(dns.Msg).SetReply(q)
				if q.Question[0].Qtype == dns.TypeA {
					a.Add(1)
					reply.Answer = []dns.RR{ip4}
				} else {
					aaaa.Add(1)
					switch mode {
					case "dual":
						reply.Answer = []dns.RR{ip6}
					case "failure":
						reply.Rcode = dns.RcodeServerFailure
					}
				}
				return reply
			})
			resolver := &cloudDNSResolver{endpoints: []netip.AddrPort{netip.MustParseAddrPort(endpoint)}}
			controller := outboundPolicyController{
				config:    &types.Configuration{Subnet: "192.168.127.0/24"},
				transport: egressTransport{resolve: resolver.lookupHost, resolveFamily: resolver.lookupFamily},
			}
			filter, err := (&outboundPolicy{Mode: "enabled", DenyNet: []string{"203.0.113.8:80"}}).filter(true)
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
			d.guard.protected = []netip.Prefix{netip.MustParsePrefix("2606:4700::/64")}
			if ips, err := d.candidates(t.Context(), host, 80); err == nil {
				t.Fatalf("cached answers bypassed scope or port denial: %v", ips)
			}
			expected := map[string]int32{"ipv4": 0, "dual": 1, "empty": 2, "failure": 2}
			if a.Load() != 1 || aaaa.Load() != expected[mode] {
				t.Fatalf("queries: A=%d AAAA=%d, want A=1 AAAA=%d", a.Load(), aaaa.Load(), expected[mode])
			}
		})
	}
}

func TestGuestAAAA(t *testing.T) {
	endpoint, _ := startTestCloudResolver(t, func(_ string, q *dns.Msg) *dns.Msg {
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
	resolver := &cloudDNSResolver{endpoints: []netip.AddrPort{netip.MustParseAddrPort(endpoint)}}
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

func TestCloudAliasValidation(t *testing.T) {
	for _, tc := range []struct {
		name    string
		records []string
		allowed bool
	}{
		{"chain", []string{"a. 30 IN CNAME b.", "b. 30 IN A 192.0.2.1", "unrelated. 30 IN A 127.0.0.1"}, true},
		{"conflict", []string{"a. 30 IN CNAME b.", "a. 30 IN CNAME c.", "c. 30 IN A 192.0.2.1"}, false},
		{"wrong-family", []string{"a. 30 IN AAAA ::1"}, false},
		{"cycle", []string{"a. 30 IN CNAME b.", "b. 30 IN CNAME a."}, false},
	} {
		t.Run(tc.name, func(t *testing.T) {
			endpoint, _ := startTestCloudResolver(t, func(network string, q *dns.Msg) *dns.Msg {
				response := new(dns.Msg).SetReply(q)
				if network == "udp" {
					response.Truncated = true
					return response
				}
				for _, v := range tc.records {
					response.Answer = append(response.Answer, testRR(t, v))
				}
				return response
			})
			resolver := cloudDNSResolver{endpoints: []netip.AddrPort{netip.MustParseAddrPort(endpoint)}}
			ips, err := resolver.lookupHost(t.Context(), "a.")
			if (err == nil) != tc.allowed || tc.allowed && (len(ips) != 1 || ips[0].String() != "192.0.2.1") {
				t.Fatalf("lookup: %v %v", ips, err)
			}
		})
	}
}

func TestCloudDNSRetriesConfiguredEndpointsAndCancelsLookup(t *testing.T) {
	silent := make(chan struct{})
	entered := make(chan struct{}, 1)
	first, _ := startTestCloudResolver(t, func(_ string, q *dns.Msg) *dns.Msg {
		if q.Question[0].Name == "cancel.example.net." {
			entered <- struct{}{}
			<-silent
		}
		return new(dns.Msg).SetRcode(q, dns.RcodeServerFailure)
	})
	t.Cleanup(func() { close(silent) })
	var retries atomic.Int32
	answer := testRR(t, "retry.example.net. 30 IN A 203.0.113.23")
	second, _ := startTestCloudResolver(t, func(_ string, q *dns.Msg) *dns.Msg {
		retries.Add(1)
		reply := new(dns.Msg).SetReply(q)
		reply.Answer = []dns.RR{answer}
		return reply
	})
	resolver := &cloudDNSResolver{endpoints: []netip.AddrPort{
		netip.MustParseAddrPort(first), netip.MustParseAddrPort(second),
	}}
	ips, err := resolver.lookupHost(t.Context(), "retry.example.net")
	if err != nil || len(ips) != 1 || ips[0].String() != "203.0.113.23" || retries.Load() != 1 {
		t.Fatalf("approved retry: addresses=%v retries=%d err=%v", ips, retries.Load(), err)
	}

	ctx, cancel := context.WithCancel(t.Context())
	defer cancel()
	done := make(chan error, 1)
	go func() {
		_, err := resolver.lookupHost(ctx, "cancel.example.net")
		done <- err
	}()
	select {
	case <-entered:
	case <-time.After(forwardWindow):
		t.Fatal("the first resolver did not receive the query")
	}
	cancel()
	select {
	case err := <-done:
		if !errors.Is(err, context.Canceled) || retries.Load() != 1 {
			t.Fatalf("canceled lookup: retries=%d err=%v", retries.Load(), err)
		}
	case <-time.After(time.Second):
		t.Fatal("cancellation did not interrupt the pending DNS exchange")
	}
}

func startTestCloudResolver(t *testing.T, reply func(string, *dns.Msg) *dns.Msg) (string, func()) {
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
	stop := sync.OnceFunc(func() {
		ctx, cancel := context.WithTimeout(context.Background(), forwardWindow)
		defer cancel()
		if err := udpServer.ShutdownContext(ctx); err != nil {
			t.Error(err)
		}
		if err := tcpServer.ShutdownContext(ctx); err != nil {
			t.Error(err)
		}
	})
	t.Cleanup(stop)
	return tcp.Addr().String(), stop
}

func testRR(t *testing.T, record string) dns.RR {
	t.Helper()
	rr, err := dns.NewRR(record)
	if err != nil {
		t.Error(err)
	}
	return rr
}
