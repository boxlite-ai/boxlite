package main

import (
	"context"
	"crypto/tls"
	"net"
	"net/netip"
	"testing"
	"testing/synctest"
	"time"
)

func TestInspectedScopeLoss(t *testing.T) {
	for _, mitm := range []bool{false, true} {
		name := "forward"
		if mitm {
			name = "tls"
		}
		t.Run(name, func(t *testing.T) {
			const host = "allowed.example"
			bound := make(chan bool, 8)
			dial := func(ctx context.Context, _, _ string) (net.Conn, error) {
				sock := &cloudScopedConn{Conn: newFakeConn(nil)}
				sock.verify = func(context.Context) error {
					bound <- sock.peer != nil
					return net.ErrClosed
				}
				return sock, nil
			}
			if mitm {
				ca := newTestCA(t)
				roots, err := ca.CACertPool()
				if err != nil {
					t.Fatal(err)
				}
				guest, proxy := net.Pipe()
				defer guest.Close()
				go mitmAndForward(proxy, host, func(ctx context.Context) (net.Conn, error) { return dial(ctx, "", "") }, ca, nil)
				_ = guest.SetDeadline(time.Now().Add(forwardWindow))
				conn := tls.Client(guest, &tls.Config{ServerName: host, RootCAs: roots})
				if err := conn.Handshake(); err != nil {
					t.Fatal(err)
				}
				_, _ = conn.Write([]byte("GET / HTTP/1.1\r\nHost: allowed.example\r\n\r\n"))
			} else {
				cfg := testGvproxyConfig()
				cfg.AllowNet = []string{host}
				names := newNameTable(map[string][]string{host: {"198.51.100.1"}})
				tap := startNetworkWithSeams(t, cfg, networkSeams{resolve: names.resolve, dial: dial})
				_, _ = tlsHandshakeTo(t, startGuestStack(t, tap, cfg), unlistedIP, host)
			}
			select {
			case ok := <-bound:
				if !ok {
					t.Fatal("scope failure left guest unbound")
				}
			case <-time.After(forwardWindow):
				t.Fatal("missing upstream check")
			}
		})
	}
}

type udpTestEndpoint struct{ net.Conn }

func (udpTestEndpoint) RemoteAddr() net.Addr { return &net.UDPAddr{IP: net.IPv6loopback, Port: 1234} }

func TestNativeUDPFailedSetupReleasesSlot(t *testing.T) {
	for _, name := range []string{"dial error", "late connection"} {
		t.Run(name, func(t *testing.T) {
			synctest.Test(t, func(t *testing.T) {
				ctrl := newConnController(&RateLimitConfig{MaxActiveConnections: 1}, new(shaperStats), nil)
				release, ok := ctrl.admit(connProtoUDP)
				if !ok {
					t.Fatal("first flow refused")
				}
				guest, client := net.Pipe()
				defer client.Close()
				fwd := nativeUDPForwarder{ctx: t.Context()}
				go func() {
					defer release()
					fwd.serve(udpTestEndpoint{guest}, egressTarget{}, func(ctx context.Context, _ egressTarget) (net.Conn, error) {
						if name == "dial error" {
							return nil, net.ErrClosed
						}
						<-ctx.Done()
						return newFakeConn(nil), nil
					})
				}()
				if _, err := client.Write([]byte("Q")); err != nil {
					t.Fatal(err)
				}
				if name == "late connection" {
					time.Sleep(upstreamDialTimeout)
				}
				synctest.Wait()
				next, ok := ctrl.admit(connProtoTCP)
				if !ok {
					t.Fatal("failed UDP setup retained the only connection slot")
				}
				next()
			})
		})
	}
}
func TestNativeUDPFlowLifetime(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		guest, client := net.Pipe()
		host, server := net.Pipe()
		defer client.Close()
		defer server.Close()
		forwarder := nativeUDPForwarder{ctx: t.Context()}
		target := egressTarget{PolicyIP: netip.MustParseAddr("2606:4700::1"), Port: 53}
		closed := make(chan struct{})
		go func() {
			defer close(closed)
			forwarder.serve(udpTestEndpoint{guest}, target, func(context.Context, egressTarget) (net.Conn, error) { return host, nil })
		}()
		transfer := func(src, dst net.Conn) {
			t.Helper()
			go func() { _, _ = src.Write([]byte("Q")) }()
			var b [1]byte
			if _, err := dst.Read(b[:]); err != nil || b[0] != 'Q' {
				t.Fatalf("relay %q %v", b, err)
			}
			synctest.Wait()
		}
		transfer(client, server)
		for range 3 {
			time.Sleep(60 * time.Second)
			transfer(server, client)
		}
		time.Sleep(89 * time.Second)
		select {
		case <-closed:
			t.Fatal("early idle expiry")
		default:
		}
		time.Sleep(2 * time.Second)
		synctest.Wait()
		select {
		case <-closed:
		default:
			t.Fatal("listener still active after 90s idle")
		}
	})
}
