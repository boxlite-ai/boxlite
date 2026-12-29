package main

import (
	"bufio"
	"fmt"
	"io"
	"net"
	"net/http"
	"runtime"
	"strings"
	"testing"
	"time"
	"weak"
)

func liveControl(t *testing.T) (int64, net.Conn) {
	t.Helper()
	cfg := managedSocketConfig(t)
	id, err := startGvproxy(cfg, nil)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { destroyGvproxy(id) })
	c, err := net.DialTimeout("unix", cfg.ControlSocketPath, 2*time.Second)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { c.Close() })
	forwardRequest(t, c, "GET", "all", "")
	return id, c
}

func forwardRequest(t *testing.T, conn net.Conn, method, endpoint, body string) string {
	t.Helper()
	req, err := http.NewRequest(method, "http://localhost/services/forwarder/"+endpoint, strings.NewReader(body))
	if err != nil {
		t.Fatal(err)
	}
	if err := conn.SetDeadline(time.Now().Add(3 * time.Second)); err != nil {
		t.Fatal(err)
	}
	if err := req.Write(conn); err != nil {
		t.Fatal(err)
	}
	resp, err := http.ReadResponse(bufio.NewReader(conn), req)
	if err != nil {
		t.Fatal(err)
	}
	defer resp.Body.Close()
	data, err := io.ReadAll(resp.Body)
	if err != nil || resp.StatusCode != http.StatusOK {
		t.Fatalf("%s: status %d, %s, %v", endpoint, resp.StatusCode, data, err)
	}
	return string(data)
}

func TestGvproxyShutdownClosesUDPForward(t *testing.T) {
	id, conn := liveControl(t)
	reservation, err := net.ListenPacket("udp4", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	local := reservation.LocalAddr().String()
	reservation.Close()
	forwardRequest(t, conn, "POST", "expose", fmt.Sprintf(`{"protocol":"udp","local":%q,"remote":"192.168.127.2:80"}`, local))
	if !strings.Contains(forwardRequest(t, conn, "GET", "all", ""), local) {
		t.Fatal("port was never exposed")
	}
	if !destroyGvproxy(id) {
		t.Fatal("destroy failed")
	}
	rebound, err := net.ListenPacket("udp4", local)
	if err != nil {
		t.Fatalf("released UDP port still bound: %v", err)
	}
	rebound.Close()
}

func TestGvproxyShutdownReclaimsStack(t *testing.T) {
	id, err := startGvproxy(managedSocketConfig(t), &managedNetworkStartup{})
	if err != nil {
		t.Fatal(err)
	}
	instancesMu.RLock()
	networkStack, err := stackOf(instances[id].vn)
	instancesMu.RUnlock()
	if err != nil {
		t.Fatal(err)
	}
	ref := weak.Make(networkStack)
	if !destroyGvproxy(id) {
		t.Fatal("destroy failed")
	}
	// A self-resetting filter timer can retain the stack even with all
	// endpoints closed and no goroutines running.
	deadline := time.Now().Add(3 * time.Second)
	for {
		runtime.GC()
		if ref.Value() == nil {
			return
		}
		if time.Now().After(deadline) {
			t.Fatal("released network stack is still reachable")
		}
		time.Sleep(20 * time.Millisecond)
	}
}
