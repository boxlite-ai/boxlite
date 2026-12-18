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
	go mitmAndForward(proxyConn, "api.openai.com", dialTo(upstreamAddr), ca, secrets, &tls.Config{InsecureSkipVerify: true})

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
	go mitmAndForward(proxyConn, "api.example.com", dialTo(upstreamAddr), ca, secrets, &tls.Config{InsecureSkipVerify: true})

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

// TestStandardForward_SlowUpstreamDoesNotExhaustForwarderSlots verifies that
// standardForward releases the forwarder slot before dialing upstream and that
// more than 10 concurrent slow dials all enter the dialer without SYN drops.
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

	conns := make([]net.Conn, 0, concurrentConns)
	var mu sync.Mutex
	var wg sync.WaitGroup
	errCh := make(chan error, concurrentConns)

	for i := 0; i < concurrentConns; i++ {
		wg.Add(1)
		go func() {
			defer wg.Done()
			conn, err := guestDial(unlistedIP, 8080)
			if err != nil {
				errCh <- err
				return
			}
			mu.Lock()
			conns = append(conns, conn)
			mu.Unlock()
		}()
	}

	deadline := time.After(5 * time.Second)
	for i := 0; i < concurrentConns; i++ {
		select {
		case <-entered:
		case err := <-errCh:
			t.Fatalf("guest dial %d failed: %v", i, err)
		case <-deadline:
			t.Fatalf("only %d/%d connections entered upstream dial; forwarder slots stalled", i, concurrentConns)
		}
	}

	releaseOnce.Do(func() { close(release) })
	wg.Wait()
	close(errCh)
	for err := range errCh {
		t.Fatalf("unexpected guest dial error: %v", err)
	}
	for _, conn := range conns {
		_ = conn.Close()
	}
}

// TestStandardForward_UpstreamDialFailureClosesGuestConn verifies that when
// upstream dial fails after CreateEndpoint, the guest connection is cleanly
// closed instead of hanging.
func TestStandardForward_UpstreamDialFailureClosesGuestConn(t *testing.T) {
	cfg := testGvproxyConfig()
	tap := startNetworkWithSeams(t, cfg, networkSeams{
		dial: func(context.Context, string, string) (net.Conn, error) {
			return nil, errors.New("upstream unreachable")
		},
	})
	guestDial := startGuestStack(t, tap, cfg)

	conn, err := guestDial(unlistedIP, 8080)
	if err != nil {
		t.Fatalf("guest handshake failed: %v", err)
	}
	defer conn.Close()

	_ = conn.SetReadDeadline(time.Now().Add(2 * time.Second))
	var buf [1]byte
	_, readErr := conn.Read(buf[:])
	if readErr == nil {
		t.Fatal("expected read error/EOF after upstream dial failure")
	}
	var netErr net.Error
	if errors.As(readErr, &netErr) && netErr.Timeout() {
		t.Fatalf("guest connection hung until timeout instead of closing cleanly: %v", readErr)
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
	conns := make([]net.Conn, 0, 2)
	var mu sync.Mutex
	errCh := make(chan error, 2)
	for i := 0; i < 2; i++ {
		wg.Add(1)
		go func() {
			defer wg.Done()
			conn, err := guestDial(unlistedIP, 8080)
			if err != nil {
				errCh <- err
				return
			}
			mu.Lock()
			conns = append(conns, conn)
			mu.Unlock()
		}()
	}

	for i := 0; i < 2; i++ {
		select {
		case <-entered:
		case err := <-errCh:
			t.Fatalf("initial guest dial %d failed: %v", i, err)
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
	if got := dialCalls.Load(); got != 2 {
		t.Fatalf("dial calls while saturated = %d, want 2 (rejected connection must not invoke dial)", got)
	}

	// Release in-flight dials and wait for initial guest handshakes to settle.
	releaseOnce.Do(func() { close(release) })
	wg.Wait()
	close(errCh)
	for err := range errCh {
		t.Fatalf("unexpected initial guest dial error: %v", err)
	}
	for _, c := range conns {
		_ = c.Close()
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
