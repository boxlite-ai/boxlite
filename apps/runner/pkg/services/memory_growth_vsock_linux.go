//go:build linux

// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0-only

package services

import (
	"context"
	"errors"
	"fmt"
	"net"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"syscall"
	"time"

	sdkboxlite "github.com/boxlite-ai/boxlite/sdks/go"
	"golang.org/x/sys/unix"
)

var errVsockUnavailable = errors.New("VSOCK is unavailable")

// The VMM connects the guest's port to the shared Unix socket. Resolve that
// process once per connection so no Guest frame has to select a Box.
func memoryGrowthPeer(ctx context.Context, conn net.Conn, runtime MemoryGrowthRuntime) (sdkboxlite.BoxInfo, error) {
	socket, ok := conn.(*net.UnixConn)
	if !ok {
		return sdkboxlite.BoxInfo{}, errors.New("expected a VMM Unix connection")
	}
	raw, err := socket.SyscallConn()
	if err != nil {
		return sdkboxlite.BoxInfo{}, err
	}
	var peer *unix.Ucred
	var peerErr error
	if err := raw.Control(func(fd uintptr) {
		peer, peerErr = unix.GetsockoptUcred(int(fd), unix.SOL_SOCKET, unix.SO_PEERCRED)
	}); err != nil {
		return sdkboxlite.BoxInfo{}, err
	}
	if peerErr != nil {
		return sdkboxlite.BoxInfo{}, peerErr
	}
	// Guest init can connect before the runtime atomically publishes the
	// VMM PID and Running state. Keep this socket open during that short
	// window. Never accept a name until its running process matches.
	for _, delay := range [...]time.Duration{0, 50 * time.Millisecond, 100 * time.Millisecond, 200 * time.Millisecond} {
		if delay > 0 {
			select {
			case <-ctx.Done():
				return sdkboxlite.BoxInfo{}, ctx.Err()
			case <-time.After(delay):
			}
		}
		box, err := runningMemoryPeer(ctx, runtime, int(peer.Pid))
		if err != nil || box.ID != "" {
			return box, err
		}
	}
	return sdkboxlite.BoxInfo{}, fmt.Errorf("no running Box for VMM process %d", peer.Pid)
}

func runningMemoryPeer(ctx context.Context, runtime MemoryGrowthRuntime, peerPID int) (sdkboxlite.BoxInfo, error) {
	boxes, err := runtime.ListInfo(ctx)
	if err != nil {
		return sdkboxlite.BoxInfo{}, err
	}
	// With a jailer the runtime can record the supervisor instead of the
	// process performing connect(2). Walk only the peer's host ancestry.
	for pid := peerPID; pid > 1 && pid != os.Getpid(); {
		for _, box := range boxes {
			if box.PID == pid && box.Running && box.Name != "" && box.ID != "" {
				return box, nil
			}
		}
		status, err := os.ReadFile(fmt.Sprintf("/proc/%d/status", pid))
		if err != nil {
			return sdkboxlite.BoxInfo{}, err
		}
		_, rest, ok := strings.Cut(string(status), "\nPPid:")
		if !ok {
			break
		}
		parent, _, _ := strings.Cut(rest, "\n")
		pid, err = strconv.Atoi(strings.TrimSpace(parent))
		if err != nil {
			return sdkboxlite.BoxInfo{}, err
		}
	}
	return sdkboxlite.BoxInfo{}, nil
}

func listenMemoryGrowthEndpoint() (net.Listener, error) {
	parent := filepath.Join("/tmp", fmt.Sprintf("bl-%d", os.Getuid()))
	if err := ensureMemoryGrowthSocketDir(parent); err != nil {
		return nil, err
	}
	socketPath := filepath.Join(parent, "memory-growth.sock")
	if info, err := os.Lstat(socketPath); err == nil {
		if info.Mode()&os.ModeSocket == 0 {
			return nil, fmt.Errorf("memory growth endpoint exists and is not a socket: %s", socketPath)
		}
		conn, dialErr := net.DialTimeout("unix", socketPath, 100*time.Millisecond)
		if dialErr == nil {
			_ = conn.Close()
			return nil, fmt.Errorf("memory growth endpoint is already active: %s", socketPath)
		}
		if !errors.Is(dialErr, syscall.ECONNREFUSED) && !errors.Is(dialErr, os.ErrNotExist) {
			return nil, fmt.Errorf("check stale memory growth endpoint %s: %w", socketPath, dialErr)
		}
		if err := os.Remove(socketPath); err != nil && !errors.Is(err, os.ErrNotExist) {
			return nil, fmt.Errorf("remove stale memory growth endpoint %s: %w", socketPath, err)
		}
	} else if !errors.Is(err, os.ErrNotExist) {
		return nil, fmt.Errorf("inspect memory growth endpoint %s: %w", socketPath, err)
	}
	listener, err := net.Listen("unix", socketPath)
	if err != nil {
		return nil, fmt.Errorf("listen on memory growth endpoint %s: %w", socketPath, err)
	}
	if unixListener, ok := listener.(*net.UnixListener); ok {
		unixListener.SetUnlinkOnClose(true)
	}
	return listener, nil
}

func ensureMemoryGrowthSocketDir(path string) error {
	if err := os.Mkdir(path, 0o700); err != nil && !errors.Is(err, os.ErrExist) {
		return fmt.Errorf("create memory growth socket directory %s: %w", path, err)
	}
	info, err := os.Lstat(path)
	if err != nil {
		return fmt.Errorf("inspect memory growth socket directory %s: %w", path, err)
	}
	if !info.IsDir() || info.Mode()&os.ModeSymlink != 0 {
		return fmt.Errorf("memory growth socket path is not a real directory: %s", path)
	}
	stat, ok := info.Sys().(*syscall.Stat_t)
	if !ok || stat.Uid != uint32(os.Getuid()) {
		return fmt.Errorf("memory growth socket directory is not owned by uid %d: %s", os.Getuid(), path)
	}
	if info.Mode().Perm() != 0o700 {
		if err := os.Chmod(path, 0o700); err != nil {
			return fmt.Errorf("secure memory growth socket directory %s: %w", path, err)
		}
	}
	return nil
}
