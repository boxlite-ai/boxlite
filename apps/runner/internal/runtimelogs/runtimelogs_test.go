// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package runtimelogs

import (
	"context"
	"encoding/json"
	"io"
	"net/http"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/klauspost/compress/zstd"
)

type roundTripFunc func(*http.Request) (*http.Response, error)

func (f roundTripFunc) RoundTrip(r *http.Request) (*http.Response, error) { return f(r) }

func TestManagerGlobalCapMultiBoxBatchAndRetry(t *testing.T) {
	var attempts atomic.Int32
	var mu sync.Mutex
	var receivedBoxes []string

	httpClient := &http.Client{
		Transport: roundTripFunc(func(r *http.Request) (*http.Response, error) {
			if r.Header.Get(HeaderMarker) != HeaderMarkerValue || r.Header.Get("Authorization") != "Bearer tok" {
				return &http.Response{StatusCode: http.StatusUnauthorized, Header: make(http.Header), Body: io.NopCloser(strings.NewReader(""))}, nil
			}
			dec, err := zstd.NewReader(r.Body)
			if err != nil {
				return &http.Response{StatusCode: http.StatusBadRequest, Header: make(http.Header), Body: io.NopCloser(strings.NewReader(""))}, nil
			}
			raw, _ := io.ReadAll(dec)
			dec.Close()

			var req otlpExportLogsRequest
			if err := json.Unmarshal(raw, &req); err != nil {
				return &http.Response{StatusCode: http.StatusBadRequest, Header: make(http.Header), Body: io.NopCloser(strings.NewReader(""))}, nil
			}
			if attempts.Add(1) == 1 {
				return &http.Response{StatusCode: http.StatusTooManyRequests, Header: make(http.Header), Body: io.NopCloser(strings.NewReader(""))}, nil
			}
			mu.Lock()
			for _, rl := range req.ResourceLogs {
				for _, a := range rl.Resource.Attributes {
					if a.Key == AttrBoxID && a.Value.StringValue != nil {
						receivedBoxes = append(receivedBoxes, *a.Value.StringValue)
					}
				}
			}
			mu.Unlock()
			return &http.Response{StatusCode: http.StatusOK, Header: make(http.Header), Body: io.NopCloser(strings.NewReader(""))}, nil
		}),
	}

	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	mgr := NewManager(ctx, ManagerConfig{
		CollectorEndpoint: "http://collector.test:4318",
		RunnerToken:       "tok",
		MaxQueueBytes:     220, // fits 2 entries (~80B each), drops 3rd
		FlushInterval:     50 * time.Millisecond,
		HTTPClient:        httpClient,
	})

	if dropped := mgr.Enqueue("box-1", []Entry{{TimestampMS: 1000, Source: "main", Stream: "stdout", Body: "hello"}}); dropped != 0 {
		t.Fatalf("unexpected drop: %d", dropped)
	}
	if dropped := mgr.Enqueue("box-2", []Entry{
		{TimestampMS: 1001, Source: "main", Stream: "stdout", Body: "world"},
		{TimestampMS: 1002, Source: "main", Stream: "stdout", Body: strings.Repeat("x", 200)},
	}); dropped != 1 {
		t.Fatalf("expected 1 dropped entry over global cap, got %d", dropped)
	}

	mgr.Shutdown(5 * time.Second)

	if attempts.Load() != 2 {
		t.Fatalf("expected 2 attempts (429 retry then 200), got %d", attempts.Load())
	}
	mu.Lock()
	defer mu.Unlock()
	if len(receivedBoxes) != 2 {
		t.Fatalf("expected multi-box batch with 2 boxes, got %v", receivedBoxes)
	}
	if mgr.QueuedBytes() != 0 {
		t.Fatalf("expected drained queue, got %d bytes", mgr.QueuedBytes())
	}
}
