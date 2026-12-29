package main

import (
	"bufio"
	"fmt"
	"net"
	"net/http"
	"os"
	"runtime"
	"strings"
	"testing"
	"time"

	"github.com/miekg/dns"
)

// Run the longer soak with BOXLITE_GVPROXY_CHURN=1 make test:unit:gvproxy GOTEST_FILTER='-run TestSharedNetworkChurn -count=1'.
func TestSharedNetworkChurn(t *testing.T) {
	cycles := 6
	if os.Getenv("BOXLITE_GVPROXY_CHURN") == "1" {
		cycles = 1000
	}
	c := startTestManager(t, time.Minute)
	c.provision("A")
	survivor := c.attachGuest("A")
	defer survivor.conn.Close()
	checkChurnDNS(t, survivor)

	// Reuse the same two host addresses on every cycle. A listener that
	// survives teardown prevents the next publication from binding.
	tcp, err := net.Listen("tcp4", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	tcpAddr := tcp.Addr().String()
	tcp.Close()
	udp, err := net.ListenPacket("udp4", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	udpAddr := udp.LocalAddr().String()
	udp.Close()

	countFDs := func() int {
		files, err := os.ReadDir("/proc/self/fd")
		if err != nil {
			t.Fatal(err)
		}
		return len(files)
	}
	fds, workers := countFDs(), runtime.NumGoroutine()
	for i := range cycles {
		if i%10 == 0 {
			h := c.call("reserve", "B", "", nil)
			cfg := testGvproxyConfig()
			cfg.SocketPath, cfg.Subnet = "", "invalid"
			if h.State != "pending" || c.call("provision", "B", h.Handle, &cfg).Error == "" {
				t.Fatal("failed to exercise startup rollback")
			}
			c.await("B", "free")
		}
		c.recyclePeer(i, survivor, tcpAddr, udpAddr)
		if (i+1)%100 == 0 || i+1 == cycles {
			// An in-flight query can temporarily own a socket and a worker.
			gotFDs, gotWorkers := countFDs(), runtime.NumGoroutine()
			t.Logf("cycles=%d fds=%d goroutines=%d", i+1, gotFDs, gotWorkers)
			if gotFDs > fds+3 || gotWorkers > workers+4 {
				t.Fatalf("resources grew from %d descriptors and %d goroutines", fds, workers)
			}
		}
	}
	checkChurnDNS(t, survivor)
}

func (c *managerClient) attachGuest(id string) *guestTap {
	c.t.Helper()
	conn := c.dial(id, "data", "net.sock")
	if err := conn.SetDeadline(time.Time{}); err != nil {
		c.t.Fatal(err)
	}
	c.await(id, "active")
	tap := &guestTap{conn: conn, frames: make(chan []byte, 16)}
	go tap.readLoop()
	return tap
}

func checkChurnDNS(t *testing.T, tap *guestTap) {
	t.Helper()
	cfg := testGvproxyConfig()
	q := new(dns.Msg).SetQuestion("host.boxlite.internal.", dns.TypeA)
	requireGatewayDNSAddress(t, gatewayUDPQuery(t, tap, cfg.GatewayIP, q, forwardWindow), cfg.HostIP)
}

func (c *managerClient) recyclePeer(i int, survivor *guestTap, tcpAddr, udpAddr string) {
	c.t.Helper()
	handle := c.provision("B")
	b := c.attachGuest("B")
	defer b.conn.Close()
	checkChurnDNS(c.t, b)
	tcp := c.dialForward(handle, "tcp", tcpAddr)
	defer tcp.Close()
	udp := c.dialForward(handle, "udp", udpAddr)
	defer udp.Close()
	if _, err := udp.Write([]byte("churn")); err != nil {
		c.t.Fatal(err)
	}
	tunnel := c.dial("B", "control.sock")
	defer tunnel.Close()
	if _, err := fmt.Fprintf(tunnel, "POST /tunnel?ip=192.168.127.2&port=81 HTTP/1.1\r\nHost: localhost\r\nX-BoxLite-Handle: %s\r\n\r\n", handle); err != nil {
		c.t.Fatal(err)
	}
	checkChurnDNS(c.t, survivor)
	switch i % 3 {
	case 0:
		if err := b.conn.(*net.UnixConn).CloseWrite(); err != nil {
			c.t.Fatal(err)
		}
	case 1:
		b.conn.Close()
	case 2:
		if r := c.call("release", "B", handle, nil); r.State != "closing" {
			c.t.Fatalf("release failed: %+v", r)
		}
	}
	c.await("B", "free")
}

func (c *managerClient) dialForward(handle, network, local string) net.Conn {
	c.t.Helper()
	control := c.dial("B", "control.sock")
	defer control.Close()
	body := fmt.Sprintf(`{"protocol":%q,"local":%q,"remote":"192.168.127.2:80"}`, network, local)
	req, err := http.NewRequest(http.MethodPost, "http://localhost/services/forwarder/expose", strings.NewReader(body))
	if err != nil {
		c.t.Fatal(err)
	}
	req.Header.Set("X-BoxLite-Handle", handle)
	if err := req.Write(control); err != nil {
		c.t.Fatal(err)
	}
	resp, err := http.ReadResponse(bufio.NewReader(control), req)
	if err != nil {
		c.t.Fatal(err)
	}
	resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		c.t.Fatalf("publish %s %s: %s", network, local, resp.Status)
	}
	client, err := net.DialTimeout(network, local, time.Second)
	if err != nil {
		c.t.Fatal(err)
	}
	return client
}
