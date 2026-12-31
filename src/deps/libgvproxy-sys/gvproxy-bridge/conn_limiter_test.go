package main

import (
	"context"
	"crypto/tls"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/http/httptest"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"golang.org/x/net/http2"
	"gvisor.dev/gvisor/pkg/buffer"
	"gvisor.dev/gvisor/pkg/tcpip"
	"gvisor.dev/gvisor/pkg/tcpip/header"
	"gvisor.dev/gvisor/pkg/tcpip/network/ipv4"
	"gvisor.dev/gvisor/pkg/tcpip/stack"
	"gvisor.dev/gvisor/pkg/tcpip/transport/udp"
)

func TestRateLimitConfigValidateConnectionFields(t *testing.T) {
	invalid := map[string]*RateLimitConfig{
		"negative max_active":       {MaxActiveConnections: -1},
		"overflow max_active":       {MaxActiveConnections: maxOneTimeBurstBytes + 1},
		"negative max_new_cps":      {MaxNewCPS: -1},
		"overflow max_new_cps":      {MaxNewCPS: maxOneTimeBurstBytes + 1},
		"negative cps_burst":        {MaxNewCPS: 100, CPSBurst: -1},
		"overflow cps_burst":        {MaxNewCPS: 100, CPSBurst: maxOneTimeBurstBytes + 1},
		"cps_burst without max_cps": {CPSBurst: 64},
	}
	for name, cfg := range invalid {
		if err := cfg.Validate(); err == nil {
			t.Errorf("%s: Validate() = nil, want error", name)
		}
	}

	valid := map[string]*RateLimitConfig{
		"zero connection fields":  {MaxActiveConnections: 0, MaxNewCPS: 0, CPSBurst: 0},
		"active cap only":         {MaxActiveConnections: 1024},
		"cps only default burst":  {MaxNewCPS: 100},
		"cps with explicit burst": {MaxNewCPS: 100, CPSBurst: 64},
		"cloud defaults":          {MaxActiveConnections: 1024, MaxNewCPS: 100, CPSBurst: 64},
		"max safe values":         {MaxActiveConnections: maxOneTimeBurstBytes, MaxNewCPS: maxOneTimeBurstBytes, CPSBurst: maxOneTimeBurstBytes},
	}
	for name, cfg := range valid {
		if err := cfg.Validate(); err != nil {
			t.Errorf("%s: Validate() = %v, want nil", name, err)
		}
	}

	// Connection-only limits must leave bandwidth shaping unlimited so the
	// guest link conn is not unnecessarily wrapped.
	connOnly := &RateLimitConfig{MaxActiveConnections: 1024, MaxNewCPS: 100, CPSBurst: 64}
	if !connOnly.unlimited() {
		t.Fatal("connection-only RateLimitConfig should keep bandwidth shaping unlimited()")
	}
}

// Split Concurrency Test (§7.1): active cap 1,024 with CPS unlimited.
// 1,500 concurrent mixed TCP+UDP admissions must keep active <= 1,024, reject
// the exact excess into ConnRejectedActive (zero CPS rejects), and return to 0
// once every connection closes.
func TestConnController_ActiveCapConcurrencySplit(t *testing.T) {
	const (
		capLimit      = 1024
		totalAttempts = 1500
	)
	stats := new(shaperStats)
	ctrl := newConnController(&RateLimitConfig{
		MaxActiveConnections: capLimit,
		MaxNewCPS:            0, // unlimited CPS
	}, stats, nil)

	var (
		wg         sync.WaitGroup
		mu         sync.Mutex
		releases   []func()
		peakActive atomic.Int64
		admitted   atomic.Int64
		rejected   atomic.Int64
		start      = make(chan struct{})
	)

	for i := 0; i < totalAttempts; i++ {
		proto := connProtoTCP
		if i%2 == 1 {
			proto = connProtoUDP
		}
		wg.Add(1)
		go func(p connProtocol) {
			defer wg.Done()
			<-start
			rel, ok := ctrl.admit(p)
			if !ok {
				rejected.Add(1)
				return
			}
			cur := ctrl.activeCount()
			for {
				prev := peakActive.Load()
				if cur <= prev || peakActive.CompareAndSwap(prev, cur) {
					break
				}
			}
			admitted.Add(1)
			mu.Lock()
			releases = append(releases, rel)
			mu.Unlock()
		}(proto)
	}

	close(start)
	wg.Wait()

	if peak := peakActive.Load(); peak > capLimit {
		t.Fatalf("peak active connections = %d, exceeded cap %d", peak, capLimit)
	}
	if got := admitted.Load(); got != capLimit {
		t.Fatalf("admitted = %d, want %d", got, capLimit)
	}
	if got := rejected.Load(); got != totalAttempts-capLimit {
		t.Fatalf("rejected = %d, want %d", got, totalAttempts-capLimit)
	}

	snap := stats.snapshot()
	if snap.ActiveTcpConnections+snap.ActiveUdpFlows != capLimit {
		t.Fatalf("ActiveTcp (%d) + ActiveUdp (%d) = %d, want %d",
			snap.ActiveTcpConnections, snap.ActiveUdpFlows, snap.ActiveTcpConnections+snap.ActiveUdpFlows, capLimit)
	}
	if snap.ConnRejectedActive != totalAttempts-capLimit {
		t.Fatalf("ConnRejectedActive = %d, want %d", snap.ConnRejectedActive, totalAttempts-capLimit)
	}
	if snap.ConnRejectedCps != 0 {
		t.Fatalf("ConnRejectedCps = %d, want 0", snap.ConnRejectedCps)
	}

	// Release all (including double-release idempotency check).
	for _, rel := range releases {
		rel()
		rel()
	}

	if got := ctrl.activeCount(); got != 0 {
		t.Fatalf("activeCount after release = %d, want 0", got)
	}
	snap = stats.snapshot()
	if snap.ActiveTcpConnections != 0 || snap.ActiveUdpFlows != 0 {
		t.Fatalf("protocol active gauges after release = tcp:%d udp:%d, want 0/0",
			snap.ActiveTcpConnections, snap.ActiveUdpFlows)
	}
}

// Split CPS Test (§7.1): 100 CPS, 64 refillable burst, high active cap.
// Only initial 64 tokens are admitted immediately (never 65,549!), excess goes
// to ConnRejectedCps without overdraft debt, and ~100/s are admitted over time.
func TestConnController_CPSSplitAndNonOverdraftable(t *testing.T) {
	clk := newFakeClock()
	stats := new(shaperStats)
	ctrl := newConnController(&RateLimitConfig{
		MaxActiveConnections: 10_000,
		MaxNewCPS:            100,
		CPSBurst:             64,
	}, stats, clk.now)

	// Burst of 200 attempts at t=0: strictly 64 admitted, 136 rejected.
	admittedBurst := 0
	for i := 0; i < 200; i++ {
		if rel, ok := ctrl.admit(connProtoTCP); ok {
			admittedBurst++
			rel()
		}
	}
	if admittedBurst != 64 {
		t.Fatalf("initial burst admitted = %d, want 64 (never 65549)", admittedBurst)
	}
	if got := ctrl.activeCount(); got != 0 {
		t.Fatalf("activeCount after immediate release = %d, want 0", got)
	}
	snap := stats.snapshot()
	if snap.ConnRejectedCps != 136 {
		t.Fatalf("ConnRejectedCps = %d, want 136", snap.ConnRejectedCps)
	}
	if snap.ConnRejectedActive != 0 {
		t.Fatalf("ConnRejectedActive = %d, want 0", snap.ConnRejectedActive)
	}

	// Non-overdraftable check: 136 rejected calls must NOT have created negative
	// token debt. Advancing exactly 10ms (1/100s) must immediately yield 1 token.
	clk.advance(10 * time.Millisecond)
	rel, ok := ctrl.admit(connProtoUDP)
	if !ok {
		t.Fatal("expected 1 token after 10ms (bucket must not overdraft on rejection)")
	}
	rel()

	// Sustained rate check: over the next 1s in 10ms ticks, 100 attempts succeed
	// and extra attempts in each tick are rejected.
	sustainedAdmitted := 0
	for tick := 0; tick < 100; tick++ {
		clk.advance(10 * time.Millisecond)
		for attempt := 0; attempt < 3; attempt++ {
			if r, admitted := ctrl.admit(connProtoTCP); admitted {
				sustainedAdmitted++
				r()
			}
		}
	}
	if sustainedAdmitted != 100 {
		t.Fatalf("sustained 1s admitted = %d, want 100", sustainedAdmitted)
	}

	// Long idle refills up to CPSBurst (64), never above.
	clk.advance(10 * time.Second)
	refilled := 0
	for i := 0; i < 100; i++ {
		if r, admitted := ctrl.admit(connProtoTCP); admitted {
			refilled++
			r()
		}
	}
	if refilled != 64 {
		t.Fatalf("post-idle burst admitted = %d, want 64 (refillable capacity)", refilled)
	}
}

// Strict §5.2 admission order: active slot is checked first; CPS rejection
// must immediately roll back the acquired active slot.
func TestConnController_StrictAdmissionOrderAndCPSRollback(t *testing.T) {
	clk := newFakeClock()
	stats := new(shaperStats)
	ctrl := newConnController(&RateLimitConfig{
		MaxActiveConnections: 2,
		MaxNewCPS:            10,
		CPSBurst:             1,
	}, stats, clk.now)

	// 1st attempt: active 0->1, CPS 1->0 -> admitted.
	rel1, ok := ctrl.admit(connProtoTCP)
	if !ok {
		t.Fatal("1st attempt should be admitted")
	}

	// 2nd attempt: active 1->2 succeeds, CPS fails -> MUST roll back active 2->1
	// and increment ConnRejectedCps (not ConnRejectedActive).
	if _, ok := ctrl.admit(connProtoUDP); ok {
		t.Fatal("2nd attempt should be rejected by CPS")
	}
	if got := ctrl.activeCount(); got != 1 {
		t.Fatalf("activeCount after CPS rejection = %d, want 1 (slot must roll back)", got)
	}
	snap := stats.snapshot()
	if snap.ConnRejectedCps != 1 || snap.ConnRejectedActive != 0 {
		t.Fatalf("after CPS reject: active_rej=%d cps_rej=%d, want 0/1",
			snap.ConnRejectedActive, snap.ConnRejectedCps)
	}

	// Advance 100ms for 1 CPS token; 3rd attempt fills active 1->2.
	clk.advance(100 * time.Millisecond)
	rel2, ok := ctrl.admit(connProtoUDP)
	if !ok {
		t.Fatal("3rd attempt should be admitted after CPS refill")
	}

	// Now active is 2/2 AND CPS is 0/1. Active cap MUST reject first (§5.2).
	if _, ok := ctrl.admit(connProtoTCP); ok {
		t.Fatal("4th attempt should be rejected by active cap")
	}
	snap = stats.snapshot()
	if snap.ConnRejectedActive != 1 || snap.ConnRejectedCps != 1 {
		t.Fatalf("when both full: active_rej=%d cps_rej=%d, want 1/1 (active checked first)",
			snap.ConnRejectedActive, snap.ConnRejectedCps)
	}

	rel1()
	rel2()
	if got := ctrl.activeCount(); got != 0 {
		t.Fatalf("activeCount after releases = %d, want 0", got)
	}
}

func waitForCondition(t *testing.T, timeout time.Duration, check func() bool, desc string) {
	t.Helper()
	deadline := time.Now().Add(timeout)
	for time.Now().Before(deadline) {
		if check() {
			return
		}
		time.Sleep(5 * time.Millisecond)
	}
	t.Fatalf("timed out waiting for %s", desc)
}

// End-to-end TCP active cap + CPS + /stats integration through real gVisor stack.
func TestTCPConnectionCapAndStatsIntegration(t *testing.T) {
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatalf("listen tcp: %v", err)
	}
	defer ln.Close()
	port := uint16(ln.Addr().(*net.TCPAddr).Port)

	var serverConnsMu sync.Mutex
	var serverConns []net.Conn
	defer func() {
		serverConnsMu.Lock()
		for _, c := range serverConns {
			_ = c.Close()
		}
		serverConnsMu.Unlock()
	}()
	go func() {
		for {
			c, err := ln.Accept()
			if err != nil {
				return
			}
			serverConnsMu.Lock()
			serverConns = append(serverConns, c)
			serverConnsMu.Unlock()
			go func(conn net.Conn) {
				_, _ = io.Copy(io.Discard, conn)
			}(c)
		}
	}()

	cfg := testGvproxyConfig()
	cfg.RateLimit = &RateLimitConfig{
		MaxActiveConnections: 2,
	}
	tap := startNetworkWith(t, cfg)
	guestDial := startGuestStack(t, tap, cfg)

	c1, err := guestDial(unlistedIP, port)
	if err != nil {
		t.Fatalf("dial 1: %v", err)
	}
	c2, err := guestDial(unlistedIP, port)
	if err != nil {
		t.Fatalf("dial 2: %v", err)
	}

	waitForCondition(t, 2*time.Second, func() bool {
		return tap.shaperStats.snapshot().ActiveTcpConnections == 2
	}, "ActiveTcpConnections == 2")

	// 3rd concurrent TCP connection must be rejected with RST and counted.
	if c3, err := guestDial(unlistedIP, port); err == nil {
		_ = c3.Close()
		t.Fatal("3rd TCP connection succeeded despite MaxActiveConnections=2")
	}
	waitForCondition(t, 2*time.Second, func() bool {
		return tap.shaperStats.snapshot().ConnRejectedActive >= 1
	}, "ConnRejectedActive >= 1")

	// Close both active connections -> active gauge returns to 0 and a new
	// connection succeeds.
	_ = c1.Close()
	_ = c2.Close()
	waitForCondition(t, 2*time.Second, func() bool {
		s := tap.shaperStats.snapshot()
		return s.ActiveTcpConnections == 0 && tap.connCtrl.activeCount() == 0
	}, "ActiveTcpConnections == 0 after close")

	c4, err := guestDial(unlistedIP, port)
	if err != nil {
		t.Fatalf("dial 4 after release: %v", err)
	}
	_ = c4.Close()
	waitForCondition(t, 2*time.Second, func() bool {
		return tap.connCtrl.activeCount() == 0
	}, "activeCount == 0 after 4th close")

	finalStats := tap.shaperStats.snapshot()
	if finalStats.ActiveTcpConnections != 0 || finalStats.ConnRejectedActive < 1 {
		t.Fatalf("unexpected final Shaper snapshot: %+v", finalStats)
	}
}

// End-to-end TCP dial-failure rollback: when upstream dial fails, the acquired
// active slot must immediately return to 0.
func TestTCPDialFailureReleasesActiveSlot(t *testing.T) {
	cfg := testGvproxyConfig()
	cfg.RateLimit = &RateLimitConfig{MaxActiveConnections: 2}
	tap := startNetworkWithSeams(t, cfg, networkSeams{
		dial: func(context.Context, string, string) (net.Conn, error) {
			return nil, errors.New("simulated upstream dial refusal")
		},
	})
	guestDial := startGuestStack(t, tap, cfg)

	if conn, err := guestDial(unlistedIP, 9999); err == nil {
		_ = conn.Close()
		t.Fatal("expected dial failure")
	}
	waitForCondition(t, 2*time.Second, func() bool {
		s := tap.shaperStats.snapshot()
		return s.ActiveTcpConnections == 0 && tap.connCtrl.activeCount() == 0
	}, "activeCount == 0 after dial failure")
}

// UDP active flow survival + random-port flood + cleanup to 0.
func TestUDPActiveFlowSurvivalAndRandomPortFlood(t *testing.T) {
	srv, err := net.ListenPacket("udp4", "127.0.0.1:0")
	if err != nil {
		t.Fatalf("listen udp: %v", err)
	}
	defer srv.Close()
	dstPort := uint16(srv.LocalAddr().(*net.UDPAddr).Port)

	received := make(chan string, 64)
	go func() {
		buf := make([]byte, 2048)
		for {
			n, addr, err := srv.ReadFrom(buf)
			if err != nil {
				return
			}
			msg := string(buf[:n])
			received <- msg
			_, _ = srv.WriteTo([]byte("echo:"+msg), addr)
		}
	}()

	cfg := testGvproxyConfig()
	cfg.RateLimit = &RateLimitConfig{
		MaxActiveConnections: 2,
		MaxNewCPS:            2,
		CPSBurst:             2,
	}
	clk := newFakeClock()
	tap := startNetworkWithSeams(t, cfg, networkSeams{now: clk.now})

	// Helper to build a UDP Ethernet frame from a custom guest source port.
	sendUDP := func(srcPort uint16, payload string) {
		frame := udpFrame(t, unlistedIP, dstPort, []byte(payload))
		// Patch UDP source port (Ethernet 14 + IPv4 20 = offset 34) and clear UDP checksum (optional in IPv4).
		frame[14+20] = byte(srcPort >> 8)
		frame[14+20+1] = byte(srcPort)
		frame[14+20+6] = 0
		frame[14+20+7] = 0
		tap.send(t, frame)
	}

	// Open 2 legitimate UDP flows (saturating both active cap=2 and CPS burst=2).
	sendUDP(40001, "flow1-pkt1")
	sendUDP(40002, "flow2-pkt1")

	got := map[string]bool{}
	for len(got) < 2 {
		select {
		case msg := <-received:
			got[msg] = true
		case <-time.After(2 * time.Second):
			t.Fatalf("timed out waiting for initial 2 UDP flows, got %v", got)
		}
	}

	waitForCondition(t, 2*time.Second, func() bool {
		return tap.shaperStats.snapshot().ActiveUdpFlows == 2
	}, "ActiveUdpFlows == 2")

	// Active flow survival: sending additional datagrams on the existing 4-tuple
	// MUST continue to succeed even while active cap and CPS are saturated!
	sendUDP(40001, "flow1-pkt2")
	select {
	case msg := <-received:
		if msg != "flow1-pkt2" {
			t.Fatalf("received %q, want flow1-pkt2", msg)
		}
	case <-time.After(2 * time.Second):
		t.Fatal("existing active UDP flow was dropped when caps were saturated")
	}

	// Random-port flood: 20 new source ports must all be rejected silently and
	// counted in ConnRejectedActive without exceeding cap=2.
	for i := 0; i < 20; i++ {
		sendUDP(uint16(41000+i), fmt.Sprintf("flood-%d", i))
	}
	waitForCondition(t, 2*time.Second, func() bool {
		return tap.shaperStats.snapshot().ConnRejectedActive >= 20
	}, "ConnRejectedActive >= 20 during UDP random-port flood")

	snap := tap.shaperStats.snapshot()
	if snap.ActiveUdpFlows > 2 {
		t.Fatalf("ActiveUdpFlows = %d during flood, want <= 2", snap.ActiveUdpFlows)
	}
	// None of the flooded packets may reach the upstream UDP server.
	select {
	case unexpected := <-received:
		t.Fatalf("flooded UDP packet leaked upstream: %q", unexpected)
	case <-time.After(100 * time.Millisecond):
	}
}

// Verify UDP CreateEndpoint failure rolls back the acquired active slot to 0.
func TestUDPCreateEndpointFailureRollsBackActiveSlot(t *testing.T) {
	s := stack.New(stack.Options{
		NetworkProtocols:   []stack.NetworkProtocolFactory{ipv4.NewProtocol},
		TransportProtocols: []stack.TransportProtocolFactory{udp.NewProtocol},
	})
	defer s.Close()
	// Deliberately create NO NIC and NO protocol address so CreateEndpoint's
	// ep.net.Bind/Connect fails immediately with an error.

	stats := new(shaperStats)
	ctrl := newConnController(&RateLimitConfig{MaxActiveConnections: 4}, stats, nil)
	fwd := &nativeUDPForwarder{ctx: t.Context()}

	// Build a minimal IPv4+UDP packet buffer.
	raw := udpFrame(t, unlistedIP, 5353, []byte("ping"))[header.EthernetMinimumSize:]
	pkt := stack.NewPacketBuffer(stack.PacketBufferOptions{
		Payload: buffer.MakeWithData(raw),
	})
	pkt.NetworkProtocolNumber = ipv4.ProtocolNumber
	pkt.NICID = 1
	ipHdrLen := int(header.IPv4(raw).HeaderLength())
	pkt.NetworkHeader().Consume(ipHdrLen)
	pkt.TransportHeader().Consume(header.UDPMinimumSize)

	id := stack.TransportEndpointID{
		LocalPort:     5353,
		LocalAddress:  tcpip.AddrFrom4Slice(net.ParseIP(unlistedIP).To4()),
		RemotePort:    45000,
		RemoteAddress: tcpip.AddrFrom4Slice(net.ParseIP("192.168.127.2").To4()),
	}

	fwd.forward(s, id, pkt, egressTarget{}, func(context.Context, egressTarget) (net.Conn, error) {
		return nil, errors.New("should not dial when CreateEndpoint fails")
	}, ctrl)
	pkt.DecRef()

	if got := ctrl.activeCount(); got != 0 {
		t.Fatalf("activeCount after CreateEndpoint failure = %d, want 0", got)
	}
	if got := stats.snapshot().ActiveUdpFlows; got != 0 {
		t.Fatalf("ActiveUdpFlows after CreateEndpoint failure = %d, want 0", got)
	}
}

// trackingConn wraps a net.Conn to signal when Close() is called so tests can
// prove upstreamTransport.CloseIdleConnections() actually closed idle sockets.
type trackingConn struct {
	net.Conn
	closed    atomic.Bool
	closeOnce sync.Once
	closedCh  chan struct{}
}

func newTrackingConn(c net.Conn) *trackingConn {
	return &trackingConn{Conn: c, closedCh: make(chan struct{})}
}

func (c *trackingConn) Close() error {
	c.closeOnce.Do(func() {
		c.closed.Store(true)
		close(c.closedCh)
	})
	return c.Conn.Close()
}

// Verify HTTP/1.1 MITM keep-alive close returns from mitmAndForward, releases
// the active connection slot to 0, and closes idle upstream connections.
func TestMitmProxy_HTTP1_KeepAliveCloseReleasesSlotAndIdleUpstream(t *testing.T) {
	ca := newTestCA(t)
	secrets := testSecrets()

	var reqCount atomic.Int32
	upstreamAddr, cleanup := startTestUpstream(t, func(w http.ResponseWriter, r *http.Request) {
		reqCount.Add(1)
		w.Header().Set("Connection", "keep-alive")
		w.WriteHeader(http.StatusOK)
		_, _ = w.Write([]byte("ok"))
	})
	defer cleanup()

	stats := new(shaperStats)
	ctrl := newConnController(&RateLimitConfig{MaxActiveConnections: 1}, stats, nil)

	var (
		upstreamMu    sync.Mutex
		upstreamConns []*trackingConn
	)
	trackedDial := func(ctx context.Context) (net.Conn, error) {
		raw, err := (&net.Dialer{}).DialContext(ctx, "tcp", upstreamAddr)
		if err != nil {
			return nil, err
		}
		tc := newTrackingConn(raw)
		upstreamMu.Lock()
		upstreamConns = append(upstreamConns, tc)
		upstreamMu.Unlock()
		return tc, nil
	}

	guestPipe, proxyPipe := net.Pipe()
	mitmDone := make(chan struct{})
	releaseConn, ok := ctrl.admit(connProtoTCP)
	if !ok {
		t.Fatal("admit failed")
	}
	go func() {
		defer close(mitmDone)
		defer releaseConn()
		mitmAndForward(proxyPipe, "api.example.com", trackedDial, ca, secrets, &tls.Config{InsecureSkipVerify: true})
	}()

	caPool, err := ca.CACertPool()
	if err != nil {
		t.Fatal(err)
	}
	tlsClient := tls.Client(guestPipe, &tls.Config{
		ServerName: "api.example.com",
		RootCAs:    caPool,
		NextProtos: []string{"http/1.1"},
	})
	if err := tlsClient.Handshake(); err != nil {
		t.Fatalf("client TLS handshake: %v", err)
	}

	// Send 2 keep-alive HTTP/1.1 requests over the single MITM connection.
	tr := &http.Transport{
		DialTLSContext: func(context.Context, string, string) (net.Conn, error) {
			return tlsClient, nil
		},
	}
	client := &http.Client{Transport: tr, Timeout: 5 * time.Second}
	for i := 0; i < 2; i++ {
		resp, err := client.Get("https://api.example.com/ping")
		if err != nil {
			t.Fatalf("request %d failed: %v", i+1, err)
		}
		_, _ = io.ReadAll(resp.Body)
		_ = resp.Body.Close()
		if resp.StatusCode != http.StatusOK {
			t.Fatalf("request %d status = %d, want 200", i+1, resp.StatusCode)
		}
	}
	if reqCount.Load() != 2 {
		t.Fatalf("upstream reqCount = %d, want 2", reqCount.Load())
	}

	// Active slot must still be held while the keep-alive conn is open.
	if got := stats.snapshot().ActiveTcpConnections; got != 1 {
		t.Fatalf("ActiveTcpConnections while open = %d, want 1", got)
	}

	// Close the client side: mitmAndForward MUST exit promptly (not hang in Accept).
	tr.CloseIdleConnections()
	_ = tlsClient.Close()

	select {
	case <-mitmDone:
	case <-time.After(3 * time.Second):
		t.Fatal("mitmAndForward hung after HTTP/1.1 keep-alive connection closed")
	}

	if got := ctrl.activeCount(); got != 0 {
		t.Fatalf("activeCount after HTTP/1.1 MITM close = %d, want 0", got)
	}
	if got := stats.snapshot().ActiveTcpConnections; got != 0 {
		t.Fatalf("ActiveTcpConnections after HTTP/1.1 MITM close = %d, want 0", got)
	}

	upstreamMu.Lock()
	conns := append([]*trackingConn(nil), upstreamConns...)
	upstreamMu.Unlock()
	if len(conns) == 0 {
		t.Fatal("expected at least 1 upstream connection")
	}
	for i, c := range conns {
		select {
		case <-c.closedCh:
		case <-time.After(2 * time.Second):
			t.Fatalf("idle upstream connection #%d was NOT closed after mitmAndForward exited", i)
		}
	}
}

// Verify HTTP/2 MITM close returns, releases the active slot, and closes idle upstream connections.
func TestMitmProxy_HTTP2_CloseReleasesSlotAndIdleUpstream(t *testing.T) {
	ca := newTestCA(t)
	secrets := testSecrets()

	upstreamAddr, cleanup := startTestUpstream(t, func(w http.ResponseWriter, r *http.Request) {
		w.WriteHeader(http.StatusOK)
		_, _ = w.Write([]byte("h2-ok"))
	})
	defer cleanup()

	stats := new(shaperStats)
	ctrl := newConnController(&RateLimitConfig{MaxActiveConnections: 1}, stats, nil)

	var (
		upstreamMu    sync.Mutex
		upstreamConns []*trackingConn
	)
	trackedDial := func(ctx context.Context) (net.Conn, error) {
		raw, err := (&net.Dialer{}).DialContext(ctx, "tcp", upstreamAddr)
		if err != nil {
			return nil, err
		}
		tc := newTrackingConn(raw)
		upstreamMu.Lock()
		upstreamConns = append(upstreamConns, tc)
		upstreamMu.Unlock()
		return tc, nil
	}

	guestPipe, proxyPipe := net.Pipe()
	mitmDone := make(chan struct{})
	releaseConn, ok := ctrl.admit(connProtoTCP)
	if !ok {
		t.Fatal("admit failed")
	}
	go func() {
		defer close(mitmDone)
		defer releaseConn()
		mitmAndForward(proxyPipe, "api.example.com", trackedDial, ca, secrets, &tls.Config{InsecureSkipVerify: true})
	}()

	caPool, err := ca.CACertPool()
	if err != nil {
		t.Fatal(err)
	}
	tlsCfg := &tls.Config{
		ServerName: "api.example.com",
		RootCAs:    caPool,
		NextProtos: []string{"h2", "http/1.1"},
	}
	tlsClient := tls.Client(guestPipe, tlsCfg)
	if err := tlsClient.Handshake(); err != nil {
		t.Fatalf("client H2 TLS handshake: %v", err)
	}
	if proto := tlsClient.ConnectionState().NegotiatedProtocol; proto != "h2" {
		t.Fatalf("negotiated proto = %q, want h2", proto)
	}

	tr := &http2.Transport{
		DialTLSContext: func(context.Context, string, string, *tls.Config) (net.Conn, error) {
			return tlsClient, nil
		},
		TLSClientConfig: tlsCfg,
	}
	client := &http.Client{Transport: tr, Timeout: 5 * time.Second}
	resp, err := client.Get("https://api.example.com/h2")
	if err != nil {
		t.Fatalf("H2 request failed: %v", err)
	}
	_, _ = io.ReadAll(resp.Body)
	_ = resp.Body.Close()

	tr.CloseIdleConnections()
	_ = tlsClient.Close()

	select {
	case <-mitmDone:
	case <-time.After(3 * time.Second):
		t.Fatal("mitmAndForward hung after HTTP/2 connection closed")
	}
	if got := ctrl.activeCount(); got != 0 {
		t.Fatalf("activeCount after H2 close = %d, want 0", got)
	}
	upstreamMu.Lock()
	conns := append([]*trackingConn(nil), upstreamConns...)
	upstreamMu.Unlock()
	for i, c := range conns {
		select {
		case <-c.closedCh:
		case <-time.After(2 * time.Second):
			t.Fatalf("idle upstream H2 connection #%d was NOT closed", i)
		}
	}
}

// Verify TLS handshake failure and upstream dial failure release the active slot cleanly.
func TestMitmProxy_TLSHandshakeAndDialFailuresReleaseSlot(t *testing.T) {
	ca := newTestCA(t)
	secrets := testSecrets()

	t.Run("TLS handshake failure", func(t *testing.T) {
		stats := new(shaperStats)
		ctrl := newConnController(&RateLimitConfig{MaxActiveConnections: 1}, stats, nil)
		guestPipe, proxyPipe := net.Pipe()
		mitmDone := make(chan struct{})
		releaseConn, ok := ctrl.admit(connProtoTCP)
		if !ok {
			t.Fatal("admit failed")
		}
		go func() {
			defer close(mitmDone)
			defer releaseConn()
			mitmAndForward(proxyPipe, "api.example.com", func(context.Context) (net.Conn, error) {
				return nil, errors.New("should not dial")
			}, ca, secrets)
		}()

		// Send invalid non-TLS bytes and close.
		_, _ = guestPipe.Write([]byte("NOT A TLS CLIENT HELLO\r\n"))
		_ = guestPipe.Close()

		select {
		case <-mitmDone:
		case <-time.After(3 * time.Second):
			t.Fatal("mitmAndForward hung after TLS handshake failure")
		}
		if got := ctrl.activeCount(); got != 0 {
			t.Fatalf("activeCount = %d, want 0", got)
		}
	})

	t.Run("upstream dial failure", func(t *testing.T) {
		stats := new(shaperStats)
		ctrl := newConnController(&RateLimitConfig{MaxActiveConnections: 1}, stats, nil)
		guestPipe, proxyPipe := net.Pipe()
		mitmDone := make(chan struct{})
		releaseConn, ok := ctrl.admit(connProtoTCP)
		if !ok {
			t.Fatal("admit failed")
		}
		go func() {
			defer close(mitmDone)
			defer releaseConn()
			mitmAndForward(proxyPipe, "api.example.com", func(context.Context) (net.Conn, error) {
				return nil, errors.New("simulated upstream dial failure")
			}, ca, secrets)
		}()

		caPool, err := ca.CACertPool()
		if err != nil {
			t.Fatal(err)
		}
		tlsClient := tls.Client(guestPipe, &tls.Config{
			ServerName: "api.example.com",
			RootCAs:    caPool,
			NextProtos: []string{"http/1.1"},
		})
		if err := tlsClient.Handshake(); err != nil {
			t.Fatalf("handshake failed: %v", err)
		}
		tr := &http.Transport{
			DialTLSContext: func(context.Context, string, string) (net.Conn, error) {
				return tlsClient, nil
			},
		}
		client := &http.Client{Transport: tr, Timeout: 5 * time.Second}
		resp, err := client.Get("https://api.example.com/fail")
		if err != nil {
			t.Fatalf("expected 502 response, got error: %v", err)
		}
		_, _ = io.ReadAll(resp.Body)
		_ = resp.Body.Close()
		if resp.StatusCode != http.StatusBadGateway {
			t.Fatalf("status = %d, want 502", resp.StatusCode)
		}
		tr.CloseIdleConnections()
		_ = tlsClient.Close()

		select {
		case <-mitmDone:
		case <-time.After(3 * time.Second):
			t.Fatal("mitmAndForward hung after upstream dial failure")
		}
		if got := ctrl.activeCount(); got != 0 {
			t.Fatalf("activeCount = %d, want 0", got)
		}
	})
}

// Verify managed UDP path enforces connController admission and releases slots on seal.
func TestManagedUDP_EnforcesConnControllerAndReleasesOnSeal(t *testing.T) {
	srv, err := net.ListenPacket("udp4", "127.0.0.1:0")
	if err != nil {
		t.Fatalf("listen udp: %v", err)
	}
	defer srv.Close()
	dstPort := uint16(srv.LocalAddr().(*net.UDPAddr).Port)

	received := make(chan string, 16)
	go func() {
		buf := make([]byte, 1024)
		for {
			n, _, err := srv.ReadFrom(buf)
			if err != nil {
				return
			}
			received <- string(buf[:n])
		}
	}()

	cfg := testGvproxyConfig()
	cfg.RateLimit = &RateLimitConfig{MaxActiveConnections: 1}
	var managed *managedUDP
	tap := startNetworkWithSeams(t, cfg, networkSeams{
		beforeAttach: func(ctx context.Context, policy *outboundPolicyController) {
			nat := natTable(policy.config)
			var natLock sync.Mutex
			managed = newManagedUDP(ctx, policy.stack, nat, &natLock, func(ctx context.Context, target egressTarget) (net.Conn, error) {
				return (&net.Dialer{}).DialContext(ctx, "udp", target.address())
			}, 0, policy.connCtrl)
			snap := *policy.active.Load()
			snap.recoveryGate = &recoveryGate{recoveryGateID: recoveryGateID{Generation: "gen-1", Epoch: "ep-1"}}
			snap.udpRelay = managed
			snap.state = "confirmed"
			policy.active.Store(&snap)
		},
	})

	sendUDP := func(srcPort uint16, payload string) {
		frame := udpFrame(t, unlistedIP, dstPort, []byte(payload))
		frame[14+20] = byte(srcPort >> 8)
		frame[14+20+1] = byte(srcPort)
		frame[14+20+6] = 0
		frame[14+20+7] = 0
		tap.send(t, frame)
	}

	sendUDP(42001, "managed-1")
	select {
	case msg := <-received:
		if msg != "managed-1" {
			t.Fatalf("got %q, want managed-1", msg)
		}
	case <-time.After(2 * time.Second):
		t.Fatal("timed out waiting for managed UDP packet")
	}

	waitForCondition(t, 2*time.Second, func() bool {
		return tap.shaperStats.snapshot().ActiveUdpFlows == 1
	}, "managed ActiveUdpFlows == 1")

	// Second distinct flow must be rejected by active cap=1.
	sendUDP(42002, "managed-2-rejected")
	waitForCondition(t, 2*time.Second, func() bool {
		return tap.shaperStats.snapshot().ConnRejectedActive >= 1
	}, "managed ConnRejectedActive >= 1")

	// Sealing managed UDP tears down the flow and returns active count to 0.
	managed.seal()
	select {
	case <-managed.generation.drained:
	case <-time.After(2 * time.Second):
		t.Fatal("managed UDP generation did not drain after seal")
	}
	if got := tap.connCtrl.activeCount(); got != 0 {
		t.Fatalf("activeCount after managed seal = %d, want 0", got)
	}
	if got := tap.shaperStats.snapshot().ActiveUdpFlows; got != 0 {
		t.Fatalf("ActiveUdpFlows after managed seal = %d, want 0", got)
	}
}

// Verify /stats JSON carries all 4 Phase 2 counters cleanly alongside Phase 1 counters.
func TestStatsHandlerEmitsPhase2ConnectionFields(t *testing.T) {
	stats := new(shaperStats)
	stats.activeTcpConnections.Store(3)
	stats.activeUdpFlows.Store(2)
	stats.connRejectedActive.Store(7)
	stats.connRejectedCps.Store(11)

	upstream := http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		_, _ = w.Write([]byte(`{"BytesSent":10,"BytesReceived":20,"TCP":{"CurrentEstablished":3}}`))
	})

	req := httptest.NewRequest(http.MethodGet, "/stats", nil)
	rec := httptest.NewRecorder()
	statsHandler(upstream, stats).ServeHTTP(rec, req)

	if rec.Code != http.StatusOK {
		t.Fatalf("status = %d, want 200", rec.Code)
	}
	var parsed map[string]json.RawMessage
	if err := json.Unmarshal(rec.Body.Bytes(), &parsed); err != nil {
		t.Fatalf("unmarshal: %v", err)
	}
	var snap shaperSnapshot
	if err := json.Unmarshal(parsed["Shaper"], &snap); err != nil {
		t.Fatalf("unmarshal Shaper: %v", err)
	}
	if snap.ActiveTcpConnections != 3 || snap.ActiveUdpFlows != 2 ||
		snap.ConnRejectedActive != 7 || snap.ConnRejectedCps != 11 {
		t.Fatalf("unexpected Phase 2 snapshot: %+v", snap)
	}
}
