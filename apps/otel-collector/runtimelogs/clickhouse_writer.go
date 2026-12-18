// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package runtimelogs

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"strings"
	"sync"
	"time"

	"github.com/klauspost/compress/zstd"
	"golang.org/x/time/rate"
)

// BoxLogRow matches the 15-column `box_runtime.box_logs` ClickHouse schema.
type BoxLogRow struct {
	OrganizationID string  `json:"organization_id"`
	BoxID          string  `json:"box_id"`
	Epoch          uint32  `json:"epoch"`
	Seq            uint64  `json:"seq"`
	Timestamp      string  `json:"timestamp"`
	ExpiresAt      string  `json:"expires_at"`
	Source         string  `json:"source"`
	Stream         string  `json:"stream"`
	ExecutionID    string  `json:"execution_id"`
	IsPartial      bool    `json:"is_partial"`
	IsTruncated    bool    `json:"is_truncated"`
	GapReason      string  `json:"gap_reason"`
	DroppedRecords *uint64 `json:"dropped_records"`
	DroppedBytes   *uint64 `json:"dropped_bytes"`
	Body           string  `json:"body"`
}

// ClickHouseWriterConfig configures cross-runner batching and per-replica ClickHouse budget.
type ClickHouseWriterConfig struct {
	Endpoint            string
	Database            string
	Table               string
	Username            string
	Password            string
	MaxReplicas         int
	TotalBytesPerSec    float64
	TotalRecordsPerSec  float64
	FlushInterval       time.Duration
	MaxBatchRows        int
	MaxBatchBytes       int
	MaxPendingRows      int
	HTTPTimeout         time.Duration
	IdempotencyCacheTTL time.Duration
	HTTPClient          *http.Client
}

func (c ClickHouseWriterConfig) withDefaults() ClickHouseWriterConfig {
	if c.Database == "" {
		c.Database = "box_runtime"
	}
	if c.Table == "" {
		c.Table = "box_logs"
	}
	if c.MaxReplicas <= 0 {
		c.MaxReplicas = 1
	}
	if c.TotalBytesPerSec <= 0 {
		c.TotalBytesPerSec = 10 * 1024 * 1024 // 10 MiB/s cluster default (tunable via load test)
	}
	if c.TotalRecordsPerSec <= 0 {
		c.TotalRecordsPerSec = 30_000 // 30k rows/s cluster default
	}
	if c.FlushInterval <= 0 {
		c.FlushInterval = 200 * time.Millisecond
	}
	if c.MaxBatchRows <= 0 {
		c.MaxBatchRows = 5000
	}
	if c.MaxBatchBytes <= 0 {
		c.MaxBatchBytes = 2 * 1024 * 1024
	}
	if c.MaxPendingRows <= 0 {
		c.MaxPendingRows = 20_000
	}
	if c.HTTPTimeout <= 0 {
		c.HTTPTimeout = 15 * time.Second
	}
	if c.IdempotencyCacheTTL <= 0 {
		c.IdempotencyCacheTTL = 2 * time.Minute
	}
	return c
}

var (
	ErrReplicaRateLimited = errors.New("collector replica write budget exceeded")
	ErrWriterClosed       = errors.New("clickhouse writer closed")
)

type writeWaiter struct {
	dedupKey string
	rows     []BoxLogRow
	approxB  int
	done     chan error
}

// ClickHouseWriter coalesces batches across multiple Runners, compresses with ZSTD,
// inserts with async_insert=1&wait_for_async_insert=1, and confirms each waiting
// Runner request only after ClickHouse returns HTTP 200.
type ClickHouseWriter struct {
	cfg       ClickHouseWriterConfig
	insertURL string
	client    *http.Client
	byteLim   *rate.Limiter
	recLim    *rate.Limiter
	zstdPool  sync.Pool

	mu           sync.Mutex
	pending      []*writeWaiter
	pendingRows  int
	pendingBytes int
	flushCh      chan struct{}
	closed       bool

	dedupMu sync.Mutex
	dedup   map[string]time.Time

	cancel context.CancelFunc
	wg     sync.WaitGroup
}

func NewClickHouseWriter(cfg ClickHouseWriterConfig) (*ClickHouseWriter, error) {
	cfg = cfg.withDefaults()
	if cfg.Endpoint == "" {
		return nil, fmt.Errorf("clickhouse endpoint is required")
	}
	base, err := url.Parse(strings.TrimRight(cfg.Endpoint, "/"))
	if err != nil {
		return nil, fmt.Errorf("invalid clickhouse endpoint: %w", err)
	}
	q := base.Query()
	q.Set("query", fmt.Sprintf("INSERT INTO `%s`.`%s` FORMAT JSONEachRow", cfg.Database, cfg.Table))
	q.Set("async_insert", "1")
	q.Set("wait_for_async_insert", "1")
	base.RawQuery = q.Encode()

	client := cfg.HTTPClient
	if client == nil {
		client = &http.Client{Timeout: cfg.HTTPTimeout}
	}

	perReplicaBytes := cfg.TotalBytesPerSec / float64(cfg.MaxReplicas)
	perReplicaRecs := cfg.TotalRecordsPerSec / float64(cfg.MaxReplicas)
	byteBurst := max(int(perReplicaBytes), cfg.MaxBatchBytes)
	recBurst := max(int(perReplicaRecs), cfg.MaxBatchRows)

	w := &ClickHouseWriter{
		cfg:       cfg,
		insertURL: base.String(),
		client:    client,
		byteLim:   rate.NewLimiter(rate.Limit(perReplicaBytes), byteBurst),
		recLim:    rate.NewLimiter(rate.Limit(perReplicaRecs), recBurst),
		flushCh:   make(chan struct{}, 1),
		dedup:     make(map[string]time.Time),
		zstdPool: sync.Pool{
			New: func() any {
				enc, _ := zstd.NewWriter(nil, zstd.WithEncoderLevel(zstd.SpeedDefault))
				return enc
			},
		},
	}
	return w, nil
}

func (w *ClickHouseWriter) Start(parent context.Context) {
	ctx, cancel := context.WithCancel(parent)
	w.cancel = cancel
	w.wg.Add(1)
	go func() {
		defer w.wg.Done()
		w.flushLoop(ctx)
	}()
}

func (w *ClickHouseWriter) Shutdown(ctx context.Context) {
	w.mu.Lock()
	w.closed = true
	w.mu.Unlock()
	w.signalFlush()
	done := make(chan struct{})
	go func() {
		defer close(done)
		w.wg.Wait()
	}()
	select {
	case <-done:
	case <-ctx.Done():
		if w.cancel != nil {
			w.cancel()
		}
		<-done
	}
}

func (w *ClickHouseWriter) signalFlush() {
	select {
	case w.flushCh <- struct{}{}:
	default:
	}
}

func (w *ClickHouseWriter) seenRecently(key string) bool {
	if key == "" {
		return false
	}
	now := time.Now()
	w.dedupMu.Lock()
	defer w.dedupMu.Unlock()
	exp, ok := w.dedup[key]
	if !ok {
		return false
	}
	if now.After(exp) {
		delete(w.dedup, key)
		return false
	}
	return true
}

func (w *ClickHouseWriter) rememberCommitted(keys []string) {
	now := time.Now()
	exp := now.Add(w.cfg.IdempotencyCacheTTL)
	w.dedupMu.Lock()
	defer w.dedupMu.Unlock()
	if len(w.dedup) > 50_000 {
		for k, v := range w.dedup {
			if now.After(v) {
				delete(w.dedup, k)
			}
		}
		if len(w.dedup) > 50_000 {
			clear(w.dedup)
		}
	}
	for _, k := range keys {
		if k != "" {
			w.dedup[k] = exp
		}
	}
}

// Write submits one Runner batch to the coalescer and blocks until ClickHouse
// confirms persistence (or fails / times out).
func (w *ClickHouseWriter) Write(ctx context.Context, dedupKey string, rows []BoxLogRow, approxBytes int) error {
	if len(rows) == 0 {
		return nil
	}
	if w.seenRecently(dedupKey) {
		return nil
	}
	if !w.recLim.AllowN(time.Now(), len(rows)) || !w.byteLim.AllowN(time.Now(), max(1, approxBytes)) {
		return ErrReplicaRateLimited
	}

	waiter := &writeWaiter{
		dedupKey: dedupKey,
		rows:     rows,
		approxB:  approxBytes,
		done:     make(chan error, 1),
	}

	w.mu.Lock()
	if w.closed {
		w.mu.Unlock()
		return ErrWriterClosed
	}
	if w.pendingRows+len(rows) > w.cfg.MaxPendingRows {
		w.mu.Unlock()
		return ErrReplicaRateLimited
	}
	w.pending = append(w.pending, waiter)
	w.pendingRows += len(rows)
	w.pendingBytes += approxBytes
	shouldFlush := w.pendingRows >= w.cfg.MaxBatchRows || w.pendingBytes >= w.cfg.MaxBatchBytes
	w.mu.Unlock()

	if shouldFlush {
		w.signalFlush()
	}

	select {
	case err := <-waiter.done:
		return err
	case <-ctx.Done():
		return ctx.Err()
	}
}

func (w *ClickHouseWriter) flushLoop(ctx context.Context) {
	ticker := time.NewTicker(w.cfg.FlushInterval)
	defer ticker.Stop()

	for {
		select {
		case <-ctx.Done():
			w.flushOnce(context.Background())
			return
		case <-w.flushCh:
			w.flushOnce(ctx)
			w.mu.Lock()
			done := w.closed && len(w.pending) == 0
			w.mu.Unlock()
			if done {
				return
			}
		case <-ticker.C:
			w.flushOnce(ctx)
			w.mu.Lock()
			done := w.closed && len(w.pending) == 0
			w.mu.Unlock()
			if done {
				return
			}
		}
	}
}

func (w *ClickHouseWriter) flushOnce(ctx context.Context) {
	w.mu.Lock()
	if len(w.pending) == 0 {
		w.mu.Unlock()
		return
	}
	waiters := w.pending
	w.pending = nil
	w.pendingRows = 0
	w.pendingBytes = 0
	w.mu.Unlock()

	err := w.insertBatch(ctx, waiters)
	if err == nil {
		keys := make([]string, 0, len(waiters))
		for _, wt := range waiters {
			keys = append(keys, wt.dedupKey)
		}
		w.rememberCommitted(keys)
	}
	for _, wt := range waiters {
		wt.done <- err
	}
}

func (w *ClickHouseWriter) insertBatch(ctx context.Context, waiters []*writeWaiter) error {
	var raw bytes.Buffer
	enc := json.NewEncoder(&raw)
	enc.SetEscapeHTML(false)
	for _, wt := range waiters {
		for i := range wt.rows {
			if err := enc.Encode(&wt.rows[i]); err != nil {
				return fmt.Errorf("encode JSONEachRow: %w", err)
			}
		}
	}

	zenc := w.zstdPool.Get().(*zstd.Encoder)
	defer w.zstdPool.Put(zenc)
	var compressed bytes.Buffer
	zenc.Reset(&compressed)
	if _, err := zenc.Write(raw.Bytes()); err != nil {
		return fmt.Errorf("zstd compress: %w", err)
	}
	if err := zenc.Close(); err != nil {
		return fmt.Errorf("zstd close: %w", err)
	}

	reqCtx, cancel := context.WithTimeout(ctx, w.cfg.HTTPTimeout)
	defer cancel()

	req, err := http.NewRequestWithContext(reqCtx, http.MethodPost, w.insertURL, bytes.NewReader(compressed.Bytes()))
	if err != nil {
		return err
	}
	req.Header.Set("Content-Type", "application/json")
	req.Header.Set("Content-Encoding", "zstd")
	if w.cfg.Username != "" {
		req.Header.Set("X-ClickHouse-User", w.cfg.Username)
		req.Header.Set("X-ClickHouse-Key", w.cfg.Password)
	}

	resp, err := w.client.Do(req)
	if err != nil {
		return fmt.Errorf("clickhouse insert request: %w", err)
	}
	defer func() {
		_, _ = io.Copy(io.Discard, io.LimitReader(resp.Body, 4096))
		_ = resp.Body.Close()
	}()

	if resp.StatusCode >= 200 && resp.StatusCode < 300 {
		return nil
	}
	errBody, _ := io.ReadAll(io.LimitReader(resp.Body, 512))
	return fmt.Errorf("clickhouse insert HTTP %d: %s", resp.StatusCode, strings.TrimSpace(string(errBody)))
}
