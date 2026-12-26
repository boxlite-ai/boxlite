package main

import (
	"context"
	"encoding/json"
	"errors"
	"io"
	"net"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"github.com/containers/gvisor-tap-vsock/pkg/types"
	"gvisor.dev/gvisor/pkg/tcpip"
	"gvisor.dev/gvisor/pkg/tcpip/adapters/gonet"
	"gvisor.dev/gvisor/pkg/tcpip/network/ipv4"
	"gvisor.dev/gvisor/pkg/tcpip/stack"
)

func TestPortUnexposeClosesConnectedStream(t *testing.T) {
	addr := tcpip.AddrFrom4([4]byte{192, 168, 127, 2})
	s := guestLoopback(t, addr)
	guest, err := gonet.ListenTCP(s, tcpip.FullAddress{NIC: 1, Addr: addr, Port: 8080}, ipv4.ProtocolNumber)
	if err != nil {
		t.Fatal(err)
	}
	defer guest.Close()

	host := releaseConfig(t).SocketPath
	ports := newPortForwarder(s)
	if err := ports.Expose(types.UNIX, host, "tcp://192.168.127.2:8080"); err != nil {
		t.Fatal(err)
	}
	client, err := net.DialTimeout("unix", host, time.Second)
	if err != nil {
		t.Fatal(err)
	}
	defer client.Close()
	_ = client.SetDeadline(time.Now().Add(2 * time.Second))
	go func() {
		if c, err := guest.Accept(); err == nil {
			defer c.Close()
			_, _ = c.Write([]byte("x"))
			_, _ = io.Copy(io.Discard, c)
		}
	}()
	if _, err := io.ReadFull(client, make([]byte, 1)); err != nil {
		t.Fatalf("guest response: %v", err)
	}
	if err := ports.Unexpose(types.UNIX, host); err != nil {
		t.Fatal(err)
	}
	if _, err := client.Read(make([]byte, 1)); !errors.Is(err, io.EOF) {
		t.Fatalf("client still connected after unexpose: %v", err)
	}
}

func TestPortExposePreservesExistingSocket(t *testing.T) {
	host := releaseConfig(t).SocketPath
	other, err := net.Listen("unix", host)
	if err != nil {
		t.Fatal(err)
	}
	defer other.Close()
	ports := newPortForwarder(nil)
	if err := ports.Expose(types.UNIX, host, "tcp://192.168.127.2:8080"); err == nil {
		_ = ports.Unexpose(types.UNIX, host)
		t.Fatal("replaced another listener's socket")
	}
	c, err := net.DialTimeout("unix", host, time.Second)
	if err != nil {
		t.Fatal(err)
	}
	c.Close()
}

func TestPortForwardUDPJoinsPeers(t *testing.T) {
	front, err := net.ListenPacket("udp4", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	ctx, cancel := context.WithCancel(t.Context())
	defer cancel()
	peers := make(chan net.Conn, 2)
	done := make(chan error, 1)
	go func() {
		done <- proxyUDP(ctx, front, false, func() (net.Conn, error) {
			a, b := net.Pipe()
			peers <- b
			return a, nil
		})
	}()

	var backends []net.Conn
	for i := range 2 {
		client, err := net.Dial("udp4", front.LocalAddr().String())
		if err != nil {
			t.Fatal(err)
		}
		defer client.Close()
		if _, err := client.Write([]byte{byte(i)}); err != nil {
			t.Fatal(err)
		}
		select {
		case peer := <-peers:
			defer peer.Close()
			_ = peer.SetDeadline(time.Now().Add(2 * time.Second))
			buf := make([]byte, 1)
			if _, err := peer.Read(buf); err != nil || buf[0] != byte(i) {
				t.Fatalf("peer %d received %v, %v", i, buf, err)
			}
			backends = append(backends, peer)
		case <-time.After(2 * time.Second):
			t.Fatal("missing UDP peer")
		}
	}
	cancel()
	select {
	case err := <-done:
		if err != nil {
			t.Fatal(err)
		}
	case <-time.After(2 * time.Second):
		t.Fatal("UDP cancellation did not finish")
	}
	for _, peer := range backends {
		if _, err := peer.Read(make([]byte, 1)); !errors.Is(err, io.EOF) {
			t.Fatalf("peer not closed after cancellation: %v", err)
		}
	}
}

func TestPortForwardControl(t *testing.T) {
	s := stack.New(stack.Options{})
	defer s.Destroy()
	ports := newPortForwarder(s)
	defer ports.Close()
	mux := ports.Mux()
	request := func(endpoint, body string, want int) string {
		t.Helper()
		method := http.MethodPost
		if body == "" {
			method = http.MethodGet
		}
		req := httptest.NewRequest(method, endpoint, strings.NewReader(body))
		req.RemoteAddr = "192.168.127.2:42000"
		w := httptest.NewRecorder()
		mux.ServeHTTP(w, req)
		if w.Code != want {
			t.Fatalf("%s returned %d, %s", endpoint, w.Code, w.Body.String())
		}
		return strings.TrimSpace(w.Body.String())
	}
	const tcpRule = `{"local":"127.0.0.1:0","remote":":80"}`
	const udpRule = `{"local":"127.0.0.1:0","remote":":53","protocol":"udp"}`
	request("/expose", udpRule, 200)
	request("/expose", tcpRule, 200)
	if body := request("/expose", tcpRule, 500); body != "proxy already running" {
		t.Fatalf("unexpected bind conflict: %s", body)
	}
	list := request("/all", "", 200)
	var rules []types.ExposeRequest
	if err := json.Unmarshal([]byte(list), &rules); err != nil || len(rules) != 2 ||
		rules[0].Protocol != types.TCP || rules[0].Remote != "192.168.127.2:80" || rules[1].Protocol != types.UDP {
		t.Fatalf("unexpected port list: %s", list)
	}
	request("/unexpose", `{"local":"127.0.0.1:0"}`, 200)
	if err := ports.Close(); err != nil {
		t.Fatal(err)
	}
	request("/expose", tcpRule, 500)
	if body := request("/all", "", 200); body != "[]" {
		t.Fatalf("ports after close: %s", body)
	}
}
