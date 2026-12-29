package main

import (
	"context"
	"errors"
	"fmt"
	"net"
	"net/http"
	"os"
	"sync"
)

// The instance owns a pathname only while it refers to the socket it bound.
// The default UnixListener.Close would also unlink a replacement listener.
type socketName struct {
	path string
	file os.FileInfo
	pin  *os.File
}

func boundName(path string) (*socketName, error) {
	file, err := os.Lstat(path)
	if err != nil {
		return nil, err
	}
	if file.Mode()&os.ModeSocket == 0 {
		return nil, fmt.Errorf("expected a socket at %s", path)
	}
	name := &socketName{path: path, file: file}
	pin, err := pinSocket(path)
	if err != nil {
		// The listener still holds the inode. Roll back this acquisition
		// before the caller closes the listener and the inode can be reused.
		return nil, errors.Join(err, name.unlink())
	}
	name.pin = pin
	if pin != nil {
		pinned, err := pin.Stat()
		if err != nil || !os.SameFile(file, pinned) {
			return nil, errors.Join(fmt.Errorf("socket changed during bind at %s", path), name.unlink())
		}
	}
	return name, nil
}

func bindStream(path string) (*net.UnixListener, *socketName, error) {
	listener, err := net.ListenUnix("unix", &net.UnixAddr{Name: path, Net: "unix"})
	if err != nil {
		return nil, nil, err
	}
	listener.SetUnlinkOnClose(false)
	name, err := boundName(path)
	if err != nil {
		listener.Close()
		return nil, nil, err
	}
	return listener, name, nil
}

func (s *socketName) unlink() error {
	if s == nil {
		return nil
	}
	if s.pin != nil {
		defer s.pin.Close()
	}
	file, err := os.Lstat(s.path)
	if errors.Is(err, os.ErrNotExist) {
		return nil
	}
	if err != nil {
		return err
	}
	if !os.SameFile(s.file, file) {
		return fmt.Errorf("socket replaced at %s", s.path)
	}
	return os.Remove(s.path)
}

// A callback may arrive from a connection accepted just before cancellation.
// Seal admission before waiting, without holding the global instance lock.
type networkWork struct {
	ctx     context.Context
	mu      sync.Mutex
	closed  bool
	workers sync.WaitGroup
}

func (w *networkWork) enter() bool {
	w.mu.Lock()
	defer w.mu.Unlock()
	if w.closed || w.ctx.Err() != nil {
		return false
	}
	w.workers.Add(1)
	return true
}

func (w *networkWork) stop() {
	w.mu.Lock()
	w.closed = true
	w.mu.Unlock()
}

func (w *networkWork) handler(next http.Handler) http.Handler {
	return http.HandlerFunc(func(rw http.ResponseWriter, r *http.Request) {
		if !w.enter() {
			http.Error(rw, "network closing", http.StatusServiceUnavailable)
			return
		}
		defer w.workers.Done()
		next.ServeHTTP(rw, r)
	})
}
