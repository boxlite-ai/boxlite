// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package runtimelogs

import (
	"context"
	"encoding/json"
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"github.com/klauspost/compress/zstd"
)

func TestFairQueueCausalityOrderAndMemoryBounds(t *testing.T) {
	// Small queue: holds ~2 normal entries (each ~106 bytes) + in-flight accounting.
	q := NewFairQueue(QueueConfig{
		MaxTotalBytes:   260,
		MaxOrgBytes:     260,
		MaxBatchRecords: 1,
		MaxBatchBytes:   200,
	})

	// Enqueue A and B.
	if dropped := q.Enqueue("org-1", "box-1", 1, []Entry{
		{TimestampMS: 1000, Source: "main", Stream: "stdout", ExecutionID: "m", Body: "msg-A"},
		{TimestampMS: 1001, Source: "main", Stream: "stdout", ExecutionID: "m", Body: "msg-B"},
	}); dropped != 0 {
		t.Fatalf("expected 0 dropped for A/B, got %d", dropped)
	}

	// Dequeue A (in flight, seq=1). Memory still counts A + B.
	batchA, _ := q.Dequeue(time.Now())
	if batchA == nil || len(batchA.Records) != 1 || batchA.Records[0].Seq != 1 || batchA.Records[0].Entry.Body != "msg-A" {
		t.Fatalf("unexpected batchA: %+v", batchA)
	}

	// Enqueue C while A is in flight and B is queued -> exceeds 260 bytes -> C dropped into tailGap AFTER B.
	if dropped := q.Enqueue("org-1", "box-1", 1, []Entry{
		{TimestampMS: 1002, Source: "main", Stream: "stdout", ExecutionID: "m", Body: "msg-C-dropped"},
	}); dropped != 1 {
		t.Fatalf("expected 1 dropped for C, got %d", dropped)
	}

	// Permanent reject on A -> inserts headGap(A) BEFORE B, never reusing seq=1.
	if droppedGap := q.HandlePermanentReject("box-1", 1, 1003); droppedGap {
		t.Fatalf("A was not a pure gap batch")
	}

	// Next dequeue must be gap(A) with seq=2, followed by B with seq=3, then gap(C) with seq=4!
	q.MarkClosed("box-1", 1)
	var got []SequencedRecord
	for {
		b, _ := q.Dequeue(time.Now())
		if b == nil {
			break
		}
		got = append(got, b.Records...)
		q.AckSuccess("box-1", 1)
	}

	if len(got) != 3 {
		t.Fatalf("expected [gap(A), B, gap(C)], got %d records: %+v", len(got), got)
	}
	if got[0].Seq != 2 || got[0].Entry.GapReason != "collector_rejected" || *got[0].Entry.DroppedRecords != 1 {
		t.Fatalf("expected gap(A) at seq 2, got %+v", got[0])
	}
	if got[1].Seq != 3 || got[1].Entry.Body != "msg-B" {
		t.Fatalf("expected B at seq 3, got %+v", got[1])
	}
	if got[2].Seq != 4 || got[2].Entry.GapReason != "runner_queue_full" || *got[2].Entry.DroppedRecords != 1 {
		t.Fatalf("expected gap(C) at seq 4, got %+v", got[2])
	}
	total, orgs := q.Stats()
	if total != 0 || len(orgs) != 0 {
		t.Fatalf("expected zero residual bytes, got total=%d orgs=%v", total, orgs)
	}
}

func TestFairQueueOrgFairnessAndPerOrgCap(t *testing.T) {
	q := NewFairQueue(QueueConfig{
		MaxTotalBytes:   10_000,
		MaxOrgBytes:     300, // cap per org so noisy org cannot starve neighbor
		MaxBatchRecords: 1,
		MaxBatchBytes:   1000,
	})

	// Flood org-noisy beyond its 300B per-org cap.
	var noisyDropped uint64
	for i := 0; i < 10; i++ {
		noisyDropped += q.Enqueue("org-noisy", "box-n", 1, []Entry{
			{TimestampMS: int64(1000 + i), Source: "main", Stream: "stdout", Body: strings.Repeat("x", 60)},
		})
	}
	if noisyDropped == 0 {
		t.Fatalf("expected noisy org to hit per-org cap")
	}

	// Healthy neighbor org-quiet still has full room inside global 10KB cap.
	if d := q.Enqueue("org-quiet", "box-q", 1, []Entry{
		{TimestampMS: 2000, Source: "main", Stream: "stdout", Body: "neighbor-ok"},
	}); d != 0 {
		t.Fatalf("noisy org must not block neighbor org, dropped=%d", d)
	}

	// Round-robin must interleave org-noisy and org-quiet.
	b1, _ := q.Dequeue(time.Now())
	b2, _ := q.Dequeue(time.Now())
	if b1 == nil || b2 == nil || b1.OrgID == b2.OrgID {
		t.Fatalf("expected round-robin across orgs, got b1=%v b2=%v", b1, b2)
	}
}

func TestUploaderRetriesFrozenSeqAndHandlesRejects(t *testing.T) {
	var attempts atomic.Int32
	var seenSeqs []uint64
	var seenEpochs []uint32

	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Header.Get("Authorization") != "Bearer runner-secret" {
			w.WriteHeader(http.StatusUnauthorized)
			return
		}
		if r.Header.Get("Content-Encoding") != "zstd" {
			w.WriteHeader(http.StatusUnsupportedMediaType)
			return
		}
		dec, err := zstd.NewReader(r.Body)
		if err != nil {
			w.WriteHeader(http.StatusBadRequest)
			return
		}
		raw, _ := io.ReadAll(dec)
		dec.Close()

		var req otlpExportLogsRequest
		if err := json.Unmarshal(raw, &req); err != nil {
			w.WriteHeader(http.StatusBadRequest)
			return
		}
		for _, rl := range req.ResourceLogs {
			var ep uint32
			for _, a := range rl.Resource.Attributes {
				if a.Key == AttrLogEpoch && a.Value.IntValue != nil && *a.Value.IntValue == "7" {
					ep = 7
				}
			}
			for _, sl := range rl.ScopeLogs {
				for _, lr := range sl.LogRecords {
					for _, a := range lr.Attributes {
						if a.Key == AttrLogSeq && a.Value.IntValue != nil {
							seenEpochs = append(seenEpochs, ep)
							if *a.Value.IntValue == "1" {
								seenSeqs = append(seenSeqs, 1)
							}
						}
					}
				}
			}
		}

		n := attempts.Add(1)
		if n == 1 {
			w.Header().Set("Retry-After", "0")
			w.WriteHeader(http.StatusTooManyRequests)
			return
		}
		w.WriteHeader(http.StatusOK)
	}))
	defer srv.Close()

	q := NewFairQueue(QueueConfig{})
	q.Enqueue("org-1", "box-1", 7, []Entry{
		{TimestampMS: 1700000000000, Source: "main", Stream: "stdout", ExecutionID: "m", Body: "hello"},
	})
	q.MarkClosed("box-1", 7)

	u := NewUploader(q, UploaderConfig{
		Endpoint:    srv.URL,
		RunnerToken: "runner-secret",
		Workers:     1,
	})
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	u.Start(ctx)

	drainCtx, drainCancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer drainCancel()
	u.Shutdown(drainCtx)

	if attempts.Load() != 2 {
		t.Fatalf("expected 2 attempts (429 then 200), got %d", attempts.Load())
	}
	if len(seenSeqs) != 2 || seenSeqs[0] != 1 || seenSeqs[1] != 1 {
		t.Fatalf("retry must preserve frozen seq=1, got %v", seenSeqs)
	}
	if len(seenEpochs) != 2 || seenEpochs[0] != 7 || seenEpochs[1] != 7 {
		t.Fatalf("retry must preserve frozen epoch=7, got %v", seenEpochs)
	}
	if q.HasPending() {
		t.Fatalf("queue must be empty after 200 ACK")
	}
}

func TestUploaderStopsOnStaleEpoch409(t *testing.T) {
	var attempts atomic.Int32
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		attempts.Add(1)
		w.WriteHeader(http.StatusConflict)
	}))
	defer srv.Close()

	q := NewFairQueue(QueueConfig{})
	q.Enqueue("org-1", "box-stale", 1, []Entry{
		{TimestampMS: 1700000000000, Source: "main", Stream: "stdout", Body: "stale"},
	})

	u := NewUploader(q, UploaderConfig{
		Endpoint:    srv.URL,
		RunnerToken: "tok",
		Workers:     1,
	})
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	u.Start(ctx)

	drainCtx, drainCancel := context.WithTimeout(context.Background(), 3*time.Second)
	defer drainCancel()
	u.Shutdown(drainCtx)

	if attempts.Load() != 1 {
		t.Fatalf("expected 409 to abort immediately without retries, got %d attempts", attempts.Load())
	}
	if q.HasPending() {
		t.Fatalf("aborted epoch must release queue")
	}
}
