package main

import (
	"context"
	"crypto/tls"
	"encoding/base64"
	"errors"
	"io"
	"net"
	"net/http"
	"testing"
	"time"

	"github.com/miekg/dns"
)

func TestManagedCutoverKeepsTunnelWithoutReusingCredential(t *testing.T) {
	serverTLS, roots := proxyTestTLS(t, newTestCA(t), proxyTestTLSName)
	peer := startProxyTestPeer(t, func(raw *net.TCPConn) error {
		conn := tls.Server(raw, serverTLS)
		auth := "Basic " + base64.StdEncoding.EncodeToString([]byte("fixture-user:fixture-pass"))
		if err := readTestProxyCONNECT(conn, "93.184.216.34:443", auth); err != nil {
			return err
		}
		if _, err := io.WriteString(conn, "HTTP/1.1 200 OK\r\n\r\n"); err != nil {
			return err
		}
		_, err := io.CopyN(conn, conn, 4)
		return err
	})
	cfg := proxyTestConfig("https")
	cfg.roots, cfg.credential = roots, &proxyTestCredential
	connect := mustProxyConnector(t, cfg, proxyTestDial(peer, cfg.endpoint))
	tap := startNetworkWithSeams(t, testGvproxyConfig(), networkSeams{beforeAttach: func(ctx context.Context, p *outboundPolicyController) {
		work := newDNSLookupWork(ctx)
		gateway, err := p.installManagedNetwork(ctx, work, &proxyDNSResolver{connect: connect, work: work}, nil)
		if err != nil {
			t.Fatal(err)
		}
		t.Cleanup(gateway.server.close)
	}})
	dial := tap.policy.active.Load().dialer.byAddress(proxyTestTarget(proxyTestFirstIP))
	conn, err := dial(context.Background())
	if err != nil {
		t.Fatal(err)
	}
	defer conn.Close()
	if err := replaceManagedRouteForTest(tap.policy, context.Background(), outboundPolicy{Mode: "enabled"}, "unbound", nil); err != nil {
		t.Fatal(err)
	}
	if _, err := io.WriteString(conn, "ping"); err != nil {
		t.Fatal(err)
	}
	requireProxyBytes(t, conn, "ping")
	peer.check(t)
	late, err := dial(context.Background())
	requireProxyFailure(t, late, err, context.Canceled)
}

func TestManagedCutoverRetiresCapturedDialer(t *testing.T) {
	entered := make(chan struct{}, 2)
	route, _ := startProxyDNSFixture(t, http.NotFoundHandler())
	route.connect = func(ctx context.Context, _ egressTarget) (net.Conn, error) {
		entered <- struct{}{}
		<-ctx.Done()
		return nil, ctx.Err()
	}
	tap := startNetworkWithSeams(t, testGvproxyConfig(), networkSeams{beforeAttach: func(ctx context.Context, p *outboundPolicyController) {
		gateway, err := p.installManagedNetwork(ctx, route.work, route, nil)
		if err != nil {
			t.Fatal(err)
		}
		t.Cleanup(gateway.server.close)
	}})
	ctx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
	defer cancel()
	// MITM keeps this callback even after the control process reconnects.
	dial := tap.policy.active.Load().dialer.byAddress(proxyTestTarget(proxyTestFirstIP))
	done := make(chan error, 1)
	go func() {
		_, err := dial(ctx)
		done <- err
	}()
	select {
	case <-entered:
	case <-ctx.Done():
		t.Fatal("proxy setup did not start")
	}
	if err := replaceManagedRouteForTest(tap.policy, ctx, outboundPolicy{Mode: "enabled"}, "unbound", nil); err != nil {
		t.Fatal(err)
	}
	select {
	case err := <-done:
		if !errors.Is(err, context.Canceled) {
			t.Fatalf("old setup returned %v", err)
		}
	case <-time.After(forwardWindow):
		t.Fatal("unbind left the previous proxy setup active")
	}
	if conn, err := dial(ctx); conn != nil || !errors.Is(err, context.Canceled) || len(entered) != 0 {
		t.Fatalf("retired callback reached the proxy again: %v", err)
	}
}

type delayedSystemLookup struct {
	hostDNSResolver
	started chan struct{}
}

func (r delayedSystemLookup) LookupIPAddr(ctx context.Context, _ string) ([]net.IPAddr, error) {
	close(r.started)
	<-ctx.Done()
	// A resolver may finish successfully while cancellation is in flight.
	return []net.IPAddr{{IP: net.IPv4(192, 0, 2, 42)}}, nil
}

func TestManagedCutoverDiscardsLateSystemDNS(t *testing.T) {
	route, _ := startProxyDNSFixture(t, http.NotFoundHandler())
	resolver := delayedSystemLookup{started: make(chan struct{})}
	var gateway *gatewayDNS
	tap := startNetworkWithSeams(t, testGvproxyConfig(), networkSeams{beforeAttach: func(ctx context.Context, p *outboundPolicyController) {
		var err error
		gateway, err = p.installManagedNetwork(ctx, route.work, nil, nil)
		if err != nil {
			t.Fatal(err)
		}
		gateway.resolver = resolver
		t.Cleanup(gateway.server.close)
	}})
	ctx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
	defer cancel()
	result := make(chan *dns.Msg, 1)
	go func() {
		result <- gateway.answer(ctx, new(dns.Msg).SetQuestion("target.example.net.", dns.TypeA))
	}()
	select {
	case <-resolver.started:
	case <-ctx.Done():
		t.Fatal("external lookup did not start")
	}
	if err := replaceManagedRouteForTest(tap.policy, ctx, outboundPolicy{Mode: "enabled"}, "bound", route); err != nil {
		t.Fatal(err)
	}
	select {
	case reply := <-result:
		if reply != nil {
			t.Fatalf("delivered old resolver response: %v", reply)
		}
	case <-time.After(forwardWindow):
		t.Fatal("proxy binding left a system DNS lookup active")
	}
}
