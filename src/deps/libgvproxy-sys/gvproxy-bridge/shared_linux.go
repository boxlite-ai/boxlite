package main

import (
	"bufio"
	"bytes"
	"encoding/json"
	"errors"
	"io"
	"log"
	"net"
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
		slots: make(map[string]*sharedSlot), startup: time.Minute,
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

	var clients sync.WaitGroup
	limit := make(chan struct{}, 32)
	for {
		conn, err := m.listener.AcceptUnix()
		if err != nil {
			if errors.Is(err, net.ErrClosed) {
				break
			}
			// Descriptor pressure must not take down existing guests.
			if errors.Is(err, unix.EMFILE) || errors.Is(err, unix.ENFILE) {
				time.Sleep(100 * time.Millisecond)
				continue
			}
			return err
		}
		limit <- struct{}{}
		clients.Go(func() {
			defer func() { <-limit }()
			defer conn.Close()
			m.respond(conn)
		})
	}
	clients.Wait()
	return m.socket.unlink()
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

func (m *sharedManager) respond(conn *net.UnixConn) {
	if !peerOwnedBy(conn, uint32(os.Geteuid())) || conn.SetDeadline(time.Now().Add(5*time.Second)) != nil {
		return
	}
	reply := sharedResponse{State: "busy", Error: "invalid management request"}
	line, err := bufio.NewReader(io.LimitReader(conn, requestLimit)).ReadBytes('\n')
	if err == nil {
		if req, ok := decodeSharedRequest(line); ok {
			reply = m.dispatch(req)
		}
	}
	reply.Version = managerVersion
	reply.Device, reply.Inode = m.home.Dev, m.home.Ino
	// Lost acknowledgements are recovered via query. A client disconnect
	// never cancels a reservation or an active guest.
	_ = json.NewEncoder(conn).Encode(reply)
}

// Read exact, unique envelope keys. encoding/json otherwise folds case
// and accepts a second operation or handle in the same request.
func decodeSharedRequest(line []byte) (sharedRequest, bool) {
	var req sharedRequest
	d := json.NewDecoder(bytes.NewReader(line))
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
	cfg.ControlSocketPath = filepath.Join(dir, "control.sock")
	cfg.shared = &sharedLink{
		handle: s.handle,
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
