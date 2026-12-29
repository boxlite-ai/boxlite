package main

import (
	"bufio"
	"errors"
	"fmt"
	"io"
	"net"
	"net/http"
	"os"
	"runtime"
	"strings"
	"testing"
	"time"
)

func rejectedForward(t *testing.T, control net.Conn, op, body string) {
	t.Helper()
	req, err := http.NewRequest(http.MethodPost, "http://localhost/services/forwarder/"+op, strings.NewReader(body))
	if err != nil {
		t.Fatal(err)
	}
	if err := req.Write(control); err != nil {
		t.Fatal(err)
	}
	resp, err := http.ReadResponse(bufio.NewReader(control), req)
	if err != nil {
		t.Fatalf("%s closed the control stream instead of returning an error: %v", op, err)
	}
	defer resp.Body.Close()
	if resp.StatusCode != http.StatusBadRequest && resp.StatusCode != http.StatusInternalServerError {
		t.Errorf("%s unexpectedly returned %s", op, resp.Status)
	}
}

func TestForwardRejectsInvalidGuestAddress(t *testing.T) {
	for _, network := range []string{"tcp", "udp"} {
		t.Run(network, func(t *testing.T) {
			_, control := liveControl(t)
			rejectedForward(t, control, "expose", fmt.Sprintf(
				`{"protocol":%q,"local":"127.0.0.1:0","remote":"invalid:80"}`, network))
		})
	}
}

func TestForwardPreservesUnixReplacement(t *testing.T) {
	_, control := liveControl(t)
	path := control.RemoteAddr().String() + ".forward"
	forwardRequest(t, control, "POST", "expose", fmt.Sprintf(
		`{"protocol":"unix","local":%q,"remote":"tcp://192.168.127.2:80"}`, path))
	if err := os.Remove(path); err != nil {
		t.Fatal(err)
	}
	replacement, err := net.Listen("unix", path)
	if err != nil {
		t.Fatal(err)
	}
	defer replacement.Close()
	rejectedForward(t, control, "unexpose", fmt.Sprintf(`{"protocol":"unix","local":%q}`, path))
	c, err := net.DialTimeout("unix", path, time.Second)
	if err != nil {
		t.Fatalf("lost replacement listener: %v", err)
	}
	c.Close()
}

func TestGvproxyShutdownClosesStreamForwards(t *testing.T) {
	for _, network := range []string{"tcp", "unix"} {
		t.Run(network, func(t *testing.T) {
			id, control := liveControl(t)
			local := control.RemoteAddr().String() + ".forward"
			remote := "tcp://192.168.127.2:80"
			if network == "tcp" {
				reservation, err := net.Listen("tcp4", "127.0.0.1:0")
				if err != nil {
					t.Fatal(err)
				}
				local = reservation.Addr().String()
				reservation.Close()
				remote = "192.168.127.2:80"
			}
			forwardRequest(t, control, "POST", "expose", fmt.Sprintf(
				`{"protocol":%q,"local":%q,"remote":%q}`, network, local, remote))

			// No VM answers the dial. Wait until the forwarder has accepted
			// this client and registered the guest-side TCP endpoint.
			instancesMu.RLock()
			s, err := stackOf(instances[id].vn)
			instancesMu.RUnlock()
			if err != nil {
				t.Fatal(err)
			}
			before := len(s.RegisteredEndpoints())
			client, err := net.DialTimeout(network, local, time.Second)
			if err != nil {
				t.Fatal(err)
			}
			defer client.Close()
			deadline := time.Now().Add(2 * time.Second)
			for len(s.RegisteredEndpoints()) <= before {
				if time.Now().After(deadline) {
					t.Fatal("forwarder never started the guest dial")
				}
				runtime.Gosched()
			}
			if !destroyGvproxy(id) {
				t.Fatal("destroy failed")
			}
			if err := client.SetReadDeadline(time.Now().Add(time.Second)); err != nil {
				t.Fatal(err)
			}
			if _, err := client.Read(make([]byte, 1)); !errors.Is(err, io.EOF) {
				t.Errorf("accepted client did not receive EOF on shutdown: %v", err)
			}
			rebound, err := net.Listen(network, local)
			if err != nil {
				t.Fatalf("released forward still bound: %v", err)
			}
			rebound.Close()
		})
	}
}
