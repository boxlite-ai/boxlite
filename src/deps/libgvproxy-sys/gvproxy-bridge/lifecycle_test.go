package main

import (
	"bytes"
	"context"
	"errors"
	"net"
	"os"
	"runtime"
	"runtime/pprof"
	"syscall"
	"testing"
	"time"
)

// Descendants inherit the label, so unrelated tests and the test runner do
// not count towards this instance's workers.
func TestGvproxyShutdownJoinsWorkers(t *testing.T) {
	for _, managed := range []bool{false, true} {
		name := "ordinary"
		var startup *managedNetworkStartup
		if managed {
			name, startup = "managed", &managedNetworkStartup{}
		}
		t.Run(name, func(t *testing.T) {
			cfg := managedSocketConfig(t)
			pprof.Do(context.Background(), pprof.Labels("network", cfg.SocketPath), func(context.Context) {
				id, err := startGvproxy(cfg, startup)
				if err != nil {
					t.Fatal(err)
				}
				if !destroyGvproxy(id) {
					t.Fatal("failed to destroy live network")
				}
			})
			var dump bytes.Buffer
			deadline := time.Now().Add(time.Second)
			for {
				dump.Reset()
				if err := pprof.Lookup("goroutine").WriteTo(&dump, 1); err != nil {
					t.Fatal(err)
				}
				if !bytes.Contains(dump.Bytes(), []byte(cfg.SocketPath)) {
					break
				}
				if time.Now().After(deadline) {
					for _, group := range bytes.Split(dump.Bytes(), []byte("\n\n")) {
						if bytes.Contains(group, []byte(cfg.SocketPath)) {
							t.Errorf("network worker survived shutdown:\n%s", group)
						}
					}
					return
				}
				time.Sleep(10 * time.Millisecond)
			}
		})
	}
}

func TestGvproxyShutdownPreservesReplacement(t *testing.T) {
	cfg := managedSocketConfig(t)
	id, err := startGvproxy(cfg, &managedNetworkStartup{})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { destroyGvproxy(id) })
	for _, path := range []string{cfg.SocketPath, cfg.ControlSocketPath} {
		if err := os.Remove(path); err != nil {
			t.Fatal(err)
		}
		l, err := net.Listen("unix", path)
		if err != nil {
			t.Fatal(err)
		}
		t.Cleanup(func() { l.Close() })
	}
	destroyGvproxy(id)
	for _, path := range []string{cfg.SocketPath, cfg.ControlSocketPath} {
		c, err := net.DialTimeout("unix", path, time.Second)
		if err != nil {
			t.Errorf("cleanup removed a replacement socket: %v", err)
			continue
		}
		c.Close()
	}
}

func TestGvproxyShutdownAfterGuestLeavesPreservesReboundListener(t *testing.T) {
	if runtime.GOOS != "linux" {
		t.Skip("Linux guest stream")
	}
	cfg := managedSocketConfig(t)
	id, err := startGvproxy(cfg, &managedNetworkStartup{})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { destroyGvproxy(id) })
	peer, err := net.Dial("unix", cfg.SocketPath)
	if err != nil {
		t.Fatal(err)
	}
	peer.Close()
	// The accepted peer and listening socket can both disappear long
	// before the owner receives an explicit stop.
	deadline := time.Now().Add(time.Second)
	for {
		probe, err := net.Dial("unixgram", cfg.SocketPath)
		if err == nil {
			probe.Close()
		}
		if errors.Is(err, syscall.ECONNREFUSED) || errors.Is(err, os.ErrNotExist) {
			break
		}
		if time.Now().After(deadline) {
			t.Fatalf("guest listener did not close: %v", err)
		}
		time.Sleep(time.Millisecond)
	}
	if err := os.Remove(cfg.SocketPath); err != nil && !os.IsNotExist(err) {
		t.Fatal(err)
	}
	replacement, err := net.Listen("unix", cfg.SocketPath)
	if err != nil {
		t.Fatal(err)
	}
	defer replacement.Close()
	if destroyGvproxy(id) {
		t.Error("destroy did not report loss of the guest socket")
	}
	client, err := net.DialTimeout("unix", cfg.SocketPath, time.Second)
	if err != nil {
		t.Fatalf("destroy removed the rebound listener: %v", err)
	}
	client.Close()
}

func TestGvproxyShutdownRejectsOccupiedNames(t *testing.T) {
	for _, control := range []bool{false, true} {
		cfg := managedSocketConfig(t)
		path := cfg.SocketPath
		if control {
			path = cfg.ControlSocketPath
		}
		l, err := net.Listen("unix", path)
		if err != nil {
			t.Fatal(err)
		}
		t.Cleanup(func() { l.Close() })
		if id, err := startGvproxy(cfg, nil); err == nil {
			destroyGvproxy(id)
			t.Errorf("startup replaced an occupied socket: %s", path)
		}
		if _, err := os.Lstat(path); err != nil {
			t.Errorf("lost the existing listener: %v", err)
		}
	}
}
