package main

import (
	"context"
	"encoding/json"
	"errors"
	"io"
	"log"
	"net"
	"net/http"
	"net/netip"
	"os"
	"path/filepath"
	"sync"
	"syscall"
	"time"

	"golang.org/x/sys/unix"
)

const (
	managerVersion = 1
	requestLimit   = 1 << 20
)

func main() {
	if len(os.Args) != 2 {
		log.Fatal("usage: boxlite-gvproxy <root>")
	}
	manager, err := openSharedManager(os.Args[1])
	if err != nil {
		log.Fatal(err)
	}
	if err := manager.serve(); err != nil {
		log.Fatal(err)
	}
}

type sharedRequest struct {
	Version int            `json:"version"`
	Op      string         `json:"op"`
	ID      string         `json:"id,omitempty"`
	Handle  string         `json:"handle,omitempty"`
	Config  *GvproxyConfig `json:"config,omitempty"`
}

type sharedResponse struct {
	Version int    `json:"version"`
	State   string `json:"state"`
	Handle  string `json:"handle,omitempty"`
	Error   string `json:"error,omitempty"`
	Device  uint64 `json:"device"`
	Inode   uint64 `json:"inode"`
}

type sharedManager struct {
	root     string
	home     *syscall.Stat_t
	listener *net.UnixListener
	socket   *socketName
	startup  time.Duration
	managing chan struct{}

	mu       sync.Mutex
	slots    map[string]*sharedSlot
	stopping bool
}

func privateDirectory(path string) os.FileInfo {
	info, err := os.Lstat(path)
	if err != nil || !info.IsDir() || info.Mode().Perm() != 0700 {
		return nil
	}
	stat := info.Sys().(*syscall.Stat_t)
	if stat.Uid != uint32(os.Geteuid()) {
		return nil
	}
	return info
}

func openSharedManager(root string) (*sharedManager, error) {
	home := privateDirectory(root)
	if !filepath.IsAbs(root) || home == nil {
		return nil, errors.New("gvproxy requires a private directory owned by the current user")
	}
	listener, socket, err := bindStream(filepath.Join(root, "manager.sock"))
	if err != nil {
		return nil, err
	}
	return &sharedManager{
		root: root, home: home.Sys().(*syscall.Stat_t), listener: listener, socket: socket,
		slots: make(map[string]*sharedSlot), startup: time.Minute, managing: make(chan struct{}, 32),
	}, nil
}

func (m *sharedManager) serve() error {
	// Reap a manager whose launcher disappeared before reserving anything.
	idle := time.AfterFunc(5*time.Second, func() {
		m.mu.Lock()
		defer m.mu.Unlock()
		m.stopIfIdle()
	})
	defer idle.Stop()

	server := &http.Server{
		Handler:     m,
		ReadTimeout: 5 * time.Second,
		IdleTimeout: 5 * time.Second,
		ConnContext: func(ctx context.Context, conn net.Conn) context.Context {
			return context.WithValue(ctx, managerConnKey{}, conn)
		},
	}
	err := server.Serve(ownedListener{m.listener})
	if !errors.Is(err, net.ErrClosed) {
		return err
	}
	// Flush the last release reply. A client stalled mid-header or body
	// must not keep the idle manager alive.
	ctx, cancel := context.WithTimeout(context.Background(), time.Second)
	defer cancel()
	if err := server.Shutdown(ctx); err != nil {
		_ = server.Close()
	}
	return m.socket.unlink()
}

type managerConnKey struct{}

type ownedListener struct{ *net.UnixListener }

func (l ownedListener) Accept() (net.Conn, error) {
	for {
		conn, err := l.AcceptUnix()
		if err != nil {
			// Descriptor pressure must not take down existing guests.
			if errors.Is(err, unix.EMFILE) || errors.Is(err, unix.ENFILE) {
				time.Sleep(100 * time.Millisecond)
				continue
			}
			return nil, err
		}
		if peerOwnedBy(conn, uint32(os.Geteuid())) {
			return conn, nil
		}
		_ = conn.Close()
	}
}

// Hold mu across the last removal and admission cutoff. Requests already
// accepted may finish their replies before the management name disappears.
func (m *sharedManager) stopIfIdle() {
	if len(m.slots) == 0 && !m.stopping {
		m.stopping = true
		_ = m.listener.Close()
	}
}

func peerOwnedBy(conn *net.UnixConn, uid uint32) bool {
	raw, err := conn.SyscallConn()
	if err != nil {
		return false
	}
	var allowed bool
	err = raw.Control(func(fd uintptr) {
		peer, err := unix.GetsockoptUcred(int(fd), unix.SOL_SOCKET, unix.SO_PEERCRED)
		allowed = err == nil && peer.Uid == uid
	})
	return err == nil && allowed
}

func (m *sharedManager) ServeHTTP(w http.ResponseWriter, r *http.Request) {
	if r.ProtoMajor != 1 || r.ProtoMinor != 1 {
		http.Error(w, "HTTP/1.1 required", http.StatusHTTPVersionNotSupported)
		return
	}
	if r.URL.Path == "/manage" {
		m.manage(w, r)
		return
	}
	link := m.activeLink(r.Header)
	if link == nil {
		http.Error(w, "stale network handle", http.StatusConflict)
		return
	}

	// Cancellation interrupts guest dials and raw tunnels. Closing the
	// stream also interrupts a stalled HTTP body. Join a racing close before
	// net/http can reuse this connection for a different Box.
	conn := r.Context().Value(managerConnKey{}).(net.Conn)
	ctx, cancel := context.WithCancel(r.Context())
	defer cancel()
	closed := make(chan struct{})
	stop := context.AfterFunc(link.ctx, func() {
		cancel()
		_ = conn.Close()
		close(closed)
	})
	defer func() {
		if !stop() {
			<-closed
		}
	}()
	link.services.ServeHTTP(w, r.WithContext(ctx))
}

func (m *sharedManager) activeLink(headers http.Header) *sharedLink {
	ids, handles := headers.Values("X-BoxLite-Id"), headers.Values("X-BoxLite-Handle")
	if len(ids) != 1 || len(handles) != 1 {
		return nil
	}
	m.mu.Lock()
	defer m.mu.Unlock()
	s := m.slots[ids[0]]
	if s == nil || s.state != "active" || s.handle != handles[0] {
		return nil
	}
	return &s.link
}

func (m *sharedManager) manage(w http.ResponseWriter, r *http.Request) {
	if r.Method != http.MethodPost {
		http.Error(w, "post only", http.StatusMethodNotAllowed)
		return
	}
	// Only management requests count toward the limit. Tunnels can
	// outlive many requests, including the release that closes them.
	select {
	case m.managing <- struct{}{}:
		defer func() { <-m.managing }()
	default:
		http.Error(w, "manager busy", http.StatusServiceUnavailable)
		return
	}
	if err := http.NewResponseController(w).SetWriteDeadline(time.Now().Add(5 * time.Second)); err != nil {
		return
	}
	reply := sharedResponse{State: "busy", Error: "invalid management request"}
	if r.ContentLength > 0 && r.ContentLength <= requestLimit {
		if req, ok := decodeSharedRequest(r.Body); ok {
			reply = m.dispatch(req)
		}
	}
	reply.Version = managerVersion
	reply.Device, reply.Inode = m.home.Dev, m.home.Ino
	// Lost acknowledgements are recovered via query. A client disconnect
	// never cancels a reservation or an active guest.
	w.Header().Set("Content-Type", "application/json")
	_ = json.NewEncoder(w).Encode(reply)
}

// Read exact, unique envelope keys. encoding/json otherwise folds case
// and accepts a second operation or handle in the same request.
func decodeSharedRequest(body io.Reader) (sharedRequest, bool) {
	var req sharedRequest
	d := json.NewDecoder(body)
	d.DisallowUnknownFields()
	if token, err := d.Token(); err != nil || token != json.Delim('{') {
		return req, false
	}
	fields := map[string]any{
		"version": &req.Version, "op": &req.Op, "id": &req.ID,
		"handle": &req.Handle, "config": &req.Config,
	}
	for d.More() {
		token, err := d.Token()
		key, ok := token.(string)
		if err != nil || !ok || fields[key] == nil || d.Decode(fields[key]) != nil {
			return req, false
		}
		delete(fields, key)
	}
	token, err := d.Token()
	return req, err == nil && token == json.Delim('}') && d.Decode(new(any)) == io.EOF &&
		req.Version == managerVersion && (req.Op == "ping" || validProxyID(req.ID))
}

// pending -> ready -> active. Expiry, cancellation and guest disconnect
// converge on closing. Only the cleanup worker can free a closing slot.
type sharedSlot struct {
	id, handle, state string
	expiry            *time.Timer
	deadline          time.Time
	provisioned       chan struct{}
	instance          int64
	link              sharedLink
	boxDir            os.FileInfo
	dataDir           os.FileInfo
}

func (s *sharedSlot) status() sharedResponse {
	return sharedResponse{State: s.state, Handle: s.handle}
}

func (m *sharedManager) dispatch(req sharedRequest) sharedResponse {
	m.mu.Lock()
	defer m.mu.Unlock()
	s := m.slots[req.ID]
	switch req.Op {
	case "ping":
		if !m.stopping {
			return sharedResponse{State: "ready"}
		}
		return sharedResponse{State: "busy"}
	case "reserve":
		if s != nil || m.stopping {
			return sharedResponse{State: "busy"}
		}
		handle, err := newProxyID()
		if err != nil {
			return sharedResponse{State: "busy", Error: "cannot allocate network identity"}
		}
		s = &sharedSlot{id: req.ID, handle: handle, state: "pending", deadline: time.Now().Add(m.startup)}
		m.slots[s.id] = s
		s.expiry = time.AfterFunc(m.startup, func() {
			m.mu.Lock()
			defer m.mu.Unlock()
			if s.state != "active" {
				m.closeLocked(s)
			}
		})
		return s.status()
	case "query":
		if s == nil {
			return sharedResponse{State: "free"}
		}
		if req.Handle == "" || req.Handle == s.handle {
			return s.status()
		}
	}
	if s == nil || req.Handle != s.handle {
		return sharedResponse{State: "busy", Error: "stale network handle"}
	}
	switch req.Op {
	case "release":
		m.closeLocked(s)
		return s.status()
	case "provision":
		if s.state != "pending" || s.provisioned != nil || req.Config == nil {
			return sharedResponse{State: "busy", Error: "network cannot be provisioned"}
		}
		// Keep other guests responsive during setup. A release can win
		// here, but its worker must collect the result before removing s.
		s.provisioned = make(chan struct{})
		m.mu.Unlock()
		id, err := m.start(s, *req.Config)
		m.mu.Lock()
		s.instance = id
		close(s.provisioned)
		if err != nil || s.state == "closing" || !time.Now().Before(s.deadline) {
			m.closeLocked(s)
			return sharedResponse{State: "closing", Error: startupFailure(err)}
		}
		s.state = "ready"
		return s.status()
	}
	return sharedResponse{State: "busy", Error: "unknown management operation"}
}

var errSharedConfig = errors.New("invalid shared network configuration")

// Dependency errors can include credentials and other caller-supplied data.
func startupFailure(err error) string {
	switch {
	case err == nil:
		return "network startup cancelled"
	case errors.Is(err, errSharedConfig):
		return errSharedConfig.Error()
	case errors.Is(err, unix.EADDRINUSE), errors.Is(err, unix.ENOTEMPTY), errors.Is(err, os.ErrExist):
		return "gvproxy socket path already in use"
	case errors.Is(err, os.ErrPermission):
		return "gvproxy socket access denied"
	case errors.Is(err, unix.ENAMETOOLONG):
		return "gvproxy socket path too long"
	default:
		return "failed to initialize shared network"
	}
}

func (m *sharedManager) start(s *sharedSlot, cfg GvproxyConfig) (int64, error) {
	subnet, err := netip.ParsePrefix(cfg.Subnet)
	if cfg.SocketPath != "" || cfg.ControlSocketPath != "" || cfg.CaptureFile != nil ||
		err != nil || !subnet.Addr().Is4() || net.ParseIP(cfg.GatewayIP).To4() == nil ||
		net.ParseIP(cfg.GuestIP).To4() == nil || (cfg.HostIP != "" && net.ParseIP(cfg.HostIP).To4() == nil) {
		return -1, errSharedConfig
	}
	dir := filepath.Join(m.root, s.id)
	if err := os.Mkdir(dir, 0700); err != nil && !os.IsExist(err) {
		return -1, err
	}
	s.boxDir = privateDirectory(dir)
	if s.boxDir == nil {
		return -1, os.ErrPermission
	}
	// Each jailed shim sees a different directory inode, even if a detached
	// predecessor still has the old directory mounted at the same path.
	data := filepath.Join(dir, "data")
	if privateDirectory(data) != nil {
		// Rmdir fails if a socket or other unexpected entry survived.
		if err := unix.Rmdir(data); err != nil {
			return -1, err
		}
	}
	if err := os.Mkdir(data, 0700); err != nil {
		return -1, err
	}
	s.dataDir = privateDirectory(data)
	if s.dataDir == nil {
		return -1, os.ErrPermission
	}
	cfg.SocketPath = filepath.Join(data, "net.sock")
	s.link = sharedLink{
		activate: func() bool {
			// Accept can run before startGvproxy publishes its instance.
			// Wait outside mu so cancellation can still win the race.
			<-s.provisioned
			m.mu.Lock()
			defer m.mu.Unlock()
			if s.state != "ready" || !time.Now().Before(s.deadline) {
				return false
			}
			s.expiry.Stop()
			s.state = "active"
			return true
		},
		release: func() {
			m.mu.Lock()
			defer m.mu.Unlock()
			m.closeLocked(s)
		},
	}
	cfg.shared = &s.link
	return startGvproxy(cfg, nil)
}

func (m *sharedManager) closeLocked(s *sharedSlot) {
	if s.state == "closing" {
		return
	}
	s.state = "closing"
	s.expiry.Stop()
	go m.retire(s)
}

func (m *sharedManager) retire(s *sharedSlot) {
	if s.provisioned != nil {
		<-s.provisioned
		if s.instance > 0 && !destroyGvproxy(s.instance) {
			log.Printf("gvproxy cleanup failed for %s", s.id)
		}
		dir := filepath.Join(m.root, s.id)
		removeSharedDirectory(filepath.Join(dir, "data"), s.dataDir)
		removeSharedDirectory(dir, s.boxDir)
	}
	m.mu.Lock()
	defer m.mu.Unlock()
	delete(m.slots, s.id)
	m.stopIfIdle()
}

func removeSharedDirectory(path string, expected os.FileInfo) {
	if expected == nil {
		return
	}
	if info, err := os.Lstat(path); err == nil && os.SameFile(info, expected) {
		if err := unix.Rmdir(path); err != nil {
			log.Printf("gvproxy directory cleanup: %v", err)
		}
	}
}
