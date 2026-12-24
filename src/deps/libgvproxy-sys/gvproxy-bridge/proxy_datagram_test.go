package main

import (
	"bufio"
	"bytes"
	"context"
	"crypto/tls"
	"encoding/binary"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/netip"
	"testing"
	"time"
)

func TestRegisteredProxyHTTPDatagrams(t *testing.T) {
	serverTLS, roots := proxyTestTLS(t, newTestCA(t), proxyTestTLSName)
	for _, scheme := range []string{"http", "https"} {
		t.Run(scheme, func(t *testing.T) {
			cfg := proxyTestConfig(scheme)
			cfg.roots = roots
			cfg.credential = &proxyTestCredential
			peer := startProxyTestPeer(t, func(socket *net.TCPConn) error {
				var conn net.Conn = socket
				if scheme == "https" {
					conn = tls.Server(conn, serverTLS)
				}
				reads := bufio.NewReader(conn)
				request, err := http.ReadRequest(reads)
				if err != nil {
					return err
				}
				wantURI := scheme + "://proxy.example.net:3128/.well-known/masque/udp/2001%3A4860%3A%3A1/443/"
				if request.Method != "GET" || request.RequestURI != wantURI || request.Header.Get("Upgrade") != "connect-udp" ||
					request.Header.Get("Capsule-Protocol") != "?1" || request.Header.Get("Proxy-Authorization") != "Basic Zml4dHVyZS11c2VyOmZpeHR1cmUtcGFzcw==" {
					return fmt.Errorf("unexpected UDP upgrade request %s %s", request.Method, request.RequestURI)
				}
				response := "HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: connect-udp\r\nCapsule-Protocol: ?1\r\n\r\n"
				// A real stream can deliver two capsules together with the header terminator.
				if _, err := conn.Write(append([]byte(response), 0, 4, 0, 'o', 'n', 'e', 0, 4, 0, 't', 'w', 'o')); err != nil {
					return err
				}
				want := []byte{0, 4, 0, 'u', 'd', 'p'}
				got := make([]byte, len(want))
				if _, err := io.ReadFull(reads, got); err != nil || !bytes.Equal(got, want) {
					return fmt.Errorf("outbound capsule %x, %v", got, err)
				}
				return nil
			})
			connect, err := newRegisteredProxyConnector(cfg, proxyTestTLSName, cfg.endpoint.Port(),
				func(context.Context, string) ([]net.IP, error) {
					return []net.IP{net.IP(cfg.endpoint.Addr().AsSlice())}, nil
				},
				proxyTestDial(peer, cfg.endpoint))
			if err != nil {
				t.Fatal(err)
			}
			ip := netip.MustParseAddr("2001:4860::1")
			conn, err := connect(t.Context(), egressTarget{PolicyIP: ip, ConnectionIP: ip, Port: 443, Protocol: "udp"})
			if err != nil {
				t.Fatal(err)
			}
			defer conn.Close()
			_ = conn.SetDeadline(time.Now().Add(5 * time.Second))
			requireDatagram(t, conn, "one")
			requireDatagram(t, conn, "two")
			if n, err := conn.Write([]byte("udp")); err != nil || n != 3 {
				t.Fatalf("datagram write %d, %v", n, err)
			}
			peer.check(t)
		})
	}
}

func TestRegisteredProxySOCKS5Datagrams(t *testing.T) {
	relay, err := net.ListenUDP("udp4", &net.UDPAddr{IP: net.IPv4(127, 0, 0, 1)})
	if err != nil {
		t.Fatal(err)
	}
	defer relay.Close()
	_ = relay.SetDeadline(time.Now().Add(5 * time.Second))
	port := uint16(relay.LocalAddr().(*net.UDPAddr).Port)
	cfg := proxyTestConfig("socks5")
	peer := startProxyTestPeer(t, func(control *net.TCPConn) error {
		if err := requireTestWireBytes(control, []byte{5, 1, 0}); err != nil {
			return err
		}
		if _, err := control.Write([]byte{5, 0}); err != nil {
			return err
		}
		if err := requireTestWireBytes(control, []byte{5, 3, 0, 1, 0, 0, 0, 0, 0, 0}); err != nil {
			return err
		}
		_, err := control.Write(binary.BigEndian.AppendUint16([]byte{5, 0, 0, 1, 0, 0, 0, 0}, port))
		if err != nil {
			return err
		}
		return requirePeerClose(control)
	})
	dialTCP := proxyTestDial(peer, cfg.endpoint)
	connect, err := newRegisteredProxyConnector(cfg, cfg.endpoint.Addr().String(), cfg.endpoint.Port(), nil,
		func(ctx context.Context, network, address string) (net.Conn, error) {
			if network == "udp4" {
				if want := netip.AddrPortFrom(cfg.endpoint.Addr(), port).String(); address != want {
					return nil, fmt.Errorf("unexpected relay %s, want %s", address, want)
				}
				return (&net.Dialer{}).DialContext(ctx, network, relay.LocalAddr().String())
			}
			return dialTCP(ctx, network, address)
		})
	if err != nil {
		t.Fatal(err)
	}
	target := proxyTestTarget(proxyTestFirstIP)
	target.Protocol = "udp"
	conn, err := connect(t.Context(), target)
	if err != nil {
		t.Fatal(err)
	}
	defer conn.Close()
	_ = conn.SetDeadline(time.Now().Add(5 * time.Second))
	if _, err := conn.Write([]byte("udp")); err != nil {
		t.Fatal(err)
	}
	var packet [64]byte
	n, client, err := relay.ReadFromUDP(packet[:])
	want := []byte{0, 0, 0, 1, 93, 184, 216, 34, 1, 187, 'u', 'd', 'p'}
	if err != nil || !bytes.Equal(packet[:n], want) {
		t.Fatalf("unexpected SOCKS datagram %x, %v", packet[:n], err)
	}
	for _, reply := range [][]byte{
		{0, 0, 1, 1, 93, 184, 216, 34, 1, 187, 'x'},
		{0, 0, 0, 1, 93, 184, 216, 35, 1, 187, 'x'},
		{0, 0, 0, 1, 93, 184, 216, 34, 1, 187, 'o', 'k'},
	} {
		if _, err := relay.WriteToUDP(reply, client); err != nil {
			t.Fatal(err)
		}
	}
	requireDatagram(t, conn, "ok")
	_ = conn.Close()
	peer.check(t)
}

func TestRegisteredProxySOCKS5RejectsForeignRelay(t *testing.T) {
	cfg := proxyTestConfig("socks5")
	peer := startProxyTestPeer(t, func(control *net.TCPConn) error {
		if err := requireTestWireBytes(control, []byte{5, 1, 0}); err != nil {
			return err
		}
		if _, err := control.Write([]byte{5, 0}); err != nil {
			return err
		}
		if err := requireTestWireBytes(control, []byte{5, 3, 0, 1, 0, 0, 0, 0, 0, 0}); err != nil {
			return err
		}
		if _, err := control.Write([]byte{5, 0, 0, 1, 8, 8, 8, 8, 0x14, 0xe9}); err != nil {
			return err
		}
		return requirePeerClose(control)
	})
	connect, err := newRegisteredProxyConnector(cfg, cfg.endpoint.Addr().String(), cfg.endpoint.Port(), nil, proxyTestDial(peer, cfg.endpoint))
	if err != nil {
		t.Fatal(err)
	}
	target := proxyTestTarget(proxyTestFirstIP)
	target.Protocol = "udp"
	conn, err := connect(t.Context(), target)
	requireProxyFailure(t, conn, err, proxyHandshakeFailed)
	peer.check(t)
}

func TestHTTPDatagramsDiscardOversizeWithoutReturningPrefix(t *testing.T) {
	encode := func(payload []byte) []byte {
		// RFC 9000's four-byte integer form encodes large capsule lengths.
		capsule := binary.BigEndian.AppendUint32([]byte{0}, uint32(len(payload)+1)|0x80000000)
		return append(append(capsule, 0), payload...)
	}
	boundary := bytes.Repeat([]byte{0x11}, 65485)
	for _, size := range []int{65486, 65507} {
		t.Run(fmt.Sprint(size), func(t *testing.T) {
			oversize := bytes.Repeat([]byte{0xfa}, size)
			peer := &httpDatagramConn{reader: bytes.NewReader(append(encode(oversize), encode(boundary)...))}
			read := make([]byte, len(boundary))
			if n, err := peer.Read(read); err != nil || n != len(boundary) || !bytes.Equal(read, boundary) {
				t.Fatalf("boundary read got %d bytes, error %v", n, err)
			}
			if n, err := peer.Write(oversize); n != 0 || err != io.ErrShortBuffer {
				t.Fatalf("oversized datagram write got %d bytes, error %v", n, err)
			}
		})
	}
}

func requireTestWireBytes(reader io.Reader, want []byte) error {
	got := make([]byte, len(want))
	if _, err := io.ReadFull(reader, got); err != nil || !bytes.Equal(got, want) {
		return fmt.Errorf("wire bytes %x, %v, want %x", got, err, want)
	}
	return nil
}

func requireDatagram(t *testing.T, conn net.Conn, want string) {
	t.Helper()
	var payload [16]byte
	n, err := conn.Read(payload[:])
	if err != nil || string(payload[:n]) != want {
		t.Fatalf("datagram %q, %v, want %q", payload[:n], err, want)
	}
}
