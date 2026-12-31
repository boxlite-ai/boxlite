package main

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"io"
	"net"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync/atomic"
	"syscall"
	"testing"
	"time"

	"github.com/containers/gvisor-tap-vsock/pkg/types"
	"github.com/containers/gvisor-tap-vsock/pkg/virtualnetwork"
)

// tunnelHandshake speaks the control socket's /tunnel handshake, as the
// boxlite core does, and returns the connection with the first reply bytes.
func tunnelHandshake(t *testing.T, server *httptest.Server, wait time.Duration) (net.Conn, string) {
	t.Helper()
	conn, err := net.Dial("tcp", strings.TrimPrefix(server.URL, "http://"))
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { conn.Close() })
	if _, err := io.WriteString(conn, "POST /tunnel?ip=192.168.127.2&port=18080 HTTP/1.1\r\nHost: gvproxy\r\n\r\n"); err != nil {
		t.Fatal(err)
	}
	if err := conn.SetReadDeadline(time.Now().Add(wait)); err != nil {
		t.Fatal(err)
	}
	reply := make([]byte, 12)
	n, _ := io.ReadFull(conn, reply[:2])
	if n == 2 && string(reply[:2]) != "OK" {
		m, _ := io.ReadFull(conn, reply[2:])
		n += m
	}
	if err := conn.SetReadDeadline(time.Time{}); err != nil {
		t.Fatal(err)
	}
	return conn, string(reply[:n])
}

func newControlTestNetwork(t *testing.T) *virtualnetwork.VirtualNetwork {
	t.Helper()
	vn, err := virtualnetwork.New(&types.Configuration{
		Subnet:            "192.168.127.0/24",
		GatewayIP:         "192.168.127.1",
		GatewayMacAddress: "5a:94:ef:e4:0c:dd",
		DHCPStaticLeases:  map[string]string{},
		NAT:               map[string]string{},
		Forwards:          map[string]string{},
		GatewayVirtualIPs: []string{"192.168.127.1"},
		Protocol:          types.VfkitProtocol,
	})
	if err != nil {
		t.Fatalf("virtualnetwork.New() failed: %v", err)
	}
	return vn
}

// A preview request to a resumed box arrives before its cmd listens, and the
// proxy retries only while the dial fails. gvproxy's own /tunnel acks "OK"
// before it dials the guest, so the guest's answer never reached the caller.
// The control socket must not ack a guest that has not accepted.
func TestControlTunnelDoesNotAckBeforeTheGuestAccepts(t *testing.T) {
	vn := newControlTestNetwork(t)
	server := httptest.NewServer(controlMux(vn.ServicesMux(), vn.DialContextTCP, nil))
	defer server.Close()

	// No VM is attached, so the guest never answers the dial.
	conn, reply := tunnelHandshake(t, server, 500*time.Millisecond)
	// Hanging up cancels the pending dial, as the core's handshake timeout does.
	conn.Close()

	if reply == "OK" {
		t.Fatal("control socket acked a tunnel before the guest accepted it")
	}
}

func TestControlTunnelReportsARefusedGuestPort(t *testing.T) {
	vn := newControlTestNetwork(t)
	server := httptest.NewServer(controlMux(vn.ServicesMux(), func(context.Context, string) (net.Conn, error) {
		return nil, syscall.ECONNREFUSED
	}, nil))
	defer server.Close()

	conn, reply := tunnelHandshake(t, server, 2*time.Second)
	conn.Close()

	if !strings.HasPrefix(reply, "HTTP/1.1 502") {
		t.Fatalf("reply = %q, want an HTTP 502 instead of the OK ack", reply)
	}
}

func TestControlTunnelRelaysAnAcceptedGuestConnection(t *testing.T) {
	vn := newControlTestNetwork(t)
	var dialed atomic.Value
	dialed.Store("")
	server := httptest.NewServer(controlMux(vn.ServicesMux(), func(_ context.Context, addr string) (net.Conn, error) {
		dialed.Store(addr)
		guest, peer := net.Pipe()
		go func() {
			defer peer.Close()
			_, _ = io.Copy(peer, peer)
		}()
		return guest, nil
	}, nil))
	defer server.Close()

	conn, reply := tunnelHandshake(t, server, 2*time.Second)
	if reply != "OK" || dialed.Load() != "192.168.127.2:18080" {
		conn.Close()
		t.Fatalf("reply %q after dialing %q; want OK after dialing 192.168.127.2:18080", reply, dialed.Load())
	}
	if err := conn.SetDeadline(time.Now().Add(2 * time.Second)); err != nil {
		t.Fatal(err)
	}
	if _, err := io.WriteString(conn, "ping"); err != nil {
		t.Fatal(err)
	}
	echo := make([]byte, 4)
	_, err := io.ReadFull(conn, echo)
	conn.Close()
	if err != nil || string(echo) != "ping" {
		t.Fatalf("echo = %q, %v; want ping", echo, err)
	}
}

// The core only ever POSTs /tunnel. gvproxy's own /tunnel ignores the method, so
// a stray GET would dial the guest; the replacement refuses it before dialing.
func TestControlTunnelRejectsAMethodOtherThanPost(t *testing.T) {
	vn := newControlTestNetwork(t)
	var dialed atomic.Bool
	server := httptest.NewServer(controlMux(vn.ServicesMux(), func(context.Context, string) (net.Conn, error) {
		dialed.Store(true)
		return nil, syscall.ECONNREFUSED
	}, nil))
	defer server.Close()

	response, err := http.Get(server.URL + "/tunnel?ip=192.168.127.2&port=18080")
	if err != nil {
		t.Fatal(err)
	}
	response.Body.Close()

	if response.StatusCode != http.StatusMethodNotAllowed || dialed.Load() {
		t.Fatalf("GET /tunnel = %d, dialed %v; want 405 without a guest dial", response.StatusCode, dialed.Load())
	}
}

// A request without a valid ip and port is refused before any guest dial.
func TestControlTunnelRejectsAMissingTarget(t *testing.T) {
	for _, query := range []string{"port=18080", "ip=192.168.127.2&port=nope", "ip=192.168.127.2&port=70000"} {
		var dialed atomic.Bool
		handler := dialFirstTunnel(func(context.Context, string) (net.Conn, error) {
			dialed.Store(true)
			return nil, syscall.ECONNREFUSED
		})
		response := httptest.NewRecorder()
		handler(response, httptest.NewRequest(http.MethodPost, "/tunnel?"+query, nil))

		if response.Code != http.StatusBadRequest || dialed.Load() {
			t.Errorf("POST /tunnel?%s = %d, dialed %v; want 400 without a guest dial", query, response.Code, dialed.Load())
		}
	}
}

// closeTrackingConn records whether the guest connection the bridge dialed was
// closed, so a failed handshake cannot leak it.
type closeTrackingConn struct {
	net.Conn
	closed atomic.Bool
}

func (c *closeTrackingConn) Close() error {
	c.closed.Store(true)
	return c.Conn.Close()
}

// failingConn is a client connection whose writes fail, as one that hung up does.
type failingConn struct{ net.Conn }

func (failingConn) Write([]byte) (int, error) { return 0, syscall.EPIPE }

type failingWriter struct{}

func (failingWriter) Write([]byte) (int, error) { return 0, syscall.EPIPE }

// hijackWriter is a ResponseWriter whose Hijack answers with the given result.
type hijackWriter struct {
	*httptest.ResponseRecorder
	hijack func() (net.Conn, *bufio.ReadWriter, error)
}

func (w hijackWriter) Hijack() (net.Conn, *bufio.ReadWriter, error) { return w.hijack() }

// Once the guest accepted, every way the ack can fail to reach the client must
// close that guest connection rather than leave it open.
func TestControlTunnelClosesTheGuestWhenTheAckCannotBeSent(t *testing.T) {
	pendingFlush := func() *bufio.ReadWriter {
		writer := bufio.NewWriter(failingWriter{})
		writer.WriteString("pending")
		return bufio.NewReadWriter(bufio.NewReader(strings.NewReader("")), writer)
	}
	emptyBuffers := func() *bufio.ReadWriter {
		return bufio.NewReadWriter(bufio.NewReader(strings.NewReader("")), bufio.NewWriter(io.Discard))
	}
	for _, tc := range []struct {
		name   string
		writer func() http.ResponseWriter
	}{
		{"writer cannot hijack", func() http.ResponseWriter { return httptest.NewRecorder() }},
		{"hijack fails", func() http.ResponseWriter {
			return hijackWriter{httptest.NewRecorder(), func() (net.Conn, *bufio.ReadWriter, error) {
				return nil, nil, syscall.ECONNRESET
			}}
		}},
		{"buffered reply cannot be flushed", func() http.ResponseWriter {
			client, _ := net.Pipe()
			return hijackWriter{httptest.NewRecorder(), func() (net.Conn, *bufio.ReadWriter, error) {
				return client, pendingFlush(), nil
			}}
		}},
		{"ack cannot be written", func() http.ResponseWriter {
			client, _ := net.Pipe()
			return hijackWriter{httptest.NewRecorder(), func() (net.Conn, *bufio.ReadWriter, error) {
				return failingConn{client}, emptyBuffers(), nil
			}}
		}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			guestSide, _ := net.Pipe()
			guest := &closeTrackingConn{Conn: guestSide}
			handler := dialFirstTunnel(func(context.Context, string) (net.Conn, error) { return guest, nil })

			handler(tc.writer(), httptest.NewRequest(http.MethodPost, "/tunnel?ip=192.168.127.2&port=18080", nil))

			if !guest.closed.Load() {
				t.Fatal("the dialed guest connection was left open")
			}
		})
	}
}

// ---------------------------------------------------------------------------
// unified /stats contract tests
// ---------------------------------------------------------------------------

// Numbers above 2^53 (9007199254740993) lose their least-significant bit if
// decoded through map[string]any (float64). Merging via map[string]json.RawMessage
// must preserve exact 64-bit integer tokens in both upstream and Shaper fields.
func TestStatsPreservesLargeUint64PrecisionAndUnknownFields(t *testing.T) {
	const largeVal = "9007199254740993"
	upstream := http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		w.Header().Set("X-Upstream-Header", "preserved")
		_, _ = io.WriteString(w, `{"BytesSent":9007199254740993,"BytesReceived":42,"UnknownFutureField":{"exact":9007199254740993}}`)
	})

	var stats shaperStats
	stats.rxDeliveredBytes.Store(9007199254740993)
	stats.txThrottledEvents.Store(7)
	stats.txThrottledNs.Store(123_456_789)

	server := httptest.NewServer(controlMux(upstream, nil, &stats))
	defer server.Close()

	resp, err := http.Get(server.URL + "/stats")
	if err != nil {
		t.Fatal(err)
	}
	defer resp.Body.Close()
	body, err := io.ReadAll(resp.Body)
	if err != nil {
		t.Fatal(err)
	}

	if resp.StatusCode != http.StatusOK {
		t.Fatalf("status = %d, want 200 (body=%s)", resp.StatusCode, body)
	}
	if got := resp.Header.Get("X-Upstream-Header"); got != "preserved" {
		t.Fatalf("X-Upstream-Header = %q, want preserved", got)
	}

	var top map[string]json.RawMessage
	if err := json.Unmarshal(body, &top); err != nil {
		t.Fatalf("unmarshal response: %v (body=%s)", err, body)
	}
	if got := strings.TrimSpace(string(top["BytesSent"])); got != largeVal {
		t.Fatalf("BytesSent = %s, want exact %s (float64 corruption detected)", got, largeVal)
	}
	if got := strings.TrimSpace(string(top["UnknownFutureField"])); got != `{"exact":9007199254740993}` {
		t.Fatalf("UnknownFutureField = %s, want preserved verbatim", got)
	}

	var shaperMap map[string]json.RawMessage
	if err := json.Unmarshal(top["Shaper"], &shaperMap); err != nil {
		t.Fatalf("unmarshal Shaper: %v", err)
	}
	if got := strings.TrimSpace(string(shaperMap["RxDeliveredBytes"])); got != largeVal {
		t.Fatalf("Shaper.RxDeliveredBytes = %s, want exact %s", got, largeVal)
	}
	if got := strings.TrimSpace(string(shaperMap["TxThrottledEvents"])); got != "7" {
		t.Fatalf("Shaper.TxThrottledEvents = %s, want 7", got)
	}
	if got := strings.TrimSpace(string(shaperMap["TxThrottledNs"])); got != "123456789" {
		t.Fatalf("Shaper.TxThrottledNs = %s, want 123456789", got)
	}
}

func TestStatsPreservesUpstreamStatusAndHandlesMalformedBody(t *testing.T) {
	t.Run("non-200 status passes through unchanged", func(t *testing.T) {
		upstream := http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
			w.Header().Set("X-Error-Origin", "upstream")
			http.Error(w, "upstream unavailable", http.StatusServiceUnavailable)
		})
		server := httptest.NewServer(controlMux(upstream, nil, nil))
		defer server.Close()

		resp, err := http.Get(server.URL + "/stats")
		if err != nil {
			t.Fatal(err)
		}
		defer resp.Body.Close()
		body, err := io.ReadAll(resp.Body)
		if err != nil {
			t.Fatal(err)
		}
		if resp.StatusCode != http.StatusServiceUnavailable {
			t.Fatalf("status = %d, want 503", resp.StatusCode)
		}
		if got := resp.Header.Get("X-Error-Origin"); got != "upstream" {
			t.Fatalf("X-Error-Origin = %q, want upstream", got)
		}
		if !strings.Contains(string(body), "upstream unavailable") {
			t.Fatalf("body = %q, want upstream unavailable", body)
		}
	})

	t.Run("malformed upstream JSON returns 500", func(t *testing.T) {
		upstream := http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
			_, _ = io.WriteString(w, "not json")
		})
		rec := httptest.NewRecorder()
		statsHandler(upstream, nil)(rec, httptest.NewRequest(http.MethodGet, "/stats", nil))
		if rec.Code != http.StatusInternalServerError {
			t.Fatalf("status = %d, want 500", rec.Code)
		}
	})

	t.Run("null upstream JSON returns 500", func(t *testing.T) {
		upstream := http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
			_, _ = io.WriteString(w, "null")
		})
		rec := httptest.NewRecorder()
		statsHandler(upstream, nil)(rec, httptest.NewRequest(http.MethodGet, "/stats", nil))
		if rec.Code != http.StatusInternalServerError {
			t.Fatalf("status = %d, want 500", rec.Code)
		}
	})
}

func TestStatsHTTPAndInProcessPathsAreConsistent(t *testing.T) {
	vn := newControlTestNetwork(t)

	var stats shaperStats
	stats.txThrottledEvents.Store(3)
	stats.txThrottledNs.Store(45_000_000)
	stats.rxThrottledEvents.Store(2)
	stats.rxThrottledNs.Store(12_000_000)
	stats.rxDroppedFrames.Store(1)
	stats.rxDroppedBytes.Store(1500)
	stats.rxDeliveredBytes.Store(98765)

	server := httptest.NewServer(controlMux(vn.ServicesMux(), vn.DialContextTCP, &stats))
	defer server.Close()

	resp, err := http.Get(server.URL + "/stats")
	if err != nil {
		t.Fatal(err)
	}
	defer resp.Body.Close()
	httpBody, err := io.ReadAll(resp.Body)
	if err != nil {
		t.Fatal(err)
	}
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("GET /stats status = %d, want 200", resp.StatusCode)
	}

	inProcessBody := collectNetworkStats(vn, &stats)
	if inProcessBody == "" {
		t.Fatal("collectNetworkStats returned empty string")
	}

	if !bytes.Equal(bytes.TrimSpace(httpBody), bytes.TrimSpace([]byte(inProcessBody))) {
		t.Fatalf("HTTP /stats and in-process collectNetworkStats diverged:\nHTTP: %s\nFFI:  %s", httpBody, inProcessBody)
	}

	var parsed struct {
		BytesSent     uint64         `json:"BytesSent"`
		BytesReceived uint64         `json:"BytesReceived"`
		Shaper        shaperSnapshot `json:"Shaper"`
	}
	if err := json.Unmarshal(httpBody, &parsed); err != nil {
		t.Fatalf("unmarshal unified stats: %v", err)
	}
	want := shaperSnapshot{
		TxThrottledEvents: 3,
		TxThrottledNs:     45_000_000,
		RxThrottledEvents: 2,
		RxThrottledNs:     12_000_000,
		RxDroppedFrames:   1,
		RxDroppedBytes:    1500,
		RxDeliveredBytes:  98765,
	}
	if parsed.Shaper != want {
		t.Fatalf("Shaper = %+v, want %+v", parsed.Shaper, want)
	}

	// Unlimited / nil shaper must still emit zeroed Shaper key so consumers
	// distinguish 0 (supported, unthrottled) from absent (legacy shim).
	zeroJSON := collectNetworkStats(vn, nil)
	var zeroTop map[string]json.RawMessage
	if err := json.Unmarshal([]byte(zeroJSON), &zeroTop); err != nil {
		t.Fatalf("unmarshal zero stats: %v", err)
	}
	rawShaper, ok := zeroTop["Shaper"]
	if !ok {
		t.Fatalf("Shaper key omitted when shaper is nil; got: %s", zeroJSON)
	}
	var zeroShaper shaperSnapshot
	if err := json.Unmarshal(rawShaper, &zeroShaper); err != nil {
		t.Fatalf("unmarshal zero Shaper: %v", err)
	}
	if zeroShaper != (shaperSnapshot{}) {
		t.Fatalf("zero Shaper = %+v, want all zeros", zeroShaper)
	}
}

func TestShapedConnCountersAppearInUnifiedStats(t *testing.T) {
	vn := newControlTestNetwork(t)
	var sharedStats shaperStats

	delivered := make(chan struct{}, 2)
	inner := newFakeConn(func(p []byte) (int, error) {
		delivered <- struct{}{}
		return len(p), nil
	})
	shaped := newShapedConnWithStats(inner, 4, &RateLimitConfig{RX: bucketCfg(100_000, 100)}, nil, &sharedStats)
	defer shaped.Close()

	frame := qemuFrame(bytes.Repeat([]byte{0x55}, 1500))
	if _, err := shaped.Write(frame); err != nil {
		t.Fatal(err)
	}
	select {
	case <-delivered:
	case <-time.After(2 * time.Second):
		t.Fatal("frame was not delivered")
	}

	// Wait briefly for the pacer goroutine to increment rxDeliveredBytes after Write returns.
	deadline := time.Now().Add(time.Second)
	for sharedStats.rxDeliveredBytes.Load() == 0 && time.Now().Before(deadline) {
		time.Sleep(time.Millisecond)
	}

	server := httptest.NewServer(controlMux(vn.ServicesMux(), vn.DialContextTCP, &sharedStats))
	defer server.Close()

	resp, err := http.Get(server.URL + "/stats")
	if err != nil {
		t.Fatal(err)
	}
	defer resp.Body.Close()
	var parsed struct {
		Shaper shaperSnapshot `json:"Shaper"`
	}
	if err := json.NewDecoder(resp.Body).Decode(&parsed); err != nil {
		t.Fatal(err)
	}
	if parsed.Shaper.RxDeliveredBytes != 1500 {
		t.Fatalf("Shaper.RxDeliveredBytes = %d, want 1500", parsed.Shaper.RxDeliveredBytes)
	}
}
