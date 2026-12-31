// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package runtimelogs

import (
	"context"
	"encoding/json"
	"fmt"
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
		FlushInterval:     time.Hour,
		HTTPClient:        httpClient,
	})

	if dropped := mgr.Enqueue("box-1", []Entry{{TimestampNS: 1_700_000_000_000_000_001, Source: "main", Stream: "stdout", Body: "hello"}}); dropped != 0 {
		t.Fatalf("unexpected drop: %d", dropped)
	}
	if dropped := mgr.Enqueue("box-2", []Entry{
		{TimestampNS: 1_700_000_000_000_000_002, Source: "main", Stream: "stdout", Body: "world"},
		{TimestampNS: 1_700_000_000_000_000_003, Source: "main", Stream: "stdout", Body: strings.Repeat("x", 200)},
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

type blockingBatchReader struct{}

func (blockingBatchReader) NextBatch(ctx context.Context) ([]Entry, error) {
	<-ctx.Done()
	return nil, ctx.Err()
}

func (blockingBatchReader) Close() error { return nil }

func TestManagerShutdownMultipleReadersDoesNotDeadlock(t *testing.T) {
	httpClient := &http.Client{
		Transport: roundTripFunc(func(_ *http.Request) (*http.Response, error) {
			return &http.Response{StatusCode: http.StatusOK, Header: make(http.Header), Body: io.NopCloser(strings.NewReader(""))}, nil
		}),
	}

	mgr := NewManager(context.Background(), ManagerConfig{
		CollectorEndpoint: "http://collector.test:4318",
		FlushInterval:     20 * time.Millisecond,
		HTTPClient:        httpClient,
	})
	mgr.AttachReader("box-a", blockingBatchReader{})
	mgr.AttachReader("box-b", blockingBatchReader{})
	mgr.AttachReader("box-c", blockingBatchReader{})

	done := make(chan struct{})
	go func() {
		mgr.Shutdown(150 * time.Millisecond)
		close(done)
	}()

	select {
	case <-done:
	case <-time.After(2 * time.Second):
		t.Fatal("Shutdown deadlocked waiting for multiple active readers")
	}
}

func TestManagerShutdownDrainsAfterParentContextCanceled(t *testing.T) {
	var delivered atomic.Int32
	httpClient := &http.Client{
		Transport: roundTripFunc(func(r *http.Request) (*http.Response, error) {
			if r.Context().Err() != nil {
				return nil, r.Context().Err()
			}
			delivered.Add(1)
			return &http.Response{StatusCode: http.StatusOK, Header: make(http.Header), Body: io.NopCloser(strings.NewReader(""))}, nil
		}),
	}

	parentCtx, parentCancel := context.WithCancel(context.Background())
	mgr := NewManager(parentCtx, ManagerConfig{
		CollectorEndpoint: "http://collector.test:4318",
		FlushInterval:     time.Hour, // only explicit Shutdown wake should flush
		HTTPClient:        httpClient,
	})

	mgr.Enqueue("box-tail", []Entry{{TimestampNS: 2_000_000_000, Source: "main", Stream: "stdout", Body: "final line"}})
	parentCancel()
	// Give cancellation a moment to propagate if uploadLoop were mistakenly bound to parentCtx.
	time.Sleep(25 * time.Millisecond)

	start := time.Now()
	mgr.Shutdown(2 * time.Second)
	if elapsed := time.Since(start); elapsed > time.Second {
		t.Fatalf("Shutdown stalled %v instead of draining promptly", elapsed)
	}
	if delivered.Load() != 1 {
		t.Fatalf("expected final batch to be uploaded after parent cancel, got %d deliveries", delivered.Load())
	}
	if mgr.QueuedBytes() != 0 {
		t.Fatalf("expected queue drained, got %d bytes", mgr.QueuedBytes())
	}
}

func TestManagerTakeBatchCapsDistinctBoxesAt128(t *testing.T) {
	var mu sync.Mutex
	var batchBoxCounts []int

	httpClient := &http.Client{
		Transport: roundTripFunc(func(r *http.Request) (*http.Response, error) {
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
			if len(req.ResourceLogs) > 128 {
				return &http.Response{StatusCode: http.StatusBadRequest, Header: make(http.Header), Body: io.NopCloser(strings.NewReader(""))}, nil
			}
			mu.Lock()
			batchBoxCounts = append(batchBoxCounts, len(req.ResourceLogs))
			mu.Unlock()
			return &http.Response{StatusCode: http.StatusOK, Header: make(http.Header), Body: io.NopCloser(strings.NewReader(""))}, nil
		}),
	}

	mgr := NewManager(context.Background(), ManagerConfig{
		CollectorEndpoint: "http://collector.test:4318",
		FlushInterval:     time.Hour,
		HTTPClient:        httpClient,
	})
	for i := 0; i < 150; i++ {
		mgr.Enqueue(fmt.Sprintf("box-%03d", i), []Entry{{TimestampNS: int64(1_000_000_000 + i), Source: "main", Stream: "stdout", Body: "hi"}})
	}

	mgr.Shutdown(5 * time.Second)

	mu.Lock()
	defer mu.Unlock()
	if len(batchBoxCounts) != 2 || batchBoxCounts[0] != 128 || batchBoxCounts[1] != 22 {
		t.Fatalf("expected batches of [128 22] distinct boxes, got %v", batchBoxCounts)
	}
}
