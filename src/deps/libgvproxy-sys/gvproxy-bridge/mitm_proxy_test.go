package main

import (
	"bufio"
	"context"
	"crypto/tls"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/http/httptest"
	"runtime"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"golang.org/x/net/http2"
	"golang.org/x/sync/errgroup"
)

func TestMitmHTTP1Upgrade(t *testing.T) {
	addr, stop := startTestUpstream(t, func(w http.ResponseWriter, _ *http.Request) {
		c, rw, err := w.(http.Hijacker).Hijack()
		if err != nil {
			t.Error(err)
			return
		}
		defer c.Close()
		c.SetDeadline(time.Now().Add(5 * time.Second))
		fmt.Fprint(rw, "HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: echo\r\n\r\n")
		rw.Flush()
		_, _ = io.Copy(c, rw.Reader)
	})
	defer stop()
	ca := newTestCA(t)
	roots, err := ca.CACertPool()
	if err != nil {
		t.Fatal(err)
	}
	guest, proxy := net.Pipe()
	defer guest.Close()
	guest.SetDeadline(time.Now().Add(3 * time.Second))
	done := make(chan struct{})
	go func() {
		defer close(done)
		mitmAndForward(proxy, "api.example.com", dialTo(addr), ca, nil, &tls.Config{InsecureSkipVerify: true})
	}()
	client := tls.Client(guest, &tls.Config{ServerName: "api.example.com", RootCAs: roots})
	req, err := http.NewRequest("GET", "https://api.example.com/", nil)
	if err != nil {
		t.Fatal(err)
	}
	req.Header.Set("Connection", "Upgrade")
	req.Header.Set("Upgrade", "echo")
	if err := req.Write(client); err != nil {
		t.Fatal(err)
	}
	reader := bufio.NewReader(client)
	resp, err := http.ReadResponse(reader, req)
	if err != nil || resp.StatusCode != http.StatusSwitchingProtocols {
		t.Fatalf("upgrade: %v, %v", resp, err)
	}
	defer resp.Body.Close()
	for _, msg := range []string{"first\n", "second\n"} {
		if _, err := io.WriteString(client, msg); err != nil {
			t.Fatal(err)
		}
		if echo, err := reader.ReadString('\n'); err != nil || echo != msg {
			t.Fatalf("lost relay after HTTP upgrade: %q, %v", echo, err)
		}
	}
	guest.Close()
	select {
	case <-done:
	case <-time.After(2 * time.Second):
		t.Fatal("relay survived guest disconnect")
	}
}

func TestMitmHTTP1ReleasesServerAfterHandshake(t *testing.T) {
	ca := newTestCA(t)
	roots, err := ca.CACertPool()
	if err != nil {
		t.Fatal(err)
	}
	guest, proxy := net.Pipe()
	defer guest.Close()
	done := make(chan struct{})
	go func() {
		defer close(done)
		mitmAndForward(proxy, "api.example.com", nil, ca, nil)
	}()
	conn := tls.Client(guest, &tls.Config{ServerName: "api.example.com", RootCAs: roots})
	ctx, cancel := context.WithTimeout(t.Context(), 3*time.Second)
	defer cancel()
	if err := conn.HandshakeContext(ctx); err != nil {
		t.Fatal(err)
	}
	guest.Close()
	select {
	case <-done:
	case <-ctx.Done():
		t.Fatal("HTTP/1.1 server still waiting for another guest connection")
	}
}

// startTestUpstream starts a local HTTPS server that uses the provided handler.
// Returns the server, its address (host:port), and a cleanup function.
func startTestUpstream(t *testing.T, handler http.HandlerFunc) (addr string, cleanup func()) {
	t.Helper()
	srv := httptest.NewTLSServer(handler)
	// Extract host:port from the server URL (strip https://)
	addr = strings.TrimPrefix(srv.URL, "https://")
	return addr, srv.Close
}

// dialThroughMITM creates an in-memory pipe, starts mitmAndForward on the server side,
// and returns an http.Client configured to speak through the MITM proxy with the box CA trusted.
func dialThroughMITM(t *testing.T, ca *BoxCA, hostname, destAddr string, secrets []SecretConfig) *http.Client {
	t.Helper()
	return dialThroughMITMWithProto(t, ca, hostname, destAddr, secrets, "")
}

// dialThroughMITMH2 creates a client that forces HTTP/2 via h2.Transport.
func dialThroughMITMH2(t *testing.T, ca *BoxCA, hostname, destAddr string, secrets []SecretConfig) *http.Client {
	t.Helper()
	return dialThroughMITMWithProto(t, ca, hostname, destAddr, secrets, "h2")
}

func dialThroughMITMWithProto(t *testing.T, ca *BoxCA, hostname, destAddr string, secrets []SecretConfig, forceProto string) *http.Client {
	t.Helper()

	caPool, err := ca.CACertPool()
	if err != nil {
		t.Fatal(err)
	}

	nextProtos := []string{"http/1.1"}
	if forceProto == "h2" {
		nextProtos = []string{"h2", "http/1.1"}
	}

	tlsCfg := &tls.Config{
		ServerName: hostname,
		RootCAs:    caPool,
		NextProtos: nextProtos,
	}
	dialTLS := func(ctx context.Context) (*tls.Conn, error) {
		guest, proxy := net.Pipe()
		go mitmAndForward(proxy, hostname, dialTo(destAddr), ca, secrets, &tls.Config{InsecureSkipVerify: true})
		conn := tls.Client(guest, tlsCfg)
		if err := conn.HandshakeContext(ctx); err != nil {
			_ = conn.Close()
			return nil, err
		}
		return conn, nil
	}

	if forceProto == "h2" {
		// Every pool dial owns a fresh TLS connection; the transport manages
		// connection sharing and concurrent HTTP/2 streams.
		transport := &http2.Transport{
			DialTLSContext: func(ctx context.Context, network, addr string, cfg *tls.Config) (net.Conn, error) {
				return dialTLS(ctx)
			},
			TLSClientConfig: tlsCfg,
		}
		t.Cleanup(transport.CloseIdleConnections)
		return &http.Client{
			Transport: transport,
			Timeout:   10 * time.Second,
		}
	}

	transport := &http.Transport{
		DialTLSContext: func(ctx context.Context, network, addr string) (net.Conn, error) {
			return dialTLS(ctx)
		},
	}
	t.Cleanup(transport.CloseIdleConnections)

	return &http.Client{
		Transport: transport,
		Timeout:   10 * time.Second,
	}
}

func testSecrets() []SecretConfig {
	return []SecretConfig{
		{
			Name:        "k",
			Hosts:       []string{"api.example.com"},
			Placeholder: "<BOXLITE_SECRET:k>",
			Value:       "real-value",
			Headers:     map[string]string{"Authorization": "Bearer {value}"},
		},
	}
}

// --- HTTP/1.1 Tests ---

func TestMitmProxy_HTTP1_BasicRequest(t *testing.T) {
	ca := newTestCA(t)

	secrets := testSecrets()

	// Upstream echoes the Authorization header
	addr, cleanup := startTestUpstream(t, func(w http.ResponseWriter, r *http.Request) {
		auth := r.Header.Get("Authorization")
		fmt.Fprintf(w, `{"authorization":%q}`, auth)
	})
	defer cleanup()

	client := dialThroughMITM(t, ca, "api.example.com", addr, secrets)

	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()

	req, err := http.NewRequestWithContext(ctx, "GET", "https://api.example.com/test", nil)
	if err != nil {
		t.Fatal(err)
	}
	req.Header.Set("Authorization", "Bearer <BOXLITE_SECRET:k>")

	resp, err := client.Do(req)
	if err != nil {
		t.Fatal("request failed:", err)
	}
	defer resp.Body.Close()

	body, err := io.ReadAll(resp.Body)
	if err != nil {
		t.Fatal("failed to read response:", err)
	}

	got := string(body)
	if !strings.Contains(got, "real-value") {
		t.Errorf("expected upstream to receive injected value, got: %s", got)
	}
	if strings.Contains(got, "BOXLITE_SECRET") {
		t.Errorf("placeholder was not replaced in upstream request: %s", got)
	}
}

func TestMitmProxy_HTTP1_PostWithBody(t *testing.T) {
	ca := newTestCA(t)

	secrets := testSecrets()

	// Upstream echoes request body; the body is forwarded verbatim.
	addr, cleanup := startTestUpstream(t, func(w http.ResponseWriter, r *http.Request) {
		b, _ := io.ReadAll(r.Body)
		w.Write(b)
	})
	defer cleanup()

	client := dialThroughMITM(t, ca, "api.example.com", addr, secrets)

	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()

	bodyStr := `{"key":"<BOXLITE_SECRET:k>"}`
	req, err := http.NewRequestWithContext(ctx, "POST", "https://api.example.com/data", strings.NewReader(bodyStr))
	if err != nil {
		t.Fatal(err)
	}
	req.Header.Set("Content-Type", "application/json")

	resp, err := client.Do(req)
	if err != nil {
		t.Fatal("request failed:", err)
	}
	defer resp.Body.Close()

	body, err := io.ReadAll(resp.Body)
	if err != nil {
		t.Fatal("failed to read response:", err)
	}

	got := string(body)
	expected := `{"key":"<BOXLITE_SECRET:k>"}`
	if got != expected {
		t.Errorf("expected body %q, got %q", expected, got)
	}
}

func TestMitmProxy_HTTP1_KeepAlive(t *testing.T) {
	ca := newTestCA(t)

	secrets := testSecrets()
	var requestCount int
	var mu sync.Mutex

	addr, cleanup := startTestUpstream(t, func(w http.ResponseWriter, r *http.Request) {
		mu.Lock()
		requestCount++
		n := requestCount
		mu.Unlock()
		auth := r.Header.Get("Authorization")
		w.Header().Set("X-Test-Upstream-Protocol", r.Proto)
		w.Header().Set("X-Test-Upstream-Connection", r.RemoteAddr)
		fmt.Fprintf(w, `{"n":%d,"auth":%q}`, n, auth)
	})
	defer cleanup()

	client := dialThroughMITM(t, ca, "api.example.com", addr, secrets)

	var upstreamConnection string
	for i := 0; i < 5; i++ {
		ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)

		req, err := http.NewRequestWithContext(ctx, "GET", "https://api.example.com/test", nil)
		if err != nil {
			cancel()
			t.Fatal(err)
		}
		req.Header.Set("Authorization", "Bearer <BOXLITE_SECRET:k>")

		resp, err := client.Do(req)
		if err != nil {
			cancel()
			t.Fatalf("request %d failed: %v", i, err)
		}

		body, err := io.ReadAll(resp.Body)
		resp.Body.Close()
		cancel()
		if err != nil {
			t.Fatal(err)
		}
		protocol := resp.Header.Get("X-Test-Upstream-Protocol")
		connection := resp.Header.Get("X-Test-Upstream-Connection")
		if resp.StatusCode != http.StatusOK || protocol != "HTTP/1.1" || connection == "" {
			t.Fatalf("request %d: upstream status=%d protocol=%q connection=%q", i, resp.StatusCode, protocol, connection)
		}
		if i == 0 {
			upstreamConnection = connection
		} else if connection != upstreamConnection {
			t.Fatalf("request %d: upstream connection %q, want %q", i, connection, upstreamConnection)
		}

		got := string(body)
		if !strings.Contains(got, "real-value") {
			t.Errorf("request %d: expected injection, got: %s", i, got)
		}
	}

	mu.Lock()
	if requestCount != 5 {
		t.Errorf("expected 5 requests at upstream, got %d", requestCount)
	}
	mu.Unlock()
}

// --- HTTP/2 Tests ---

func TestMitmProxy_HTTP2_BasicRequest(t *testing.T) {
	ca := newTestCA(t)

	secrets := testSecrets()

	addr, cleanup := startTestUpstream(t, func(w http.ResponseWriter, r *http.Request) {
		proto := r.Proto
		auth := r.Header.Get("Authorization")
		fmt.Fprintf(w, `{"proto":%q,"auth":%q}`, proto, auth)
	})
	defer cleanup()

	client := dialThroughMITMH2(t, ca, "api.example.com", addr, secrets)

	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()

	req, err := http.NewRequestWithContext(ctx, "GET", "https://api.example.com/test", nil)
	if err != nil {
		t.Fatal(err)
	}
	req.Header.Set("Authorization", "Bearer <BOXLITE_SECRET:k>")

	resp, err := client.Do(req)
	if err != nil {
		t.Fatal("request failed:", err)
	}
	defer resp.Body.Close()

	body, err := io.ReadAll(resp.Body)
	if err != nil {
		t.Fatal("failed to read response:", err)
	}

	got := string(body)
	if !strings.Contains(got, "real-value") {
		t.Errorf("expected injection, got: %s", got)
	}
}

func TestMitmProxy_HTTP2_MultiplexedStreams(t *testing.T) {
	ca := newTestCA(t)

	secrets := testSecrets()

	var concurrentRequests atomic.Int32
	overlap := make(chan struct{})
	server := httptest.NewUnstartedServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path != "/warmup" {
			if concurrentRequests.Add(1) == 2 {
				close(overlap)
			}
			select {
			case <-overlap:
			case <-r.Context().Done():
				return
			}
		}
		w.Header().Set("X-Test-Upstream-Protocol", r.Proto)
		w.Header().Set("X-Test-Upstream-Connection", r.RemoteAddr)
		auth := r.Header.Get("Authorization")
		fmt.Fprintf(w, `{"auth":%q}`, auth)
	}))
	server.EnableHTTP2 = true
	server.StartTLS()
	defer server.Close()

	client := dialThroughMITMH2(t, ca, "api.example.com", server.Listener.Addr().String(), secrets)

	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()

	request := func(ctx context.Context, path string) (string, error) {
		req, err := http.NewRequestWithContext(ctx, http.MethodGet, "https://api.example.com"+path, nil)
		if err != nil {
			return "", err
		}
		req.Header.Set("Authorization", "Bearer <BOXLITE_SECRET:k>")
		resp, err := client.Do(req)
		if err != nil {
			return "", err
		}
		defer resp.Body.Close()
		body, err := io.ReadAll(resp.Body)
		if err != nil {
			return "", err
		}
		protocol := resp.Header.Get("X-Test-Upstream-Protocol")
		connection := resp.Header.Get("X-Test-Upstream-Connection")
		if resp.StatusCode != http.StatusOK || protocol != "HTTP/2.0" || connection == "" {
			return "", fmt.Errorf("upstream status=%d protocol=%q connection=%q", resp.StatusCode, protocol, connection)
		}
		if !strings.Contains(string(body), "real-value") {
			return "", fmt.Errorf("expected injection, got: %s", body)
		}
		return connection, nil
	}

	first, err := request(ctx, "/warmup")
	if err != nil {
		t.Fatal(err)
	}
	g, ctx := errgroup.WithContext(ctx)

	const streams = 10
	for i := 0; i < streams; i++ {
		g.Go(func() error {
			connection, err := request(ctx, "/test")
			if err != nil {
				return fmt.Errorf("request %d: failed: %w", i, err)
			}
			if connection != first {
				return fmt.Errorf("request %d: upstream connection %q, want %q", i, connection, first)
			}
			return nil
		})
	}

	if err := g.Wait(); err != nil {
		t.Fatal(err)
	}
	if got := concurrentRequests.Load(); got != streams {
		t.Fatalf("upstream saw %d streams, want %d", got, streams)
	}
}

// --- Streaming Tests ---

func TestMitmProxy_ChunkedRequestBody(t *testing.T) {
	ca := newTestCA(t)

	secrets := testSecrets()

	addr, cleanup := startTestUpstream(t, func(w http.ResponseWriter, r *http.Request) {
		b, _ := io.ReadAll(r.Body)
		w.Write(b)
	})
	defer cleanup()

	client := dialThroughMITM(t, ca, "api.example.com", addr, secrets)

	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()

	body := strings.NewReader("chunk1-<BOXLITE_SECRET:k>-chunk2")
	req, err := http.NewRequestWithContext(ctx, "POST", "https://api.example.com/data", body)
	if err != nil {
		t.Fatal(err)
	}
	// Don't set Content-Length to force chunked encoding
	req.ContentLength = -1

	resp, err := client.Do(req)
	if err != nil {
		t.Fatal("request failed:", err)
	}
	defer resp.Body.Close()

	got, err := io.ReadAll(resp.Body)
	if err != nil {
		t.Fatal("failed to read response:", err)
	}

	expected := "chunk1-<BOXLITE_SECRET:k>-chunk2"
	if string(got) != expected {
		t.Errorf("expected %q, got %q", expected, string(got))
	}
}

func TestMitmProxy_StreamingRequestBody(t *testing.T) {
	ca := newTestCA(t)

	secrets := testSecrets()

	received := make(chan string, 1)
	addr, cleanup := startTestUpstream(t, func(w http.ResponseWriter, r *http.Request) {
		b, _ := io.ReadAll(r.Body)
		received <- string(b)
		w.WriteHeader(http.StatusOK)
	})
	defer cleanup()

	client := dialThroughMITM(t, ca, "api.example.com", addr, secrets)

	pr, pw := io.Pipe()

	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()

	req, err := http.NewRequestWithContext(ctx, "POST", "https://api.example.com/stream", pr)
	if err != nil {
		t.Fatal(err)
	}
	req.ContentLength = -1 // streaming

	// Write data in background
	go func() {
		pw.Write([]byte("prefix-"))
		time.Sleep(50 * time.Millisecond)
		pw.Write([]byte("<BOXLITE_SECRET:k>"))
		time.Sleep(50 * time.Millisecond)
		pw.Write([]byte("-suffix"))
		pw.Close()
	}()

	resp, err := client.Do(req)
	if err != nil {
		t.Fatal("request failed:", err)
	}
	defer resp.Body.Close()

	select {
	case got := <-received:
		expected := "prefix-<BOXLITE_SECRET:k>-suffix"
		if got != expected {
			t.Errorf("expected %q, got %q", expected, got)
		}
	case <-ctx.Done():
		t.Fatal("timeout waiting for upstream to receive body")
	}
}

func TestMitmProxy_LargeResponseStreaming(t *testing.T) {
	ca := newTestCA(t)

	secrets := testSecrets()
	const responseSize = 10 * 1024 * 1024 // 10MB

	addr, cleanup := startTestUpstream(t, func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/octet-stream")
		// Write 10MB in 64KB chunks
		chunk := make([]byte, 64*1024)
		for i := range chunk {
			chunk[i] = byte(i % 256)
		}
		written := 0
		for written < responseSize {
			n := responseSize - written
			if n > len(chunk) {
				n = len(chunk)
			}
			w.Write(chunk[:n])
			written += n
		}
	})
	defer cleanup()

	client := dialThroughMITM(t, ca, "api.example.com", addr, secrets)

	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer cancel()

	req, err := http.NewRequestWithContext(ctx, "GET", "https://api.example.com/large", nil)
	if err != nil {
		t.Fatal(err)
	}

	resp, err := client.Do(req)
	if err != nil {
		t.Fatal("request failed:", err)
	}
	defer resp.Body.Close()

	// Read all without storing in memory (stream through)
	n, err := io.Copy(io.Discard, resp.Body)
	if err != nil {
		t.Fatal("failed to read large response:", err)
	}

	if n != int64(responseSize) {
		t.Errorf("expected %d bytes, got %d", responseSize, n)
	}
}

// --- Content-Length Tests ---

func TestMitmProxy_ContentLengthPreserved(t *testing.T) {
	ca := newTestCA(t)

	secrets := testSecrets()

	addr, cleanup := startTestUpstream(t, func(w http.ResponseWriter, r *http.Request) {
		b, _ := io.ReadAll(r.Body)
		// Echo the body and the Content-Length the upstream saw
		fmt.Fprintf(w, "body=%s;cl=%d", string(b), r.ContentLength)
	})
	defer cleanup()

	client := dialThroughMITM(t, ca, "api.example.com", addr, secrets)

	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()

	// Body with placeholder - body is left unchanged, so content length remains original
	bodyStr := `{"token":"<BOXLITE_SECRET:k>"}`
	req, err := http.NewRequestWithContext(ctx, "POST", "https://api.example.com/data", strings.NewReader(bodyStr))
	if err != nil {
		t.Fatal(err)
	}
	req.Header.Set("Content-Type", "application/json")

	resp, err := client.Do(req)
	if err != nil {
		t.Fatal("request failed:", err)
	}
	defer resp.Body.Close()

	got, _ := io.ReadAll(resp.Body)
	gotStr := string(got)

	expected := fmt.Sprintf("body=%s;cl=%d", bodyStr, len(bodyStr))
	if gotStr != expected {
		t.Errorf("expected %q, got %q", expected, gotStr)
	}
}

// --- Error Handling Tests ---

func TestMitmProxy_UpstreamError(t *testing.T) {
	ca := newTestCA(t)

	secrets := testSecrets()

	// Use a port that is definitely closed
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	closedAddr := ln.Addr().String()
	ln.Close() // Close immediately so nothing is listening

	client := dialThroughMITM(t, ca, "api.example.com", closedAddr, secrets)

	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()

	req, err := http.NewRequestWithContext(ctx, "GET", "https://api.example.com/test", nil)
	if err != nil {
		t.Fatal(err)
	}

	resp, err := client.Do(req)
	if err != nil {
		// Connection error is acceptable
		return
	}
	defer resp.Body.Close()

	// If we got a response, it should be an error status (502)
	if resp.StatusCode != http.StatusBadGateway {
		t.Errorf("expected 502 or connection error, got status %d", resp.StatusCode)
	}
}

func TestMitmProxy_UpstreamSlowResponse(t *testing.T) {
	ca := newTestCA(t)

	secrets := testSecrets()

	addr, cleanup := startTestUpstream(t, func(w http.ResponseWriter, r *http.Request) {
		time.Sleep(500 * time.Millisecond) // Simulate slow upstream
		fmt.Fprint(w, "slow-response")
	})
	defer cleanup()

	client := dialThroughMITM(t, ca, "api.example.com", addr, secrets)
	client.Timeout = 5 * time.Second // Longer than the upstream delay

	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()

	req, err := http.NewRequestWithContext(ctx, "GET", "https://api.example.com/slow", nil)
	if err != nil {
		t.Fatal(err)
	}

	resp, err := client.Do(req)
	if err != nil {
		t.Fatal("request should have succeeded despite slow upstream:", err)
	}
	defer resp.Body.Close()

	body, _ := io.ReadAll(resp.Body)
	if string(body) != "slow-response" {
		t.Errorf("expected 'slow-response', got %q", string(body))
	}
}

func TestMitmProxy_GuestDisconnect(t *testing.T) {
	ca := newTestCA(t)

	secrets := testSecrets()

	addr, cleanup := startTestUpstream(t, func(w http.ResponseWriter, r *http.Request) {
		time.Sleep(5 * time.Second) // Very slow — guest will disconnect first
		fmt.Fprint(w, "too-late")
	})
	defer cleanup()

	goroutinesBefore := runtime.NumGoroutine()

	guestConn, proxyConn := net.Pipe()

	go mitmAndForward(proxyConn, "api.example.com", dialTo(addr), ca, secrets, &tls.Config{InsecureSkipVerify: true})

	// Close guest side immediately to simulate disconnect
	guestConn.Close()

	// Wait for goroutines to settle
	time.Sleep(500 * time.Millisecond)

	goroutinesAfter := runtime.NumGoroutine()
	// Allow some tolerance (±5 goroutines for runtime overhead)
	if goroutinesAfter > goroutinesBefore+5 {
		t.Errorf("possible goroutine leak: before=%d, after=%d", goroutinesBefore, goroutinesAfter)
	}
}

func TestMitmProxy_EmptyBody(t *testing.T) {
	ca := newTestCA(t)

	secrets := testSecrets()

	addr, cleanup := startTestUpstream(t, func(w http.ResponseWriter, r *http.Request) {
		fmt.Fprint(w, "ok")
	})
	defer cleanup()

	client := dialThroughMITM(t, ca, "api.example.com", addr, secrets)

	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()

	req, err := http.NewRequestWithContext(ctx, "GET", "https://api.example.com/empty", nil)
	if err != nil {
		t.Fatal(err)
	}

	resp, err := client.Do(req)
	if err != nil {
		t.Fatal("GET with no body should not panic:", err)
	}
	defer resp.Body.Close()

	body, _ := io.ReadAll(resp.Body)
	if string(body) != "ok" {
		t.Errorf("expected 'ok', got %q", string(body))
	}
}

// --- Routing Tests ---

func TestMitmProxy_NoSecretHost_Passthrough(t *testing.T) {
	// Verify that SecretHostMatcher correctly identifies non-secret hosts
	secrets := testSecrets()
	matcher := NewSecretHostMatcher(secrets)

	// api.example.com is in secrets' Hosts list
	if !matcher.Matches("api.example.com") {
		// Note: this will fail with stub since Matches always returns false.
		// That's expected — will pass once implemented.
		t.Error("expected api.example.com to match as a secret host")
	}

	// random.example.com is NOT in any secret's Hosts list
	if matcher.Matches("random.example.com") {
		t.Error("expected random.example.com to NOT match as a secret host")
	}
}

func TestMitmProxy_HeaderInjection_CustomAndDefault(t *testing.T) {
	ca := newTestCA(t)

	secrets := []SecretConfig{
		{
			Name:        "openai",
			Hosts:       []string{"api.example.com"},
			Placeholder: "<BOXLITE_SECRET:openai>",
			Value:       "sk-real-openai-key",
			Headers:     map[string]string{"Authorization": "Bearer {value}"},
		},
		{
			Name:        "gemini",
			Hosts:       []string{"api.example.com"},
			Placeholder: "<BOXLITE_SECRET:gemini>",
			Value:       "AIza-real-key",
			Headers:     map[string]string{"x-goog-api-key": "{value}"},
		},
	}

	addr, cleanup := startTestUpstream(t, func(w http.ResponseWriter, r *http.Request) {
		body, _ := io.ReadAll(r.Body)
		auth := r.Header.Get("Authorization")
		xDebug := r.Header.Get("X-Debug")
		googKey := r.Header.Get("x-goog-api-key")
		w.Header().Set("Content-Type", "application/json")
		fmt.Fprintf(w, `{"auth":%q,"xDebug":%q,"googKey":%q,"body":%q}`, auth, xDebug, googKey, string(body))
	})
	defer cleanup()

	client := dialThroughMITM(t, ca, "api.example.com", addr, secrets)

	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()

	bodyStr := `{"echo":"<BOXLITE_SECRET:openai>"}`
	req, err := http.NewRequestWithContext(ctx, "POST", "https://api.example.com/test", strings.NewReader(bodyStr))
	if err != nil {
		t.Fatal(err)
	}
	req.Header.Set("Authorization", "Bearer fake-token")
	req.Header.Set("X-Debug", "<BOXLITE_SECRET:openai>")
	req.Header.Set("x-goog-api-key", "wrong-key")

	resp, err := client.Do(req)
	if err != nil {
		t.Fatal("request failed:", err)
	}
	defer resp.Body.Close()

	respBytes, err := io.ReadAll(resp.Body)
	if err != nil {
		t.Fatal("failed to read response:", err)
	}
	respStr := string(respBytes)

	// X-Debug must stay unchanged: Must keep verbatim placeholder.
	if strings.Contains(respStr, `"xDebug":"sk-real-openai-key"`) {
		t.Errorf("LEAK: secret was injected into unconfigured X-Debug header! Response: %s", respStr)
	}
	if !strings.Contains(respStr, `"xDebug":"<BOXLITE_SECRET:openai>"`) {
		t.Errorf("expected verbatim placeholder in X-Debug, got response: %s", respStr)
	}

	// Body must stay unchanged: Must keep verbatim placeholder.
	if strings.Contains(respStr, `"body":"{\"echo\":\"sk-real-openai-key\"}"`) {
		t.Errorf("LEAK: secret was written into the request body! Response: %s", respStr)
	}
	if !strings.Contains(respStr, `"body":"{\"echo\":\"<BOXLITE_SECRET:openai>\"}"`) {
		t.Errorf("expected verbatim placeholder in body, got response: %s", respStr)
	}

	// Authorization was overwritten with Bearer + real value
	if !strings.Contains(respStr, `"auth":"Bearer sk-real-openai-key"`) {
		t.Errorf("expected Authorization to be overwritten with 'Bearer sk-real-openai-key', got: %s", respStr)
	}

	// x-goog-api-key was overwritten with verbatim real value
	if !strings.Contains(respStr, `"googKey":"AIza-real-key"`) {
		t.Errorf("expected x-goog-api-key to be overwritten with 'AIza-real-key', got: %s", respStr)
	}
}

func TestMitmProxy_HeaderInjection_RequiresRequestHeader(t *testing.T) {
	for _, tc := range []struct {
		name       string
		header     string
		present    bool
		connection bool
	}{
		{name: "anonymous", header: "Authorization"},
		{name: "missing custom header", header: "x-api-key"},
		{name: "empty authorization", header: "authorization", present: true},
		{name: "empty custom header", header: "x-api-key", present: true},
		{name: "hop by hop authorization", header: "Authorization", present: true, connection: true},
		{name: "connection token alone", header: "Authorization", connection: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			ca := newTestCA(t)
			addr, cleanup := startTestUpstream(t, func(w http.ResponseWriter, r *http.Request) {
				want := ""
				if tc.present {
					want = "real-key"
					if strings.EqualFold(tc.header, "Authorization") {
						want = "Bearer " + want
					}
				}
				_, present := r.Header[http.CanonicalHeaderKey(tc.header)]
				if present != tc.present || r.Header.Get(tc.header) != want {
					t.Errorf("upstream %s: present=%v value=%q, want present=%v value=%q", tc.header, present, r.Header.Get(tc.header), tc.present, want)
				}
				w.WriteHeader(http.StatusNoContent)
			})
			defer cleanup()
			template := "{value}"
			if strings.EqualFold(tc.header, "Authorization") {
				template = "Bearer {value}"
			}
			client := dialThroughMITM(t, ca, "api.example.com", addr, []SecretConfig{{Headers: map[string]string{tc.header: template}, Value: "real-key"}})
			ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
			defer cancel()
			req, err := http.NewRequestWithContext(ctx, "GET", "https://api.example.com/public", nil)
			if err != nil {
				t.Fatal(err)
			}
			req.Header.Set("X-Unrelated", "dummy")
			if tc.present {
				req.Header.Set(tc.header, "")
			}
			if tc.connection {
				req.Header.Set("Connection", tc.header)
			}
			resp, err := client.Do(req)
			if err != nil {
				t.Fatal(err)
			}
			resp.Body.Close()
		})
	}
}
