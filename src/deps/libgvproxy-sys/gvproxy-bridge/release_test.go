package main

import (
	"bufio"
	"context"
	"errors"
	"fmt"
	"io"
	"net"
	"net/http"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"testing"
	"time"
	"weak"
)

func releaseConfig(t *testing.T) GvproxyConfig {
	t.Helper()
	dir, err := os.MkdirTemp("/tmp", "gvproxy-")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.RemoveAll(dir) })
	cfg := testGvproxyConfig()
	cfg.SocketPath = filepath.Join(dir, "data.sock")
	cfg.ControlSocketPath = filepath.Join(dir, "control.sock")
	return cfg
}

func TestBadCARollsBackDataSocket(t *testing.T) {
	cfg := releaseConfig(t)
	cfg.CACertPEM, cfg.CAKeyPEM = "invalid certificate", "invalid key"
	if _, err := createNetwork(t.Context(), cfg); err == nil || !strings.Contains(err.Error(), "CA") {
		t.Fatalf("expected CA failure, got %v", err)
	}
	if _, err := os.Lstat(cfg.SocketPath); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("data path left behind after failed start: %v", err)
	}
}

func TestCreatePreservesOccupiedSockets(t *testing.T) {
	for _, target := range []string{"data", "control"} {
		t.Run(target, func(t *testing.T) {
			cfg := releaseConfig(t)
			name := cfg.SocketPath
			if target == "control" {
				name = cfg.ControlSocketPath
			}
			owner, err := net.Listen("unix", name)
			if err != nil {
				t.Fatal(err)
			}
			defer owner.Close()
			before, err := os.Lstat(name)
			if err != nil {
				t.Fatal(err)
			}
			id, err := createNetwork(t.Context(), cfg)
			if err == nil {
				defer destroyNetwork(id)
				t.Fatal("replaced a live socket")
			}
			if after, err := os.Lstat(name); err != nil || !os.SameFile(before, after) {
				t.Fatalf("existing socket changed: %v", err)
			}
			if target == "control" {
				if _, err := os.Lstat(cfg.SocketPath); !errors.Is(err, os.ErrNotExist) {
					t.Fatalf("failed to roll back data path: %v", err)
				}
			}
		})
	}
}

func liveControl(t *testing.T) (int64, net.Conn) {
	t.Helper()
	cfg := releaseConfig(t)
	id, err := createNetwork(context.Background(), cfg)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { destroyNetwork(id) })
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

func TestReleaseDisconnectsOnlyOwnClients(t *testing.T) {
	_, a := liveControl(t)
	bid, b := liveControl(t)
	if code := destroyNetwork(bid); code != 0 {
		t.Fatalf("destroy: %d", code)
	}
	forwardRequest(t, a, "GET", "all", "")
	b.SetReadDeadline(time.Now().Add(time.Second))
	if _, err := b.Read(make([]byte, 1)); err == nil || errors.Is(err, os.ErrDeadlineExceeded) {
		t.Fatalf("released control session still open: %v", err)
	}
}

func TestReleaseClosesUDPForward(t *testing.T) {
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
	if code := destroyNetwork(id); code != 0 {
		t.Fatalf("destroy: %d", code)
	}
	rebound, err := net.ListenPacket("udp4", local)
	if err != nil {
		t.Fatalf("released UDP port still bound: %v", err)
	}
	rebound.Close()
}

func TestReleaseReclaimsStack(t *testing.T) {
	id, err := createNetwork(t.Context(), releaseConfig(t))
	if err != nil {
		t.Fatal(err)
	}
	instancesMu.RLock()
	ref := weak.Make(instances[id].vn.stack)
	instancesMu.RUnlock()
	if code := destroyNetwork(id); code != 0 {
		t.Fatalf("destroy: %d", code)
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

func TestCreatePreservesSocketAtCapturePath(t *testing.T) {
	cfg := releaseConfig(t)
	path := filepath.Join(filepath.Dir(cfg.SocketPath), "other.sock")
	listener, err := net.Listen("unix", path)
	if err != nil {
		t.Fatal(err)
	}
	defer listener.Close()
	cfg.CaptureFile = &path
	if id, err := createNetwork(t.Context(), cfg); err == nil {
		defer destroyNetwork(id)
		t.Fatal("replaced a live socket with a capture file")
	}
	if peer, err := net.DialTimeout("unix", path, time.Second); err != nil {
		t.Fatal(err)
	} else {
		peer.Close()
	}
}

func TestReleaseInterruptsHalfOpenTCP(t *testing.T) {
	if runtime.GOOS != "linux" {
		t.Skip("QEMU stream transport")
	}
	cfg := releaseConfig(t)
	id, err := createNetwork(t.Context(), cfg)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { destroyNetwork(id) })
	conn, err := net.DialTimeout("unix", cfg.SocketPath, time.Second)
	if err != nil {
		t.Fatal(err)
	}
	defer conn.Close()
	tap := &guestTap{conn: conn, frames: make(chan []byte, 8)}
	go tap.readLoop()
	listener, port := listenTCP(t)
	tap.send(t, tcpSynFrame(t, cfg.HostIP, port))
	if err := listener.(*net.TCPListener).SetDeadline(time.Now().Add(3 * time.Second)); err != nil {
		t.Fatal(err)
	}
	peer, err := listener.Accept()
	if err != nil {
		t.Fatal(err)
	}
	defer peer.Close()
	// Leave the SYN unanswered. The forwarder already owns a host connection.
	if code := destroyNetwork(id); code != 0 {
		t.Fatalf("destroy with a pending handshake: %d", code)
	}
	peer.SetReadDeadline(time.Now().Add(time.Second))
	if _, err := peer.Read(make([]byte, 1)); err == nil || errors.Is(err, os.ErrDeadlineExceeded) {
		t.Fatalf("upstream still connected after release: %v", err)
	}
}
