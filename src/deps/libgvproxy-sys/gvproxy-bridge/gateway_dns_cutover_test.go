package main

import (
	"bytes"
	"context"
	"net"
	"net/http"
	"testing"
	"time"

	"github.com/miekg/dns"
	"gvisor.dev/gvisor/pkg/tcpip"
)

// Stall the real pacer on an unrelated write, after ARP has warmed up.
type dnsPacerBarrier struct {
	net.Conn
	release chan struct{}
	entered chan struct{}
}

func (b *dnsPacerBarrier) Write(frame []byte) (int, error) {
	if string(frame) != "pause-pacer" {
		return b.Conn.Write(frame)
	}
	close(b.entered)
	<-b.release
	return len(frame), nil
}

func TestGatewayDNSDropsQueuedReplyAfterRouteConfirmation(t *testing.T) {
	for _, network := range []string{"udp", "tcp"} {
		t.Run(network, func(t *testing.T) { checkQueuedDNSReply(t, network) })
	}
}

// Observe the actual answer entering the queue, not just a TCP acknowledgement.
type observedDNSQueue struct {
	*shapedConn
	queued chan struct{}
}

func (l observedDNSQueue) Write(frame []byte) (int, error) {
	return l.WriteOwned(frame, nil, nil, nil)
}

func (l observedDNSQueue) WriteOwned(frame []byte, owner tcpip.PacketOwner, admit func() bool, probe func(context.Context) bool) (int, error) {
	n, err := l.shapedConn.WriteOwned(frame, owner, admit, probe)
	if err == nil && bytes.Contains(frame, []byte{192, 0, 2, 31}) {
		select {
		case l.queued <- struct{}{}:
		default:
		}
	}
	return n, err
}

func checkQueuedDNSReply(t *testing.T, network string) {
	cfg := testGvproxyConfig()
	route, _ := startProxyDNSFixture(t, http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		query := readFixtureDNSRequest(w, r)
		if query == nil {
			return
		}
		reply := new(dns.Msg).SetReply(query)
		reply.Answer = []dns.RR{&dns.A{Hdr: fixtureDNSHeader(query.Question[0].Name, dns.TypeA), A: net.IPv4(93, 184, 216, 34)}}
		writeFixtureDNSReply(w, reply)
	}))
	link := observedDNSQueue{queued: make(chan struct{}, 1)}
	barrier := &dnsPacerBarrier{entered: make(chan struct{}), release: make(chan struct{})}
	tap := startNetworkWithSeams(t, cfg, networkSeams{
		beforeAttach: func(ctx context.Context, p *outboundPolicyController) {
			gateway, err := p.installManagedNetwork(ctx, route.work, nil, nil)
			if err != nil {
				t.Fatal(err)
			}
			gateway.resolver = new(gatewayTestSystemResolver)
			t.Cleanup(gateway.server.close)
		},
		wrapGuestLink: func(conn net.Conn) net.Conn {
			barrier.Conn = conn
			link.shapedConn = newShapedConn(barrier, 4, &RateLimitConfig{RX: bucketCfg(65536, 100)}, nil)
			return link
		},
	})
	ctx, cancel := context.WithTimeout(context.Background(), forwardWindow)
	defer cancel()
	defer close(barrier.release)
	query := new(dns.Msg).SetQuestion("service.example.net.", dns.TypeA)
	var session *dns.Conn
	var reconnect func() *dns.Conn
	if network == "tcp" {
		dial := startGuestStack(t, tap, cfg)
		reconnect = func() *dns.Conn {
			conn, err := dial(cfg.GatewayIP, 53)
			if err != nil {
				t.Fatal(err)
			}
			t.Cleanup(func() { _ = conn.Close() })
			return &dns.Conn{Conn: conn}
		}
		session = reconnect()
	} else {
		requireGatewayDNSAddress(t, gatewayUDPQuery(t, tap, cfg.GatewayIP, query, forwardWindow), "192.0.2.31")
		<-link.queued
	}
	if _, err := link.Write([]byte("pause-pacer")); err != nil {
		t.Fatal(err)
	}
	select {
	case <-barrier.entered:
	case <-ctx.Done():
		t.Fatal("pacer did not reach the barrier")
	}
	if session != nil {
		if err := session.WriteMsg(query); err != nil {
			t.Fatal(err)
		}
	} else {
		wire, err := query.Pack()
		if err != nil {
			t.Fatal(err)
		}
		tap.send(t, udpFrame(t, cfg.GatewayIP, 53, wire))
	}
	select {
	case <-ctx.Done():
		t.Fatal("no DNS reply reached the paced queue")
	case <-link.queued:
	}
	if err := replaceManagedRouteForTest(tap.policy, ctx, outboundPolicy{Mode: "enabled"}, "bound", route); err != nil {
		t.Fatal(err)
	}
	barrier.release <- struct{}{}
	if session != nil {
		requireGatewayDNSAddress(t, gatewayTCPQuery(t, reconnect(), query, forwardWindow), "93.184.216.34")
		_ = session.SetReadDeadline(time.Now().Add(400 * time.Millisecond))
		if reply, err := session.ReadMsg(); err == nil {
			t.Fatalf("retired TCP reply reached guest after confirmation: %v", reply.Answer)
		}
		return
	}
	// Reuse the query ID and source port. The first answer must use the new route.
	requireGatewayDNSAddress(t, gatewayUDPQuery(t, tap, cfg.GatewayIP, query, forwardWindow), "93.184.216.34")
}
