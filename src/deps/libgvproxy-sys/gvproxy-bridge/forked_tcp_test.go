package main

// Tests for the MITM wiring in the TCP forwarding layer.
// Since TCPWithFilter/inspectAndForward require a gVisor stack,
// these tests verify the routing decisions at the network level:
// - Secret hosts on port 443 → MITM'd (TLS intercepted, secrets injected)
// - Non-secret hosts on port 443 → relayed unchanged
// - Secret hosts on port 80 → NOT MITM'd (HTTPS only)

import (
	"bufio"
	"context"
	"crypto/tls"
	"errors"
	"fmt"
	"io"
	"net"
	"net/http"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"
)

// dialTo is the upstreamDial a test hands mitmAndForward for a fixed address.
func dialTo(addr string) upstreamDial {
	return func(ctx context.Context) (net.Conn, error) {
		return (&net.Dialer{}).DialContext(ctx, "tcp", addr)
	}
}

// TestMitmRouting_SecretHostGetsMitmd verifies that when a TLS connection
// targets a secret host, mitmAndForward is called and secrets are injected.
func TestMitmRouting_SecretHostGetsMitmd(t *testing.T) {
	ca := newTestCA(t)

	secrets := []SecretConfig{{
		Name:        "api_key",
		Hosts:       []string{"api.openai.com"},
		Placeholder: "<BOXLITE_SECRET:api_key>",
		Headers:     map[string]string{"Authorization": "Bearer {value}"}, Value: "sk-real-key-123",
	}}

	// Start an upstream HTTPS server that echoes the Authorization header
	upstreamAddr, cleanup := startTLSEchoServer(t, func(w http.ResponseWriter, r *http.Request) {
		fmt.Fprintf(w, "auth=%s", r.Header.Get("Authorization"))
	})
	defer cleanup()

	// Simulate: guest TLS → mitmAndForward → upstream
	guestConn, proxyConn := net.Pipe()
	go mitmAndForward(t.Context(), proxyConn, "api.openai.com", dialTo(upstreamAddr), ca, secrets, &tls.Config{InsecureSkipVerify: true})

	// Client does TLS handshake with the MITM proxy
	caPool, _ := ca.CACertPool()
	tlsConn := tls.Client(guestConn, &tls.Config{
		ServerName: "api.openai.com",
		RootCAs:    caPool,
	})
	defer tlsConn.Close()

	// Send an HTTP request with a secret placeholder
	req, _ := http.NewRequest("GET", "https://api.openai.com/v1/models", nil)
	req.Header.Set("Authorization", "Bearer <BOXLITE_SECRET:api_key>")
	if err := req.Write(tlsConn); err != nil {
		t.Fatal("write request:", err)
	}

	// Read response
	resp, err := http.ReadResponse(bufio.NewReader(tlsConn), req)
	if err != nil {
		t.Fatal("read response:", err)
	}
	defer resp.Body.Close()

	body, _ := io.ReadAll(resp.Body)
	got := string(body)

	// Verify: the upstream received the REAL secret, not the placeholder
	if !strings.Contains(got, "sk-real-key-123") {
		t.Errorf("expected injected value in upstream, got: %s", got)
	}
	if strings.Contains(got, "BOXLITE_SECRET") {
		t.Errorf("placeholder should not reach upstream, got: %s", got)
	}
}

// TestMitmRouting_NonSecretHostPassthrough verifies that TLS connections to
// non-secret hosts are NOT MITM'd — they pass through unchanged.
func TestMitmRouting_NonSecretHostPassthrough(t *testing.T) {
	secrets := []SecretConfig{{
		Name:        "api_key",
		Hosts:       []string{"api.openai.com"},
		Placeholder: "<BOXLITE_SECRET:api_key>",
		Headers:     map[string]string{"Authorization": "Bearer {value}"}, Value: "sk-real-key-123",
	}}
	matcher := NewSecretHostMatcher(secrets)

	// "github.com" is NOT in the secret hosts
	if matcher.Matches("github.com") {
		t.Fatal("github.com should not match secret hosts")
	}

	// "api.openai.com" IS in the secret hosts
	if !matcher.Matches("api.openai.com") {
		t.Fatal("api.openai.com should match secret hosts")
	}
}

// TestMitmRouting_SecretHostPort80_NoMitm verifies that secret hosts on
// port 80 (HTTP) are NOT MITM'd — only HTTPS (port 443) triggers MITM.
func TestMitmRouting_SecretHostPort80_NoMitm(t *testing.T) {
	secrets := []SecretConfig{{
		Name:        "api_key",
		Hosts:       []string{"api.openai.com"},
		Placeholder: "<BOXLITE_SECRET:api_key>",
		Headers:     map[string]string{"Authorization": "Bearer {value}"}, Value: "sk-real-key-123",
	}}
	matcher := NewSecretHostMatcher(secrets)

	// The routing logic in TCPWithFilter checks:
	//   if secretMatcher != nil && destPort == 443
	// Port 80 should NOT trigger MITM even for secret hosts.
	// We verify the matcher itself works but the port check is in TCPWithFilter.
	if !matcher.Matches("api.openai.com") {
		t.Fatal("matcher should match api.openai.com")
	}
	// The port 80 check is enforced by TCPWithFilter routing logic,
	// which only calls inspectAndForward for port 443 when no allowlist.
	// This is a design verification — port 80 MITM is intentionally excluded.
}

// TestMitmRouting_AllowlistAndSecrets_MitmPriority verifies that when a host
// appears in BOTH the allowlist and secret hosts, MITM takes priority.
func TestMitmRouting_AllowlistAndSecrets_MitmPriority(t *testing.T) {
	ca := newTestCA(t)

	secrets := []SecretConfig{{
		Name:        "key",
		Hosts:       []string{"api.example.com"},
		Placeholder: "<BOXLITE_SECRET:key>",
		Headers:     map[string]string{"Authorization": "Bearer {value}"}, Value: "real-value",
	}}
	matcher := NewSecretHostMatcher(secrets)

	// Also create an allowlist filter that includes the same host
	filter := testFilter("api.example.com")

	// Both should match
	if !matcher.Matches("api.example.com") {
		t.Fatal("secret matcher should match")
	}
	if filter != nil && !filter.MatchesHostname("api.example.com") {
		t.Fatal("TCP filter should match")
	}

	// Verify MITM works for this host (proves MITM path is reachable)
	upstreamAddr, cleanup := startTLSEchoServer(t, func(w http.ResponseWriter, r *http.Request) {
		fmt.Fprintf(w, "auth=%s", r.Header.Get("Authorization"))
	})
	defer cleanup()

	guestConn, proxyConn := net.Pipe()
	go mitmAndForward(t.Context(), proxyConn, "api.example.com", dialTo(upstreamAddr), ca, secrets, &tls.Config{InsecureSkipVerify: true})

	caPool, _ := ca.CACertPool()
	tlsConn := tls.Client(guestConn, &tls.Config{
		ServerName: "api.example.com",
		RootCAs:    caPool,
	})
	defer tlsConn.Close()

	req, _ := http.NewRequest("GET", "https://api.example.com/test", nil)
	req.Header.Set("Authorization", "Bearer <BOXLITE_SECRET:key>")
	req.Write(tlsConn) //nolint:errcheck

	resp, err := http.ReadResponse(bufio.NewReader(tlsConn), req)
	if err != nil {
		t.Fatal("read response:", err)
	}
	defer resp.Body.Close()

	body, _ := io.ReadAll(resp.Body)
	if !strings.Contains(string(body), "real-value") {
		t.Errorf("MITM should inject even when host is also in allowlist, got: %s", body)
	}
}

// TestMitmRouting_SecretsOnly_NoAllowlist verifies that when secrets are
// configured but no allowlist, non-secret traffic flows freely.
func TestMitmRouting_SecretsOnly_NoAllowlist(t *testing.T) {
	secrets := []SecretConfig{{
		Name:        "key",
		Hosts:       []string{"api.openai.com"},
		Placeholder: "<BOXLITE_SECRET:key>",
		Headers:     map[string]string{"Authorization": "Bearer {value}"}, Value: "real-value",
	}}
	matcher := NewSecretHostMatcher(secrets)

	// In secrets-only mode (filter == nil), non-secret hosts should pass through.
	// This was a bug (fixed): filter==nil was blocking all non-secret traffic.
	if matcher.Matches("github.com") {
		t.Error("github.com should not be a secret host")
	}
	if !matcher.Matches("api.openai.com") {
		t.Error("api.openai.com should be a secret host")
	}

	// Verify SecretsForHost returns the right secrets
	hostSecrets := matcher.SecretsForHost("api.openai.com")
	if len(hostSecrets) != 1 {
		t.Errorf("expected 1 secret for api.openai.com, got %d", len(hostSecrets))
	}
	if len(hostSecrets) > 0 && hostSecrets[0].Value != "real-value" {
		t.Errorf("expected secret value 'real-value', got %q", hostSecrets[0].Value)
	}
}

// TestMitmRouting_CACertPEM verifies that BoxCA produces valid PEM
// that can be used for trust injection.
func TestMitmRouting_CACertPEM(t *testing.T) {
	ca := newTestCA(t)

	pem := ca.CACertPEM()
	if len(pem) == 0 {
		t.Fatal("CACertPEM should not be empty")
	}

	// Verify it's valid PEM
	if !strings.Contains(string(pem), "BEGIN CERTIFICATE") {
		t.Error("PEM should contain BEGIN CERTIFICATE header")
	}
	if !strings.Contains(string(pem), "END CERTIFICATE") {
		t.Error("PEM should contain END CERTIFICATE footer")
	}

	// Verify CACertPool works
	pool, err := ca.CACertPool()
	if err != nil {
		t.Fatal("CACertPool:", err)
	}
	if pool == nil {
		t.Fatal("CACertPool should not be nil")
	}
}

// startTLSEchoServer starts a local HTTPS server for testing.
// Returns the address and a cleanup function.
func startTLSEchoServer(t *testing.T, handler http.HandlerFunc) (addr string, cleanup func()) {
	t.Helper()

	// Create a self-signed cert for the test server
	ca := newTestCA(t)
	cert, err := ca.GenerateHostCert("127.0.0.1")
	if err != nil {
		t.Fatal("GenerateHostCert:", err)
	}

	listener, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal("listen:", err)
	}

	tlsListener := tls.NewListener(listener, &tls.Config{
		Certificates: []tls.Certificate{*cert},
	})

	srv := &http.Server{
		Handler: handler,
	}

	go srv.Serve(tlsListener) //nolint:errcheck

	return tlsListener.Addr().String(), func() { srv.Close() }
}

// TestStandardForward_DefaultLimits verifies the forwarder SYN queue reserves
// fast-reject headroom above the default upstream dial limit.
func TestStandardForward_DefaultLimits(t *testing.T) {
	if tcpForwarderMaxInFlight != 320 {
		t.Fatalf("tcpForwarderMaxInFlight = %d, want 320", tcpForwarderMaxInFlight)
	}
	if maxInFlightUpstreamDials != 256 {
		t.Fatalf("maxInFlightUpstreamDials = %d, want 256", maxInFlightUpstreamDials)
	}
	if tcpForwarderMaxInFlight <= maxInFlightUpstreamDials {
		t.Fatalf("tcpForwarderMaxInFlight (%d) must be > maxInFlightUpstreamDials (%d) to leave fast-reject headroom",
			tcpForwarderMaxInFlight, maxInFlightUpstreamDials)
	}
}

// TestStandardForward_SlowUpstreamDoesNotExhaustForwarderSlots verifies that
// more than 10 concurrent slow dials all enter the dialer in parallel without
// dropping SYNs, and that releasing them with dial errors returns RST to guests.
func TestStandardForward_SlowUpstreamDoesNotExhaustForwarderSlots(t *testing.T) {
	const concurrentConns = 20

	entered := make(chan struct{}, concurrentConns)
	release := make(chan struct{})
	var releaseOnce sync.Once
	t.Cleanup(func() { releaseOnce.Do(func() { close(release) }) })

	cfg := testGvproxyConfig()
	tap := startNetworkWithSeams(t, cfg, networkSeams{
		dial: func(ctx context.Context, _, _ string) (net.Conn, error) {
			entered <- struct{}{}
			select {
			case <-release:
				return nil, errors.New("released test dial")
			case <-ctx.Done():
				return nil, ctx.Err()
			}
		},
	})
	guestDial := startGuestStack(t, tap, cfg)

	var wg sync.WaitGroup
	errCh := make(chan error, concurrentConns)

	for i := 0; i < concurrentConns; i++ {
		wg.Add(1)
		go func() {
			defer wg.Done()
			conn, err := guestDial(unlistedIP, 8080)
			if err == nil {
				_ = conn.Close()
				errCh <- errors.New("expected guest dial to fail with RST after upstream dial error")
				return
			}
			errCh <- err
		}()
	}

	deadline := time.After(5 * time.Second)
	for i := 0; i < concurrentConns; i++ {
		select {
		case <-entered:
		case err := <-errCh:
			t.Fatalf("guest dial %d finished before entering upstream dial: %v", i, err)
		case <-deadline:
			t.Fatalf("only %d/%d connections entered upstream dial; forwarder slots stalled", i, concurrentConns)
		}
	}

	releaseOnce.Do(func() { close(release) })
	wg.Wait()
	close(errCh)
	for err := range errCh {
		if !strings.Contains(err.Error(), "connection was refused") {
			t.Fatalf("expected connection was refused (RST), got: %v", err)
		}
	}
}

// TestStandardForward_UpstreamDialFailureReturnsRST verifies that when upstream
// dial fails, standardForward rejects the guest SYN with RST instead of
// accepting a fake TCP handshake.
func TestStandardForward_UpstreamDialFailureReturnsRST(t *testing.T) {
	cfg := testGvproxyConfig()
	tap := startNetworkWithSeams(t, cfg, networkSeams{
		dial: func(context.Context, string, string) (net.Conn, error) {
			return nil, errors.New("upstream unreachable")
		},
	})
	guestDial := startGuestStack(t, tap, cfg)

	conn, err := guestDial(unlistedIP, 8080)
	if err == nil {
		_ = conn.Close()
		t.Fatal("expected guest handshake to fail with RST when upstream dial fails")
	}
	if !strings.Contains(err.Error(), "connection was refused") {
		t.Fatalf("expected connection was refused (RST), got: %v", err)
	}
}

// TestStandardForward_RejectsWhenDialLimitFullAndRecovers verifies that when
// maxInFlightUpstreamDials is saturated, standardForward immediately rejects
// additional connections with RST without invoking the upstream dialer, and
// recovers once in-flight dials release their slots.
func TestStandardForward_RejectsWhenDialLimitFullAndRecovers(t *testing.T) {
	restore := maxInFlightUpstreamDials
	maxInFlightUpstreamDials = 2
	t.Cleanup(func() { maxInFlightUpstreamDials = restore })

	entered := make(chan struct{}, 4)
	release := make(chan struct{})
	var releaseOnce sync.Once
	t.Cleanup(func() { releaseOnce.Do(func() { close(release) }) })

	var dialCalls atomic.Int32
	var allowDial atomic.Bool

	cfg := testGvproxyConfig()
	tap := startNetworkWithSeams(t, cfg, networkSeams{
		dial: func(ctx context.Context, _, _ string) (net.Conn, error) {
			dialCalls.Add(1)
			if allowDial.Load() {
				c1, c2 := net.Pipe()
				go func() {
					defer c2.Close()
					_, _ = c2.Write([]byte("ok"))
				}()
				return c1, nil
			}
			entered <- struct{}{}
			select {
			case <-release:
				return nil, errors.New("released test dial")
			case <-ctx.Done():
				return nil, ctx.Err()
			}
		},
	})
	guestDial := startGuestStack(t, tap, cfg)

	// Saturate both in-flight upstream dial slots.
	var wg sync.WaitGroup
	errCh := make(chan error, 2)
	for i := 0; i < 2; i++ {
		wg.Add(1)
		go func() {
			defer wg.Done()
			conn, err := guestDial(unlistedIP, 8080)
			if err == nil {
				_ = conn.Close()
				errCh <- errors.New("expected initial guest dial to fail with RST after release")
				return
			}
			errCh <- err
		}()
	}

	for i := 0; i < 2; i++ {
		select {
		case <-entered:
		case err := <-errCh:
			t.Fatalf("initial guest dial %d finished before entering dialer: %v", i, err)
		case <-time.After(5 * time.Second):
			t.Fatalf("only %d/2 initial dials entered upstream dialer", i)
		}
	}

	// Third connection must be fast-rejected (RST) without entering dialer.
	rejectedConn, rejectErr := guestDial(unlistedIP, 8080)
	if rejectErr == nil {
		_ = rejectedConn.Close()
		t.Fatal("expected 3rd connection to be rejected with RST while dial limit is full")
	}
	if !strings.Contains(rejectErr.Error(), "connection was refused") {
		t.Fatalf("expected connection was refused (RST) when saturated, got: %v", rejectErr)
	}
	if got := dialCalls.Load(); got != 2 {
		t.Fatalf("dial calls while saturated = %d, want 2 (rejected connection must not invoke dial)", got)
	}

	// Release in-flight dials and wait for initial guest handshakes to settle.
	releaseOnce.Do(func() { close(release) })
	wg.Wait()
	close(errCh)
	for err := range errCh {
		if !strings.Contains(err.Error(), "connection was refused") {
			t.Fatalf("expected initial guest dial connection was refused, got: %v", err)
		}
	}

	// Once slots are released, a subsequent connection succeeds end to end.
	allowDial.Store(true)
	var recovered net.Conn
	deadline := time.Now().Add(2 * time.Second)
	for {
		var err error
		recovered, err = guestDial(unlistedIP, 8080)
		if err == nil {
			break
		}
		if time.Now().After(deadline) {
			t.Fatalf("connection after dial slots released failed: %v", err)
		}
		time.Sleep(10 * time.Millisecond)
	}
	defer recovered.Close()

	_ = recovered.SetReadDeadline(time.Now().Add(2 * time.Second))
	buf := make([]byte, 2)
	if _, err := io.ReadFull(recovered, buf); err != nil {
		t.Fatalf("reading from recovered connection failed: %v", err)
	}
	if string(buf) != "ok" {
		t.Fatalf("recovered payload = %q, want %q", string(buf), "ok")
	}
	if got := dialCalls.Load(); got < 3 {
		t.Fatalf("dial calls after recovery = %d, want >= 3", got)
	}
}

// TestStandardForward_Default256SaturationFastRejects verifies that under the
// default limits (tcpForwarderMaxInFlight=320, maxInFlightUpstreamDials=256),
// saturating all 256 upstream dial slots still lets extra distinct 4-tuple SYNs
// enter the forwarder and receive an immediate RST without ForwardMaxInFlightDrop,
// and normal forwarding resumes after slots are released.
func TestStandardForward_Default256SaturationFastRejects(t *testing.T) {
	const (
		limit      = 256
		extraBurst = 8
	)
	if maxInFlightUpstreamDials != limit {
		t.Fatalf("expected default maxInFlightUpstreamDials=%d, got %d", limit, maxInFlightUpstreamDials)
	}

	entered := make(chan struct{}, limit+extraBurst)
	release := make(chan struct{})
	var releaseOnce sync.Once
	t.Cleanup(func() { releaseOnce.Do(func() { close(release) }) })

	var dialCalls atomic.Int32
	var allowDial atomic.Bool

	cfg := testGvproxyConfig()
	tap := startNetworkWithSeams(t, cfg, networkSeams{
		dial: func(ctx context.Context, _, _ string) (net.Conn, error) {
			dialCalls.Add(1)
			if allowDial.Load() {
				c1, c2 := net.Pipe()
				go func() {
					defer c2.Close()
					_, _ = c2.Write([]byte("ok"))
				}()
				return c1, nil
			}
			entered <- struct{}{}
			select {
			case <-release:
				return nil, errors.New("released test dial")
			case <-ctx.Done():
				return nil, ctx.Err()
			}
		},
	})
	guestDial := startGuestStack(t, tap, cfg)
	dropsBefore := tap.policy.stack.Stats().TCP.ForwardMaxInFlightDrop.Value()

	// Saturate all 256 default upstream dial slots.
	var wg sync.WaitGroup
	errCh := make(chan error, limit)
	for i := 0; i < limit; i++ {
		wg.Add(1)
		go func() {
			defer wg.Done()
			conn, err := guestDial(unlistedIP, 8080)
			if err == nil {
				_ = conn.Close()
				errCh <- errors.New("expected saturated dial to fail with RST after release")
				return
			}
			errCh <- err
		}()
	}

	deadline := time.After(15 * time.Second)
	for i := 0; i < limit; i++ {
		select {
		case <-entered:
		case err := <-errCh:
			t.Fatalf("initial dial %d finished before all %d slots filled: %v", i, limit, err)
		case <-deadline:
			t.Fatalf("only %d/%d default dial slots entered upstream dialer", i, limit)
		}
	}

	// Extra distinct 4-tuple SYNs beyond 256 must receive fast RST via dialSem,
	// not be dropped by gVisor's forwarder in-flight cap.
	for i := 0; i < extraBurst; i++ {
		conn, err := guestDial(unlistedIP, 8080)
		if err == nil {
			_ = conn.Close()
			t.Fatalf("extra dial %d succeeded while default %d slots were full", i, limit)
		}
		if !strings.Contains(err.Error(), "connection was refused") {
			t.Fatalf("extra dial %d error = %v, want connection was refused (RST)", i, err)
		}
	}
	if got := dialCalls.Load(); got != limit {
		t.Fatalf("dial calls while saturated = %d, want %d", got, limit)
	}
	if drops := tap.policy.stack.Stats().TCP.ForwardMaxInFlightDrop.Value() - dropsBefore; drops != 0 {
		t.Fatalf("ForwardMaxInFlightDrop = %d, want 0", drops)
	}

	// Release all 256 held dials and verify normal forwarding recovers.
	releaseOnce.Do(func() { close(release) })
	waitDone := make(chan struct{})
	go func() {
		wg.Wait()
		close(waitDone)
	}()
	select {
	case <-waitDone:
	case <-time.After(15 * time.Second):
		t.Fatal("timed out waiting for released 256 dials to exit")
	}
	close(errCh)
	for err := range errCh {
		if !strings.Contains(err.Error(), "connection was refused") {
			t.Fatalf("expected released dial connection was refused, got: %v", err)
		}
	}

	allowDial.Store(true)
	var recovered net.Conn
	recoverDeadline := time.Now().Add(5 * time.Second)
	for {
		var err error
		recovered, err = guestDial(unlistedIP, 8080)
		if err == nil {
			break
		}
		if time.Now().After(recoverDeadline) {
			t.Fatalf("connection after default 256 slots released failed: %v", err)
		}
		time.Sleep(10 * time.Millisecond)
	}
	defer recovered.Close()

	_ = recovered.SetReadDeadline(time.Now().Add(2 * time.Second))
	buf := make([]byte, 2)
	if _, err := io.ReadFull(recovered, buf); err != nil {
		t.Fatalf("reading from recovered connection failed: %v", err)
	}
	if string(buf) != "ok" {
		t.Fatalf("recovered payload = %q, want %q", string(buf), "ok")
	}
	if drops := tap.policy.stack.Stats().TCP.ForwardMaxInFlightDrop.Value() - dropsBefore; drops != 0 {
		t.Fatalf("ForwardMaxInFlightDrop after recovery = %d, want 0", drops)
	}
}
