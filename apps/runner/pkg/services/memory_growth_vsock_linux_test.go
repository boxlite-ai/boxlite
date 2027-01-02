//go:build linux

// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0-only

package services

import (
	"context"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"testing"
	"time"

	sdkboxlite "github.com/boxlite-ai/boxlite/sdks/go"
)

type startingMemoryRuntime struct {
	memoryGrowthRuntimeStub
	lookups int
}

func (r *startingMemoryRuntime) ListInfo(context.Context) ([]sdkboxlite.BoxInfo, error) {
	r.lookups++
	box := r.info
	if r.lookups == 1 {
		box.PID, box.Running = 0, false
	}
	return []sdkboxlite.BoxInfo{box}, nil
}

func TestMemoryGrowthPeerWaitsForRunningBox(t *testing.T) {
	// A separate process gives the socket a real peer PID distinct from Runner.
	const key = "BOXLITE_TEST_RESIZE_PEER_SOCKET"
	if path := os.Getenv(key); path != "" {
		peer, err := net.Dial("unix", path)
		if err != nil {
			t.Fatal(err)
		}
		defer peer.Close()
		_, _ = peer.Read(make([]byte, 1))
		return
	}
	path := filepath.Join(t.TempDir(), "peer.sock")
	listener, err := net.ListenUnix("unix", &net.UnixAddr{Net: "unix", Name: path})
	if err != nil {
		t.Fatal(err)
	}
	defer listener.Close()
	if err := listener.SetDeadline(time.Now().Add(5 * time.Second)); err != nil {
		t.Fatal(err)
	}
	child := exec.CommandContext(t.Context(), os.Args[0], "-test.run=^TestMemoryGrowthPeerWaitsForRunningBox$")
	child.Env = append(os.Environ(), key+"="+path)
	if err := child.Start(); err != nil {
		t.Fatal(err)
	}
	defer func() { _ = child.Process.Kill(); _ = child.Wait() }()
	conn, err := listener.AcceptUnix()
	if err != nil {
		t.Fatal(err)
	}
	defer conn.Close()
	runtime := &startingMemoryRuntime{}
	runtime.info = sdkboxlite.BoxInfo{ID: "native-id", Name: "starting-box", PID: child.Process.Pid, Running: true}
	got, err := memoryGrowthPeer(t.Context(), conn, runtime)
	if err != nil || got.Name != runtime.info.Name || got.ID != runtime.info.ID || got.PID != child.Process.Pid || runtime.lookups != 2 {
		t.Fatalf("route after start = %+v, %v (%d snapshots)", got, err, runtime.lookups)
	}
}
