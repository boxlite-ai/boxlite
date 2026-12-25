package main

import (
	"context"
	"errors"
	"fmt"
	"net"
	"net/http"
	"os"
	"sync"
	"time"

	"github.com/containers/gvisor-tap-vsock/pkg/transport"
	"github.com/containers/gvisor-tap-vsock/pkg/types"
	log "github.com/sirupsen/logrus"
)

// Only the owner in the protected socket directory may reuse a name.
type boundSocket struct {
	path     string
	file     os.FileInfo
	listener *net.UnixListener
	packet   *net.UnixConn
}

func (s *boundSocket) bind(path string, packet bool) error {
	var err error
	if packet {
		s.packet, err = net.ListenUnixgram("unixgram", &net.UnixAddr{Net: "unixgram", Name: path})
	} else {
		s.listener, err = net.ListenUnix("unix", &net.UnixAddr{Net: "unix", Name: path})
		if err == nil {
			s.listener.SetUnlinkOnClose(false)
		}
	}
	if err != nil {
		return err
	}
	s.path = path
	s.file, err = os.Lstat(path)
	if err != nil {
		return errors.Join(err, s.stop())
	}
	return nil
}

func (s *boundSocket) stop() error {
	var err error
	if s.listener != nil {
		err = s.listener.Close()
	}
	if s.packet != nil {
		err = s.packet.Close()
	}
	if errors.Is(err, net.ErrClosed) {
		return nil
	}
	return err
}

func (s *boundSocket) unlink() error {
	if s.file == nil {
		return nil
	}
	f, err := os.Lstat(s.path)
	if errors.Is(err, os.ErrNotExist) {
		return nil
	}
	if err != nil {
		return err
	}
	if f.Mode()&os.ModeSocket == 0 || !os.SameFile(s.file, f) {
		return fmt.Errorf("socket path replaced: %s", s.path)
	}
	return os.Remove(s.path)
}

type GvproxyInstance struct {
	id            int64
	data, control boundSocket
	vn            *virtualNetwork
	server        *http.Server
	workers       sync.WaitGroup
	once          sync.Once
	done          chan struct{}
	err           error
	timedOut      bool // protected by instancesMu
}

// Serialize admission with cancellation. An admitted handler can start child
// tasks until it returns. No Add can race a Wait on an empty group.
type networkTasks struct {
	ctx     context.Context
	cancel  context.CancelFunc
	mu      sync.Mutex
	workers sync.WaitGroup
}

func newNetworkTasks(parent context.Context) networkTasks {
	ctx, cancel := context.WithCancel(parent)
	return networkTasks{ctx: ctx, cancel: cancel}
}

func (t *networkTasks) enter() bool {
	t.mu.Lock()
	defer t.mu.Unlock()
	if t.ctx.Err() != nil {
		return false
	}
	t.workers.Add(1)
	return true
}

func (t *networkTasks) stop() {
	t.mu.Lock()
	defer t.mu.Unlock()
	t.cancel()
}

func (t *networkTasks) handler(h http.Handler) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if !t.enter() {
			http.Error(w, "closing", http.StatusServiceUnavailable)
			return
		}
		defer t.workers.Done()
		h.ServeHTTP(w, r)
	})
}

type cancellableConn struct {
	net.Conn
	close func() error
}

func (c *cancellableConn) Close() error { return c.close() }

// Interrupt accepted DNS clients and outbound TLS handshakes on cancellation.
func closeOnCancel(ctx context.Context, conn net.Conn) net.Conn {
	closeConn := sync.OnceValue(conn.Close)
	stop := context.AfterFunc(ctx, func() { _ = closeConn() })
	return &cancellableConn{conn, func() error {
		stop()
		return closeConn()
	}}
}

func (n *GvproxyInstance) serveControl(mux http.Handler) {
	n.server = &http.Server{
		BaseContext: func(net.Listener) context.Context { return n.vn.tasks.ctx },
		Handler:     n.vn.tasks.handler(mux),
	}
	n.workers.Go(func() {
		if err := n.server.Serve(n.control.listener); err != nil && n.vn.tasks.ctx.Err() == nil {
			log.WithError(err).Error("gvproxy control server stopped")
		}
	})
}

func (n *GvproxyInstance) serveGuest(limit *RateLimitConfig) {
	ctx := n.vn.tasks.ctx
	var conn net.Conn
	var err error
	prefix := 4
	protocol := types.QemuProtocol
	if n.data.packet != nil {
		prefix = 0
		protocol = types.VfkitProtocol
		conn, err = transport.AcceptVfkit(n.data.packet)
	} else {
		conn, err = n.data.listener.Accept()
		_ = n.data.listener.Close()
	}
	if err == nil {
		conn = wrapConn(conn, prefix, limit)
		stop := context.AfterFunc(ctx, func() { conn.Close() })
		err = n.vn.link.Accept(ctx, conn, protocol)
		stop()
		_ = conn.Close()
		// The switch may call Close under its write lock. Join the pacer here.
		if shaped, ok := conn.(*shapedConn); ok {
			shaped.writer.Wait()
		}
	}
	if err != nil && ctx.Err() == nil {
		log.WithError(err).Debug("gvproxy guest disconnected")
	}
}

func (n *GvproxyInstance) close() error {
	var err error
	if n.server != nil {
		err = n.server.Close()
		if errors.Is(err, net.ErrClosed) {
			err = nil
		}
	}
	err = errors.Join(err, n.control.stop(), n.data.stop())
	n.workers.Wait()
	if n.vn != nil {
		err = errors.Join(err, n.vn.Close())
	}
	return errors.Join(err, n.control.unlink(), n.data.unlink())
}

// Keep only a bounded result for callers that timed out. This ring never
// holds a network, a callback, a path, or an error containing user data.
type closeResult struct {
	id   int64
	code int
}

var recentTimeouts [64]closeResult
var nextTimeout int

func (n *GvproxyInstance) release() {
	n.err = n.close()
	if n.err != nil {
		log.WithError(n.err).Error("gvproxy cleanup failed")
	}
	// The last waiter can leave before cleanup finishes, including in Drop.
	instancesMu.Lock()
	delete(instances, n.id)
	if n.timedOut {
		recentTimeouts[nextTimeout] = closeResult{n.id, n.result()}
		nextTimeout = (nextTimeout + 1) % len(recentTimeouts)
	}
	close(n.done)
	instancesMu.Unlock()
}

func (n *GvproxyInstance) result() int {
	if n.err != nil {
		return -3
	}
	return 0
}

func destroyNetwork(id int64) int {
	return waitForRelease(id, 5*time.Second)
}

func waitForRelease(id int64, timeout time.Duration) int {
	instancesMu.RLock()
	n := instances[id]
	if n == nil {
		defer instancesMu.RUnlock()
		for _, r := range recentTimeouts {
			if r.id != 0 && r.id == id {
				return r.code
			}
		}
		return -1
	}
	instancesMu.RUnlock()
	n.once.Do(func() {
		n.vn.tasks.stop()
		go n.release()
	})
	select {
	case <-n.done:
		return n.result()
	case <-time.After(timeout):
		instancesMu.Lock()
		defer instancesMu.Unlock()
		if instances[n.id] == nil {
			return n.result()
		}
		n.timedOut = true
		return -2
	}
}
