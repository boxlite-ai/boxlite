package main

import (
	"bufio"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net"
	"net/http"
	"os"
	"path/filepath"
	"strings"
	"syscall"
	"testing"
	"time"

	"golang.org/x/sys/unix"
)

type managerClient struct {
	*sharedManager
	t      *testing.T
	exited chan struct{}
}

func startTestManager(t *testing.T, startup time.Duration) *managerClient {
	t.Helper()
	root := filepath.Dir(managedSocketConfig(t).SocketPath)
	m, err := openSharedManager(root)
	if err != nil {
		t.Fatal(err)
	}
	m.startup = startup
	client := &managerClient{m, t, make(chan struct{})}
	go func() {
		defer close(client.exited)
		if err := m.serve(); err != nil {
			t.Error(err)
		}
	}()
	t.Cleanup(func() {
		m.mu.Lock()
		for _, slot := range m.slots {
			m.closeLocked(slot)
		}
		m.stopIfIdle()
		m.mu.Unlock()
		client.waitExit()
	})
	return client
}

func (c *managerClient) waitExit() {
	c.t.Helper()
	select {
	case <-c.exited:
		if _, err := os.Lstat(filepath.Join(c.root, "manager.sock")); !os.IsNotExist(err) {
			c.t.Fatalf("manager name survived idle exit: %v", err)
		}
	case <-time.After(3 * time.Second):
		c.t.Fatal("manager failed to exit")
	}
}

func (c *managerClient) dial(names ...string) *net.UnixConn {
	c.t.Helper()
	conn, err := net.DialTimeout("unix", filepath.Join(c.root, filepath.Join(names...)), time.Second)
	if err != nil {
		c.t.Fatal(err)
	}
	if err := conn.SetDeadline(time.Now().Add(3 * time.Second)); err != nil {
		c.t.Fatal(err)
	}
	return conn.(*net.UnixConn)
}

func (c *managerClient) sendManagement(conn net.Conn, body string) {
	c.t.Helper()
	if _, err := fmt.Fprintf(conn, "POST /manage HTTP/1.1\r\nHost: gvproxy\r\nContent-Length: %d\r\n\r\n%s", len(body), body); err != nil {
		c.t.Fatal(err)
	}
}

func (c *managerClient) readManagement(conn net.Conn) sharedResponse {
	c.t.Helper()
	resp, err := http.ReadResponse(bufio.NewReader(conn), nil)
	if err != nil {
		c.t.Fatal(err)
	}
	defer resp.Body.Close()
	if resp.StatusCode != http.StatusOK || resp.ContentLength <= 0 || resp.ContentLength > 4096 {
		c.t.Fatalf("manager response: %s, length %d", resp.Status, resp.ContentLength)
	}
	var reply sharedResponse
	if err := json.NewDecoder(resp.Body).Decode(&reply); err != nil || reply.Version != 1 {
		c.t.Fatalf("manager version %d: %v", reply.Version, err)
	}
	return reply
}

func (c *managerClient) exchange(body string) sharedResponse {
	c.t.Helper()
	conn := c.dial("manager.sock")
	defer conn.Close()
	c.sendManagement(conn, body)
	return c.readManagement(conn)
}

func (c *managerClient) send(conn net.Conn, op, id, handle string, cfg *GvproxyConfig) {
	c.t.Helper()
	body, err := json.Marshal(sharedRequest{Version: 1, Op: op, ID: id, Handle: handle, Config: cfg})
	if err != nil {
		c.t.Fatal(err)
	}
	c.sendManagement(conn, string(body))
}

func (c *managerClient) call(op, id, handle string, cfg *GvproxyConfig) sharedResponse {
	c.t.Helper()
	conn := c.dial("manager.sock")
	defer conn.Close()
	c.send(conn, op, id, handle, cfg)
	return c.readManagement(conn)
}

func (c *managerClient) await(id, state string) {
	c.t.Helper()
	waitDelivery(c.t, func() bool { return c.call("query", id, "", nil).State == state })
}

func (c *managerClient) provision(id string) string {
	c.t.Helper()
	reservation := c.call("reserve", id, "", nil)
	root, err := os.Stat(c.root)
	if err != nil {
		c.t.Fatal(err)
	}
	home := root.Sys().(*syscall.Stat_t)
	if reservation.Device != home.Dev || reservation.Inode != home.Ino {
		c.t.Fatal("reservation came from the wrong gvproxy directory")
	}
	if reservation.State != "pending" || reservation.Handle == "" {
		c.t.Fatalf("reservation: %+v", reservation)
	}
	cfg := testGvproxyConfig()
	cfg.SocketPath = ""
	if r := c.call("provision", id, reservation.Handle, &cfg); r.State != "ready" || r.Handle != reservation.Handle {
		c.t.Fatalf("provision: %+v", r)
	}
	return reservation.Handle
}

func (c *managerClient) control(id, handle string, want int) {
	c.t.Helper()
	conn := c.dial("manager.sock")
	defer conn.Close()
	c.checkControl(conn, []string{id}, []string{handle}, want)
}

func (c *managerClient) checkControl(conn net.Conn, ids, handles []string, want int) {
	c.t.Helper()
	req, err := http.NewRequest("GET", "http://localhost/services/forwarder/all", nil)
	if err != nil {
		c.t.Fatal(err)
	}
	for _, id := range ids {
		req.Header.Add("X-BoxLite-Id", id)
	}
	for _, handle := range handles {
		req.Header.Add("X-BoxLite-Handle", handle)
	}
	if err := req.Write(conn); err != nil {
		c.t.Fatal(err)
	}
	resp, err := http.ReadResponse(bufio.NewReader(conn), req)
	if err != nil {
		c.t.Fatal(err)
	}
	defer resp.Body.Close()
	if resp.StatusCode != want {
		c.t.Fatalf("control response: %s, want %d", resp.Status, want)
	}
}

func TestSharedManagerRoutesEachRequest(t *testing.T) {
	c := startTestManager(t, time.Minute)
	a := c.provision("A")
	defer c.attachGuest("A").conn.Close()
	b := c.provision("B")
	defer c.attachGuest("B").conn.Close()
	for _, id := range []string{"A", "B"} {
		if _, err := os.Lstat(filepath.Join(c.root, id, "control.sock")); !os.IsNotExist(err) {
			t.Fatalf("unexpected per-Box control socket for %s: %v", id, err)
		}
	}

	conn := c.dial("manager.sock")
	defer conn.Close()
	ids, handles := []string{"A"}, []string{a}
	c.checkControl(conn, ids, handles, http.StatusOK)
	c.send(conn, "query", "B", b, nil)
	if r := c.readManagement(conn); r.State != "active" || r.Handle != b {
		t.Fatalf("query on reused service stream: %+v", r)
	}
	c.checkControl(conn, nil, handles, http.StatusConflict)
	c.checkControl(conn, ids, nil, http.StatusConflict)
	c.checkControl(conn, []string{"A", "B"}, handles, http.StatusConflict)
	c.checkControl(conn, ids, []string{a, b}, http.StatusConflict)
	c.checkControl(conn, []string{"B"}, handles, http.StatusConflict)
	c.checkControl(conn, ids, []string{b}, http.StatusConflict)
	c.checkControl(conn, []string{"B"}, []string{b}, http.StatusOK)

	c.send(conn, "release", "B", b, nil)
	if r := c.readManagement(conn); r.State != "closing" {
		t.Fatalf("release after service: %+v", r)
	}
	c.await("B", "free")
	c.checkControl(conn, ids, handles, http.StatusOK)
	replacement := c.provision("B")
	defer c.attachGuest("B").conn.Close()
	c.checkControl(conn, []string{"B"}, []string{b}, http.StatusConflict)
	c.checkControl(conn, []string{"B"}, []string{replacement}, http.StatusOK)
}

func TestSharedManagerDisconnectAndReuse(t *testing.T) {
	c := startTestManager(t, time.Minute)
	a := c.provision("A")
	survivor := c.attachGuest("A")
	defer survivor.conn.Close()
	checkChurnDNS(t, survivor)

	b := c.provision("B")
	if r := c.call("reserve", "B", "", nil); r.State != "busy" || r.Handle != "" {
		t.Fatalf("duplicate reservation: %+v", r)
	}
	c.control("B", a, http.StatusConflict)
	c.control("B", b, http.StatusConflict)
	guest := c.dial("B", "data", "net.sock")
	defer guest.Close()
	c.await("B", "active")
	c.control("B", b, http.StatusOK)
	old, err := os.Open(filepath.Join(c.root, "B", "data"))
	if err != nil {
		t.Fatal(err)
	}
	defer old.Close()
	// Hold actual destruction at the registry while query and reserve
	// race with the guest's autonomous half-close.
	func() {
		instancesMu.Lock()
		defer instancesMu.Unlock()
		if err := guest.CloseWrite(); err != nil {
			t.Fatal(err)
		}
		c.await("B", "closing")
		c.control("B", b, http.StatusConflict)
		if r := c.call("reserve", "B", "", nil); r.State != "busy" {
			t.Fatalf("acquired a closing network: %+v", r)
		}
		checkChurnDNS(t, survivor)
	}()
	c.await("B", "free")
	next := c.provision("B")
	if next == b {
		t.Fatal("reused handle")
	}
	var stat unix.Stat_t
	if err := unix.Fstatat(int(old.Fd()), "net.sock", &stat, 0); !errors.Is(err, unix.ENOENT) {
		t.Fatalf("old shim directory sees replacement socket: %v", err)
	}
	c.control("B", b, http.StatusConflict)
	c.control("B", next, http.StatusConflict)
	if r := c.call("release", "B", b, nil); r.Error == "" {
		t.Fatalf("accepted stale release: %+v", r)
	}
	if r := c.call("query", "B", "", nil); r.State != "ready" || r.Handle != next {
		t.Fatalf("reopened wrong network: %+v", r)
	}
	if r := c.call("release", "B", next, nil); r.State != "closing" || r.Error != "" {
		t.Fatalf("cancel before activation: %+v", r)
	}
	c.await("B", "free")
	checkChurnDNS(t, survivor)
	if r := c.call("release", "A", a, nil); r.State != "closing" || r.Error != "" {
		t.Fatalf("last release: %+v", r)
	}
	c.waitExit()
}

func TestSharedManagerAbandonedLaunch(t *testing.T) {
	c := startTestManager(t, 500*time.Millisecond)
	if err := os.MkdirAll(filepath.Join(c.root, "idle", "data"), 0700); err != nil {
		t.Fatal(err)
	}
	c.provision("idle")
	// A lost reservation response still owns its slot until expiry.
	conn := c.dial("manager.sock")
	c.send(conn, "reserve", "lost", "", nil)
	conn.Close()
	c.await("lost", "pending")
	c.waitExit()
	if files, err := os.ReadDir(c.root); err != nil || len(files) != 0 {
		t.Fatalf("manager directory not empty after expiration: %v %v", files, err)
	}
}

func TestSharedManagerCancelDuringProvision(t *testing.T) {
	c := startTestManager(t, time.Minute)
	c.provision("A")
	handle := c.call("reserve", "B", "", nil).Handle
	cfg := testGvproxyConfig()
	cfg.SocketPath = ""
	conn := c.dial("manager.sock")
	defer conn.Close()
	dir := filepath.Join(c.root, "B")
	func() {
		// Pause startup at instance allocation, after directory creation.
		instancesMu.Lock()
		defer instancesMu.Unlock()
		c.send(conn, "provision", "B", handle, &cfg)
		waitDelivery(t, func() bool { return privateDirectory(filepath.Join(dir, "data")) != nil })
		if r := c.call("release", "B", handle, nil); r.State != "closing" {
			t.Fatalf("early release: %+v", r)
		}
		if r := c.call("reserve", "B", "", nil); r.State != "busy" {
			t.Fatalf("reservation stole partial setup: %+v", r)
		}
	}()
	if reply := c.readManagement(conn); reply.State != "closing" || reply.Error == "" {
		t.Fatalf("cancelled startup replied %+v", reply)
	}
	c.await("B", "free")
	if _, err := os.Lstat(dir); !os.IsNotExist(err) {
		t.Fatalf("partial setup left files: %v", err)
	}
	c.provision("B")
}

func TestSharedManagerEarlyConnectAndStalledControl(t *testing.T) {
	c := startTestManager(t, time.Minute)
	a := c.provision("A")
	defer c.attachGuest("A").conn.Close()
	handle := c.call("reserve", "B", "", nil).Handle
	cfg := testGvproxyConfig()
	cfg.SocketPath = ""
	provision := c.dial("manager.sock")
	defer provision.Close()
	c.send(provision, "provision", "B", handle, &cfg)
	// Connect as soon as the data listener binds, before reading the reply.
	var guest net.Conn
	waitDelivery(t, func() bool {
		var err error
		guest, err = net.DialTimeout("unix", filepath.Join(c.root, "B", "data", "net.sock"), time.Second)
		return err == nil
	})
	defer guest.Close()
	if response := c.readManagement(provision); response.State != "ready" {
		t.Fatalf("startup lost the ready transition: %+v", response)
	}
	c.await("B", "active")

	// Wait for the control handler to start reading a body we never send.
	control := c.dial("manager.sock")
	defer control.Close()
	if _, err := fmt.Fprintf(control, "PUT /network/outbound HTTP/1.1\r\nHost: gvproxy\r\nX-BoxLite-Id: B\r\nX-BoxLite-Handle: %s\r\nExpect: 100-continue\r\nContent-Length: 32\r\n\r\n", handle); err != nil {
		t.Fatal(err)
	}
	reader := bufio.NewReader(control)
	if resp, err := http.ReadResponse(reader, nil); err != nil || resp.StatusCode != http.StatusContinue {
		t.Fatalf("handler never started: %v %v", resp, err)
	}
	guest.Close()
	c.await("B", "free")
	if _, err := reader.ReadByte(); !errors.Is(err, io.EOF) {
		t.Fatalf("control connection did not close with guest: %v", err)
	}
	c.control("A", a, http.StatusOK)
}

func TestSharedManagerHTTPFraming(t *testing.T) {
	c := startTestManager(t, time.Minute)
	for request, want := range map[string]int{
		"GET /manage HTTP/1.1":  http.StatusMethodNotAllowed,
		"POST /manage HTTP/1.0": http.StatusHTTPVersionNotSupported,
	} {
		conn := c.dial("manager.sock")
		defer conn.Close()
		if _, err := fmt.Fprintf(conn, "%s\r\nHost: gvproxy\r\n\r\n", request); err != nil {
			t.Fatal(err)
		}
		resp, err := http.ReadResponse(bufio.NewReader(conn), nil)
		if err != nil {
			t.Fatal(err)
		}
		resp.Body.Close()
		if resp.StatusCode != want {
			t.Fatalf("%s returned %s, want %d", request, resp.Status, want)
		}
	}

	// A complete JSON object cannot reserve a slot without valid framing.
	const reserve = `{"version":1,"op":"reserve","id":"bad"}`
	for _, request := range []string{
		fmt.Sprintf("Transfer-Encoding: chunked\r\n\r\n%x\r\n%s\r\n0\r\n\r\n", len(reserve), reserve),
		fmt.Sprintf("Content-Length: %d\r\n\r\n%s", len(reserve)+1, reserve),
	} {
		conn := c.dial("manager.sock")
		defer conn.Close()
		if _, err := io.WriteString(conn, "POST /manage HTTP/1.1\r\nHost: gvproxy\r\n"+request); err != nil {
			t.Fatal(err)
		}
		if err := conn.CloseWrite(); err != nil {
			t.Fatal(err)
		}
		if r := c.readManagement(conn); r.Error == "" {
			t.Fatalf("bad request framing accepted: %+v", r)
		}
	}
	if r := c.call("query", "bad", "", nil); r.State != "free" {
		t.Fatalf("poorly framed reservation took effect: %+v", r)
	}
}

func TestSharedManagerExitWithIncompleteRequest(t *testing.T) {
	c := startTestManager(t, time.Minute)
	handle := c.provision("B")
	conn := c.dial("manager.sock")
	defer conn.Close()
	if _, err := io.WriteString(conn, "POST /manage HTTP/1.1\r\nHost: gvproxy\r\nExpect: 100-continue\r\nContent-Length: 32\r\n\r\n"); err != nil {
		t.Fatal(err)
	}
	if resp, err := http.ReadResponse(bufio.NewReader(conn), nil); err != nil || resp.StatusCode != http.StatusContinue {
		t.Fatalf("management request never started: %v %v", resp, err)
	}
	if r := c.call("release", "B", handle, nil); r.State != "closing" {
		t.Fatalf("release failed: %+v", r)
	}
	c.waitExit()
}

func TestSharedManagerRejectsPathOverrides(t *testing.T) {
	c := startTestManager(t, time.Minute)
	c.provision("A")
	path := filepath.Join(c.root, "outside")
	if err := os.WriteFile(path, []byte("unchanged"), 0600); err != nil {
		t.Fatal(err)
	}
	for _, field := range []string{"capture", "control", "data"} {
		cfg := testGvproxyConfig()
		cfg.SocketPath = ""
		switch field {
		case "capture":
			cfg.CaptureFile = &path
		case "control":
			cfg.ControlSocketPath = path
		case "data":
			cfg.SocketPath = path
		}
		h := c.call("reserve", field, "", nil).Handle
		if r := c.call("provision", field, h, &cfg); r.Error != "invalid shared network configuration" {
			t.Fatalf("%s path override: %+v", field, r)
		}
	}
	if body, err := os.ReadFile(path); err != nil || string(body) != "unchanged" {
		t.Fatalf("path override modified the file: %q %v", body, err)
	}
}

func TestSharedManagerOwnershipAndInput(t *testing.T) {
	c := startTestManager(t, time.Minute)
	peer := c.dial("manager.sock")
	uid := uint32(os.Geteuid())
	if !peerOwnedBy(peer, uid) || peerOwnedBy(peer, uid+1) {
		t.Fatal("wrong Unix peer credential accepted")
	}
	peer.Close()
	if other, err := openSharedManager(c.root); err == nil {
		other.listener.Close()
		t.Fatal("second manager replaced live listener")
	}
	const ping = `{"version":1,"op":"ping"}`
	if r := c.exchange(ping); r.State != "ready" || r.Error != "" {
		t.Fatalf("manager unavailable: %+v", r)
	}
	if r := c.exchange(strings.Repeat(" ", requestLimit-len(ping)) + ping); r.State != "ready" || r.Error != "" {
		t.Fatalf("valid request at limit rejected: %+v", r)
	}
	oversized := c.dial("manager.sock")
	defer oversized.Close()
	if _, err := fmt.Fprintf(oversized, "POST /manage HTTP/1.1\r\nHost: gvproxy\r\nExpect: 100-continue\r\nContent-Length: %d\r\n\r\n", requestLimit+1); err != nil {
		t.Fatal(err)
	}
	if r := c.readManagement(oversized); r.Error == "" {
		t.Fatalf("accepted oversized request: %+v", r)
	}
	for _, raw := range []string{
		"",
		`{"version":2,"op":"reserve","id":"ok"}`,
		`{"version":1,"Op":"reserve","id":"ok"}`,
		`{"version":1,"op":"ping","op":"reserve","id":"ok"}`,
		`{"version":1,"op":"ping"} {}`,
		`{"version":1,"op":"reserve","id":"../escape"}`,
		`{"version":1,"op":"reserve","id":"` + strings.Repeat("x", 129) + `"}`,
		`{"version":1,"op":"reserve","id":"ok","ca_key_pem":"do-not-echo"}`,
	} {
		if r := c.exchange(raw); r.Error == "" || strings.Contains(r.Error, "do-not-echo") {
			t.Fatalf("malformed request: %+v", r)
		}
	}
	c.provision("keeper")
	for _, host := range []string{"not-an-ip", "::1"} {
		cfg := testGvproxyConfig()
		cfg.SocketPath, cfg.HostIP = "", host
		h := c.call("reserve", "invalid", "", nil).Handle
		if r := c.call("provision", "invalid", h, &cfg); r.Error != "invalid shared network configuration" {
			t.Fatalf("invalid NAT alias: %+v", r)
		}
		c.await("invalid", "free")
	}
	for id, path := range map[string]string{"control": "control.sock", "guest": "data/net.sock"} {
		endpoint := filepath.Join(c.root, id, path)
		if err := os.MkdirAll(filepath.Dir(endpoint), 0700); err != nil {
			t.Fatal(err)
		}
		listener, err := net.Listen("unix", endpoint)
		if err != nil {
			t.Fatal(err)
		}
		defer listener.Close()
		h := c.call("reserve", id, "", nil).Handle
		cfg := testGvproxyConfig()
		cfg.SocketPath = ""
		r := c.call("provision", id, h, &cfg)
		if id == "control" {
			// Shared startup and cleanup leave unrelated names untouched.
			if r.State != "ready" || c.call("release", id, h, nil).State != "closing" {
				t.Fatalf("unrelated listener blocked startup or release: %+v", r)
			}
		} else if r.Error != "gvproxy socket path already in use" {
			t.Fatalf("prebound %s: %+v", path, r)
		}
		c.await(id, "free")
		c.dial(id, path).Close()
	}
}
