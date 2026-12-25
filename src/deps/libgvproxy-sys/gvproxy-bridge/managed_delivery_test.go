package main

import (
	"context"
	"crypto/tls"
	"net"
	"net/http"
	"net/netip"
	"testing"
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

func startReplyRelay(t *testing.T, pool *udpFlowPool, addr string, verify func(context.Context) error) (net.Conn, net.Conn) {
	t.Helper()
	guest, client := net.Pipe()
	host, server := net.Pipe()
	t.Cleanup(func() { client.Close(); server.Close() })
	pool.slots <- struct{}{}
	target := egressTarget{PolicyIP: netip.MustParseAddr(addr), Port: 53}
	go pool.relay(guest, target, func(context.Context, egressTarget) (net.Conn, error) {
		if verify != nil {
			return &cloudScopedConn{Conn: host, verify: verify}, nil
		}
		return host, nil
	}, time.Now().Add(forwardWindow))
	_ = client.SetDeadline(time.Now().Add(4 * time.Second))
	_ = server.SetDeadline(time.Now().Add(4 * time.Second))
	if _, err := client.Write([]byte("Q")); err != nil {
		t.Fatal(err)
	}
	if _, err := server.Read(make([]byte, 1)); err != nil {
		t.Fatal(err)
	}
	return client, server
}

func TestMixedReplyIsolation(t *testing.T) {
	for _, stage := range []string{"read", "write"} {
		t.Run(stage, func(t *testing.T) {
			cfg := dualConfig()
			tap := startNetworkWith(t, cfg)
			confirmLink(t, tap, cfg.IPv6, http.StatusNoContent)
			pool := tap.policy.transport.link.flows
			stall, release := make(chan struct{}), make(chan struct{})
			count := 0
			blocked := 2
			if stage == "write" {
				blocked = 3
			}
			six, server := startReplyRelay(t, pool, "2606:4700:4700::1111", func(ctx context.Context) error {
				count++
				if count == blocked {
					close(stall)
					select {
					case <-release:
					case <-ctx.Done():
						return ctx.Err()
					}
				}
				return nil
			})
			four, v4 := startReplyRelay(t, pool, "198.51.100.22", nil)
			if _, err := server.Write([]byte("A")); err != nil {
				t.Fatal(err)
			}
			select {
			case <-stall:
			case <-time.After(forwardWindow):
				t.Fatal("native check not reached")
			}
			if _, err := v4.Write([]byte("4")); err != nil {
				t.Fatal(err)
			}
			_ = four.SetReadDeadline(time.Now().Add(400 * time.Millisecond))
			var b [1]byte
			if _, err := four.Read(b[:]); err != nil || b[0] != '4' {
				t.Error("native check blocked IPv4", err)
			}
			replacePolicy(t, tap, `{"mode":"disabled"}`, http.StatusOK)
			replacePolicy(t, tap, `{"mode":"enabled","deny_net":[]}`, http.StatusOK)
			close(release)
			if _, err := server.Write([]byte("B")); err != nil {
				t.Fatal(err)
			}
			if _, err := six.Read(b[:]); err != nil || b[0] != 'B' {
				t.Fatalf("expected new interval B, got %q %v", b, err)
			}
		})
	}
}
