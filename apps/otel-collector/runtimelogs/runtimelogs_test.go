// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package runtimelogs

import (
	"bytes"
	"context"
	"encoding/json"
	"io"
	"net/http"
	"net/http/httptest"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/klauspost/compress/zstd"
)

type stubAuth struct {
	fn func(ctx context.Context, token, boxID string, epoch uint32) (*AuthResult, error)
}

func (s stubAuth) Authorize(ctx context.Context, token, boxID string, epoch uint32) (*AuthResult, error) {
	return s.fn(ctx, token, boxID, epoch)
}

func makeZstdOTLP(t *testing.T, boxID string, epoch uint32, records []map[string]any) []byte {
	t.Helper()
	doc := map[string]any{
		"resourceLogs": []map[string]any{
			{
				"resource": map[string]any{
					"attributes": []map[string]any{
						{"key": "box.id", "value": map[string]any{"stringValue": boxID}},
						{"key": "box.log.epoch", "value": map[string]any{"intValue": strconv.FormatUint(uint64(epoch), 10)}},
					},
				},
				"scopeLogs": []map[string]any{
					{"logRecords": records},
				},
			},
		},
	}
	raw, err := json.Marshal(doc)
	if err != nil {
		t.Fatal(err)
	}
	enc, err := zstd.NewWriter(nil)
	if err != nil {
		t.Fatal(err)
	}
	defer enc.Close()
	return enc.EncodeAll(raw, nil)
}

func makeRec(seq uint64, source, stream, body, gapReason string) map[string]any {
	attrs := []map[string]any{
		{"key": "box.log.seq", "value": map[string]any{"intValue": strconv.FormatUint(seq, 10)}},
		{"key": "box.log.source", "value": map[string]any{"stringValue": source}},
		{"key": "box.log.stream", "value": map[string]any{"stringValue": stream}},
		{"key": "box.log.execution_id", "value": map[string]any{"stringValue": "exec-1"}},
		{"key": "box.log.is_partial", "value": map[string]any{"boolValue": false}},
		{"key": "box.log.is_truncated", "value": map[string]any{"boolValue": false}},
	}
	if gapReason != "" {
		attrs = append(attrs,
			map[string]any{"key": "box.log.gap_reason", "value": map[string]any{"stringValue": gapReason}},
			map[string]any{"key": "box.log.dropped_records", "value": map[string]any{"intValue": "12"}},
		)
	}
	return map[string]any{
		"timeUnixNano": strconv.FormatInt(time.Now().UTC().UnixNano(), 10),
		"body":         map[string]any{"stringValue": body},
		"attributes":   attrs,
	}
}

func TestIngestCoalescesConfirmsClickHouseAndIsolatesCustomerOTLP(t *testing.T) {
	var chCalls atomic.Int32
	var chMu sync.Mutex
	var chRows []BoxLogRow

	chSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Query().Get("async_insert") != "1" || r.URL.Query().Get("wait_for_async_insert") != "1" {
			t.Errorf("missing async_insert/wait_for_async_insert: %s", r.URL.RawQuery)
		}
		if r.Header.Get("Content-Encoding") != "zstd" {
			t.Errorf("expected zstd ClickHouse insert, got %q", r.Header.Get("Content-Encoding"))
		}
		if r.Header.Get("X-ClickHouse-User") != "box_logs_writer" {
			t.Errorf("expected box_logs_writer user")
		}
		dec, err := zstd.NewReader(r.Body)
		if err != nil {
			w.WriteHeader(http.StatusBadRequest)
			return
		}
		raw, _ := io.ReadAll(dec)
		dec.Close()

		chMu.Lock()
		for _, line := range strings.Split(strings.TrimSpace(string(raw)), "\n") {
			if line == "" {
				continue
			}
			var row BoxLogRow
			if err := json.Unmarshal([]byte(line), &row); err != nil {
				t.Errorf("bad JSONEachRow: %v", err)
			}
			chRows = append(chRows, row)
		}
		chMu.Unlock()
		chCalls.Add(1)
		w.WriteHeader(http.StatusOK)
	}))
	defer chSrv.Close()

	// Customer OTLP server that ALWAYS returns 500 — must NOT fail ClickHouse 200 ACK!
	var customerHits atomic.Int32
	custSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Header.Get("X-Customer-Secret") != "super-secret" {
			t.Errorf("missing decrypted customer header")
		}
		body, _ := io.ReadAll(r.Body)
		if strings.Contains(string(body), "rate_limited") {
			t.Errorf("internal gap record must be filtered before customer OTLP export")
		}
		customerHits.Add(1)
		w.WriteHeader(http.StatusInternalServerError)
	}))
	defer custSrv.Close()

	writer, err := NewClickHouseWriter(ClickHouseWriterConfig{
		Endpoint:      chSrv.URL,
		Username:      "box_logs_writer",
		Password:      "pw",
		FlushInterval: 30 * time.Millisecond,
	})
	if err != nil {
		t.Fatal(err)
	}
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	writer.Start(ctx)
	defer writer.Shutdown(context.Background())

	forwarder := NewCustomerOTLPForwarder(16, 2, &http.Client{Timeout: time.Second}, nil)
	forwarder.Start(ctx)
	defer forwarder.Shutdown()

	auth := stubAuth{
		fn: func(_ context.Context, token, boxID string, epoch uint32) (*AuthResult, error) {
			if token != "runner-tok" {
				return nil, &AuthError{StatusCode: http.StatusUnauthorized, Message: "bad token"}
			}
			if epoch < 2 {
				return nil, &AuthError{StatusCode: http.StatusConflict, Message: "stale epoch"}
			}
			return &AuthResult{
				OrganizationID:  "org-trusted",
				BoxID:           boxID,
				RunnerID:        "runner-1",
				Epoch:           epoch,
				MainLogsEnabled: true,
				ExecLogsEnabled: false,
				OtelConfig: &CustomerOtelConfig{
					Endpoint: custSrv.URL,
					Headers:  map[string]string{"X-Customer-Secret": "super-secret"},
				},
			}, nil
		},
	}

	handler := NewIngestHandler(HandlerConfig{MaxRecordsPerRequest: 10}, auth, writer, forwarder, nil)
	ingestSrv := httptest.NewServer(handler)
	defer ingestSrv.Close()

	// 1. Authorized main log + gap record -> 200 OK even while customer OTLP fails 500!
	payload := makeZstdOTLP(t, "box-1", 2, []map[string]any{
		makeRec(1, "main", "stdout", "hello main", ""),
		makeRec(2, "main", "stdout", "", "rate_limited"),
	})
	req, _ := http.NewRequest(http.MethodPost, ingestSrv.URL+"/v1/logs", bytes.NewReader(payload))
	req.Header.Set("Authorization", "Bearer runner-tok")
	req.Header.Set("Content-Encoding", "zstd")
	req.Header.Set("X-BoxLite-Box-Id", "box-1")
	req.Header.Set("X-BoxLite-Log-Epoch", "2")
	resp, err := http.DefaultClient.Do(req)
	if err != nil {
		t.Fatal(err)
	}
	resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("expected 200 OK, got %d", resp.StatusCode)
	}

	// 2. Duplicate retry of same batch (simulated lost ACK) -> 200 OK, no second ClickHouse insert!
	req2, _ := http.NewRequest(http.MethodPost, ingestSrv.URL+"/v1/logs", bytes.NewReader(payload))
	req2.Header.Set("Authorization", "Bearer runner-tok")
	req2.Header.Set("Content-Encoding", "zstd")
	resp2, _ := http.DefaultClient.Do(req2)
	resp2.Body.Close()
	if resp2.StatusCode != http.StatusOK {
		t.Fatalf("expected idempotent 200 OK, got %d", resp2.StatusCode)
	}
	if chCalls.Load() != 1 {
		t.Fatalf("expected 1 ClickHouse insert after idempotent retry, got %d", chCalls.Load())
	}

	// 3. Unauthorized exec source when org is main-only -> 403 Forbidden!
	execPayload := makeZstdOTLP(t, "box-1", 2, []map[string]any{
		makeRec(3, "exec", "stdout", "secret exec", ""),
	})
	req3, _ := http.NewRequest(http.MethodPost, ingestSrv.URL+"/v1/logs", bytes.NewReader(execPayload))
	req3.Header.Set("Authorization", "Bearer runner-tok")
	req3.Header.Set("Content-Encoding", "zstd")
	resp3, _ := http.DefaultClient.Do(req3)
	resp3.Body.Close()
	if resp3.StatusCode != http.StatusForbidden {
		t.Fatalf("expected 403 for unauthorized exec source, got %d", resp3.StatusCode)
	}

	// 4. Stale epoch -> 409 Conflict!
	stalePayload := makeZstdOTLP(t, "box-1", 1, []map[string]any{
		makeRec(1, "main", "stdout", "old", ""),
	})
	req4, _ := http.NewRequest(http.MethodPost, ingestSrv.URL+"/v1/logs", bytes.NewReader(stalePayload))
	req4.Header.Set("Authorization", "Bearer runner-tok")
	req4.Header.Set("Content-Encoding", "zstd")
	resp4, _ := http.DefaultClient.Do(req4)
	resp4.Body.Close()
	if resp4.StatusCode != http.StatusConflict {
		t.Fatalf("expected 409 for stale epoch, got %d", resp4.StatusCode)
	}

	// Verify ClickHouse received trusted organization_id and exact 2 rows.
	chMu.Lock()
	defer chMu.Unlock()
	if len(chRows) != 2 {
		t.Fatalf("expected 2 ClickHouse rows, got %d", len(chRows))
	}
	if chRows[0].OrganizationID != "org-trusted" || chRows[0].Body != "hello main" || chRows[0].Seq != 1 {
		t.Fatalf("unexpected row 0: %+v", chRows[0])
	}
	if chRows[1].GapReason != "rate_limited" || chRows[1].DroppedRecords == nil || *chRows[1].DroppedRecords != 12 || chRows[1].DroppedBytes != nil {
		t.Fatalf("unexpected gap row 1: %+v", chRows[1])
	}

	// Give customer OTLP worker a moment to attempt delivery asynchronously.
	deadline := time.Now().Add(2 * time.Second)
	for time.Now().Before(deadline) && customerHits.Load() == 0 {
		time.Sleep(20 * time.Millisecond)
	}
	if customerHits.Load() == 0 {
		t.Fatalf("expected async customer OTLP forwarder to attempt delivery")
	}
}

func TestClickHouseOutageReturns503AndRateLimitReturns429(t *testing.T) {
	chSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		w.WriteHeader(http.StatusServiceUnavailable)
	}))
	defer chSrv.Close()

	writer, err := NewClickHouseWriter(ClickHouseWriterConfig{
		Endpoint:           chSrv.URL,
		MaxReplicas:        2,
		TotalRecordsPerSec: 4, // 2/s per replica
		MaxBatchRows:       2,
		FlushInterval:      20 * time.Millisecond,
	})
	if err != nil {
		t.Fatal(err)
	}
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	writer.Start(ctx)
	defer writer.Shutdown(context.Background())

	auth := stubAuth{
		fn: func(_ context.Context, _, boxID string, epoch uint32) (*AuthResult, error) {
			return &AuthResult{
				OrganizationID:  "org-1",
				BoxID:           boxID,
				RunnerID:        "r1",
				Epoch:           epoch,
				MainLogsEnabled: true,
			}, nil
		},
	}

	handler := NewIngestHandler(HandlerConfig{MaxRecordsPerRequest: 2}, auth, writer, nil, nil)
	srv := httptest.NewServer(handler)
	defer srv.Close()

	// Exceeding MaxRecordsPerRequest (3 > 2) -> 413.
	big := makeZstdOTLP(t, "box-1", 1, []map[string]any{
		makeRec(1, "main", "stdout", "a", ""),
		makeRec(2, "main", "stdout", "b", ""),
		makeRec(3, "main", "stdout", "c", ""),
	})
	rBig, _ := http.NewRequest(http.MethodPost, srv.URL+"/v1/logs", bytes.NewReader(big))
	rBig.Header.Set("Authorization", "Bearer t")
	rBig.Header.Set("Content-Encoding", "zstd")
	resBig, _ := http.DefaultClient.Do(rBig)
	resBig.Body.Close()
	if resBig.StatusCode != http.StatusRequestEntityTooLarge {
		t.Fatalf("expected 413 for record limit, got %d", resBig.StatusCode)
	}

	// ClickHouse returning 503 -> Runner gets 503.
	okBatch := makeZstdOTLP(t, "box-1", 1, []map[string]any{
		makeRec(1, "main", "stdout", "a", ""),
		makeRec(2, "main", "stdout", "b", ""),
	})
	r1, _ := http.NewRequest(http.MethodPost, srv.URL+"/v1/logs", bytes.NewReader(okBatch))
	r1.Header.Set("Authorization", "Bearer t")
	r1.Header.Set("Content-Encoding", "zstd")
	res1, _ := http.DefaultClient.Do(r1)
	res1.Body.Close()
	if res1.StatusCode != http.StatusServiceUnavailable {
		t.Fatalf("expected 503 on ClickHouse outage, got %d", res1.StatusCode)
	}

	// Burst exhausted -> next request immediately gets 429 with Retry-After!
	r2, _ := http.NewRequest(http.MethodPost, srv.URL+"/v1/logs", bytes.NewReader(okBatch))
	r2.Header.Set("Authorization", "Bearer t")
	r2.Header.Set("Content-Encoding", "zstd")
	res2, _ := http.DefaultClient.Do(r2)
	res2.Body.Close()
	if res2.StatusCode != http.StatusTooManyRequests || res2.Header.Get("Retry-After") == "" {
		t.Fatalf("expected 429 with Retry-After, got status=%d retry-after=%q", res2.StatusCode, res2.Header.Get("Retry-After"))
	}
}
