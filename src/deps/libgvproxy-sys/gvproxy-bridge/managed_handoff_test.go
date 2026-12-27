package main

import (
	"context"
	"errors"
	"io"
	"net"
	"net/http"
	"testing"
	"time"

	tapdns "github.com/containers/gvisor-tap-vsock/pkg/services/dns"
	"github.com/containers/gvisor-tap-vsock/pkg/types"
	"github.com/miekg/dns"
	"gvisor.dev/gvisor/pkg/tcpip/header"
)

func TestManagedTCPDelayedGuestHandshake(t *testing.T) {
	upstream, oldPeer := net.Pipe()
	defer upstream.Close()
	defer oldPeer.Close()
	tap, _ := startManagedTap(t, &proxyDNSResolver{connect: func(context.Context, egressTarget) (net.Conn, error) {
		return upstream, nil
	}}, nil)

	// Forward ARP, but withhold the SYN ACK from the guest until B is confirmed.
	guest := &guestTap{conn: tap.conn, frames: make(chan []byte, 64)}
	dial := startGuestStack(t, guest, testGvproxyConfig())
	ctx, cancel := context.WithTimeout(t.Context(), 4*time.Second)
	defer cancel()
	done := make(chan struct{})
	go func() {
		defer close(done)
		conn, err := dial("93.184.216.34", 8080)
		if err == nil {
			defer conn.Close()
			_, _ = io.WriteString(conn, "hello")
		}
	}()
	for {
		select {
		case <-ctx.Done():
			t.Fatal("missing guest SYN ACK")
		case frame := <-tap.frames:
			if isGuestSynAck(frame) {
				p := tap.policy
				if err := replaceManagedRouteForTest(p, ctx, outboundPolicy{Mode: "enabled"}, "B", &proxyDNSResolver{work: p.dnsWork}); err != nil {
					t.Fatal(err)
				}
				if err := oldPeer.SetReadDeadline(time.Now().Add(2 * time.Second)); err != nil {
					t.Fatal(err)
				}
				guest.frames <- frame
				var data [5]byte
				if n, err := oldPeer.Read(data[:]); n != 0 || err != io.EOF {
					t.Fatalf("expected closure without data, got %q, %v", data[:n], err)
				}
				select {
				case <-done:
				case <-ctx.Done():
					t.Fatal("guest did not finish")
				}
				return
			}
			guest.frames <- frame
		}
	}
}

func isGuestSynAck(frame []byte) bool {
	if len(frame) < header.EthernetMinimumSize+header.IPv4MinimumSize || header.Ethernet(frame).Type() != header.IPv4ProtocolNumber {
		return false
	}
	ip := header.IPv4(frame[header.EthernetMinimumSize:])
	if ip.TransportProtocol() != header.TCPProtocolNumber || len(ip.Payload()) < header.TCPMinimumSize {
		return false
	}
	const mask = header.TCPFlagSyn | header.TCPFlagAck
	return header.TCP(ip.Payload()).Flags()&mask == mask
}

func TestManagedDNSLocalZones(t *testing.T) {
	ip := net.IPv4(192, 0, 2, 31)
	zones := []types.Zone{
		{Name: "example.net.", Records: []types.Record{{Name: "host", IP: ip}}},
		{Name: "default.test.", DefaultIP: ip},
	}
	g, err := tapdns.New(nil, nil, zones)
	if err != nil {
		t.Fatal(err)
	}
	check := func(name string, local bool, code int, addr net.IP) {
		t.Helper()
		for _, bound := range []bool{false, true} {
			for _, kind := range []uint16{dns.TypeA, dns.TypeAAAA} {
				q := new(dns.Msg).SetQuestion(name, kind)
				reply := new(dns.Msg).SetReply(q)
				got := g.LocalAnswer(reply, q.Question[0], bound)
				if got != local || reply.Rcode != code {
					t.Errorf("%s %s bound=%v: local=%v, rcode=%d", name, dns.TypeToString[kind], bound, got, reply.Rcode)
					continue
				}
				if kind == dns.TypeA && addr != nil {
					requireGatewayDNSAddress(t, reply, addr.String())
				} else if len(reply.Answer) != 0 {
					t.Errorf("%s returned unexpected records %v", name, reply.Answer)
				}
			}
		}
	}
	check("HoSt.example.NET.", true, dns.RcodeSuccess, ip)
	check("missing.example.net.", true, dns.RcodeNameError, nil)
	check("example.net.", true, dns.RcodeNameError, nil)
	check("default.test.", true, dns.RcodeSuccess, ip)
	check("notexample.net.", false, dns.RcodeSuccess, nil)
	fallback := net.IPv4(192, 0, 2, 32)
	g, err = tapdns.New(nil, nil, append(zones, types.Zone{Name: ".", DefaultIP: fallback}))
	if err != nil {
		t.Fatal(err)
	}
	check("host.example.net.", true, dns.RcodeSuccess, ip)
	check("missing.example.net.", true, dns.RcodeNameError, nil)
	check("notexample.net.", true, dns.RcodeSuccess, fallback)
	check(".", true, dns.RcodeSuccess, fallback)
}

func requireSwitchWaiting(t *testing.T, switched chan error) {
	t.Helper()
	select {
	case err := <-switched:
		switched <- err
		t.Errorf("route change completed while DNS work was admitted: %v", err)
	case <-time.After(50 * time.Millisecond):
	}
}

func TestManagedDNSPendingReplyAfterConfirmation(t *testing.T) {
	tap, gateway := startManagedTap(t, nil, nil)
	p := tap.policy
	ctx, cancel := context.WithTimeout(t.Context(), 3*time.Second)
	defer cancel()
	draining, finish, err := p.active.Load().lookups.begin(ctx)
	if err != nil {
		t.Fatal(err)
	}
	switched := make(chan error, 1)
	go func() {
		switched <- replaceManagedRouteForTest(p, ctx, outboundPolicy{Mode: "enabled"}, "B", &proxyDNSResolver{work: p.dnsWork})
	}()
	<-draining.Done()
	pending := p.active.Load()
	requireSwitchWaiting(t, switched)
	finish()
	if err := <-switched; err != nil {
		t.Fatal(err)
	}
	if pending.state != "pending" || p.active.Load().attempt != "B" {
		t.Fatal("did not straddle route confirmation")
	}
	// A worker captured the pending route but has not joined its lookup work.
	stale := &gatewayDNS{snapshot: func() *outboundSnapshot { return pending }, localAnswer: gateway.localAnswer}
	for _, host := range []string{"host.boxlite.internal.", "external.test."} {
		query := new(dns.Msg).SetQuestion(host, dns.TypeA)
		err := stale.respond(ctx, query, func(*dns.Msg, *udpLinkGeneration) error {
			t.Errorf("sent a retired reply for %s", host)
			return nil
		})
		if !errors.Is(err, context.Canceled) {
			t.Errorf("expected retired query to be cancelled, got %v", err)
		}
	}
	query := new(dns.Msg).SetQuestion("host.boxlite.internal.", dns.TypeA)
	requireGatewayDNSAddress(t, gatewayUDPQuery(t, tap, testGvproxyConfig().GatewayIP, query, forwardWindow), testGvproxyConfig().HostIP)
}

func TestManagedDNSPendingWriteDelaysConfirmation(t *testing.T) {
	tap, gateway := startManagedTap(t, nil, nil)
	p := tap.policy
	old := p.active.Load()
	p.publish(old, "pending")
	ctx, cancel := context.WithTimeout(t.Context(), 3*time.Second)
	defer cancel()
	query := new(dns.Msg).SetQuestion("host.boxlite.internal.", dns.TypeA)
	switched := make(chan error, 1)
	err := gateway.respond(ctx, query, func(_ *dns.Msg, owner *udpLinkGeneration) error {
		go func() {
			switched <- replaceManagedRouteForTest(p, ctx, outboundPolicy{Mode: "enabled"}, "B", &proxyDNSResolver{work: p.dnsWork})
		}()
		select {
		case <-owner.sealed:
		case <-ctx.Done():
			return ctx.Err()
		}
		old.lookups.mu.Lock()
		active := len(old.lookups.active)
		old.lookups.mu.Unlock()
		if active == 0 || p.active.Load().state != "pending" {
			t.Error("retiring route did not account for its DNS write")
		}
		requireSwitchWaiting(t, switched)
		return nil
	})
	if err != nil {
		t.Fatal(err)
	}
	if err := <-switched; err != nil || p.active.Load().attempt != "B" {
		t.Fatalf("confirmation after write: %v", err)
	}
}

func TestManagedFailedBindingRejectsOrdinaryRetry(t *testing.T) {
	tap, _ := startManagedTap(t, nil, nil)
	p := tap.policy
	old := p.active.Load()
	p.nic += 1000
	err := replaceManagedRouteForTest(p, t.Context(), outboundPolicy{Mode: "disabled"}, "bind", &proxyDNSResolver{work: p.dnsWork})
	p.nic -= 1000
	if err == nil {
		t.Fatal("expected binding failure")
	}
	replacePolicy(t, tap, `{"mode":"enabled","deny_net":[]}`, http.StatusConflict)
	requireUnavailablePolicy(t, tap, "uncertain")
	if p.active.Load().attempt != old.attempt {
		t.Fatal("failed switch replaced the route owner")
	}
}
