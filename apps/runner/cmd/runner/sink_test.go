// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package main

import (
	"io"
	"log/slog"
	"net/http"
	"sync"
	"sync/atomic"
	"testing"
	"time"
)

// The sink logs one startup line; send it nowhere so the test output stays clean.
var sinkLogger = slog.New(slog.NewTextHandler(io.Discard, nil))

func probe(t *testing.T, method, url string) (int, string) {
	t.Helper()
	req, err := http.NewRequest(method, url, nil)
	if err != nil {
		t.Fatalf("build request: %v", err)
	}
	resp, err := http.DefaultClient.Do(req)
	if err != nil {
		t.Fatalf("%s %s: %v", method, url, err)
	}
	defer resp.Body.Close()
	body, err := io.ReadAll(resp.Body)
	if err != nil {
		t.Fatalf("read body: %v", err)
	}
	return resp.StatusCode, string(body)
}

func TestBenchmarkSink(t *testing.T) {
	server, err := startBenchmarkSink(sinkLogger)
	if err != nil {
		t.Fatalf("startBenchmarkSink: %v", err)
	}
	defer server.Close()
	if addr := server.Addr; addr != "" {
		t.Fatalf("server Addr=%q, want empty: the listener owns the address", addr)
	}
	base := "http://" + benchmarkSinkAddr

	t.Run("answers GET /ping with exactly 200 and ok", func(t *testing.T) {
		status, body := probe(t, http.MethodGet, base+"/ping")
		if status != http.StatusOK {
			t.Fatalf("GET /ping status=%d, want 200", status)
		}
		if body != "ok" {
			t.Fatalf("GET /ping body=%q, want exactly \"ok\"", body)
		}
	})

	t.Run("rejects non-GET with 405", func(t *testing.T) {
		for _, method := range []string{http.MethodPost, http.MethodPut, http.MethodDelete} {
			status, _ := probe(t, method, base+"/ping")
			if status != http.StatusMethodNotAllowed {
				t.Fatalf("%s /ping status=%d, want 405", method, status)
			}
		}
	})

	t.Run("answers unknown paths with 404", func(t *testing.T) {
		for _, path := range []string{"/", "/health", "/ping/extra"} {
			status, _ := probe(t, http.MethodGet, base+path)
			if status != http.StatusNotFound {
				t.Fatalf("GET %s status=%d, want 404", path, status)
			}
		}
	})

	// Boxes probe over short connections (BusyBox wget sends Connection: close),
	// so every request here opens its own TCP connection. 200 clients × 25
	// requests covers the worst burst the b2000 fleet can produce (every box
	// probing at once) with 2.5× headroom.
	t.Run("survives 200 concurrent short-connection clients", func(t *testing.T) {
		const (
			clients   = 200
			perClient = 25
		)
		client := &http.Client{Transport: &http.Transport{DisableKeepAlives: true}}
		var failures atomic.Int64
		var wg sync.WaitGroup
		started := time.Now()
		for range clients {
			wg.Add(1)
			go func() {
				defer wg.Done()
				for range perClient {
					resp, err := client.Get(base + "/ping")
					if err != nil {
						failures.Add(1)
						continue
					}
					body, err := io.ReadAll(resp.Body)
					_ = resp.Body.Close()
					if err != nil || resp.StatusCode != http.StatusOK || string(body) != "ok" {
						failures.Add(1)
					}
				}
			}()
		}
		wg.Wait()
		elapsed := time.Since(started)
		total := int64(clients * perClient)
		t.Logf("%d short-connection requests in %s (%.0f QPS), %d failures",
			total, elapsed.Round(time.Millisecond), float64(total)/elapsed.Seconds(), failures.Load())
		if got := failures.Load(); got != 0 {
			t.Fatalf("%d of %d probe requests failed", got, total)
		}
	})
}
