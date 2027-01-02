// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package runtimelogs

import (
	"bytes"
	"context"
	"errors"
	"io"
	"log/slog"
	"net/http"
	"strings"
	"sync"
	"time"
)

const (
	DefaultMaxQueueBytes   = 64 * 1024 * 1024 // 64 MiB host memory cap
	defaultFlushInterval   = 200 * time.Millisecond
	defaultMaxBatchRecords = 256
	defaultMaxBatchBytes   = 256 * 1024
	defaultMaxBatchBoxes   = 128 // matches Collector and API box-log-owners cap
	defaultHTTPTimeout     = 15 * time.Second
	maxSendAttempts        = 3
)

// RateLimitConfig tunes host-side per-box log rate limiting and line assembly.
type RateLimitConfig struct {
	BytesPerSec  float64
	BytesBurst   float64
	MaxLineBytes int
	BatchFlushMS uint64
}

// Entry is one assembled log line yielded by the per-box reader.
type Entry struct {
	TimestampNS int64
	Source      string
	Stream      string
	ExecutionID string
	Body        string
}

// BatchReader abstracts the per-box log stream reader for unit testing.
type BatchReader interface {
	NextBatch(ctx context.Context) ([]Entry, error)
	Close() error
}

// ManagerConfig configures the per-host runtime logs manager.
type ManagerConfig struct {
	CollectorEndpoint string
	RunnerToken       string
	MaxQueueBytes     int
	FlushInterval     time.Duration
	RateLimit         RateLimitConfig
	HTTPClient        *http.Client
	Logger            *slog.Logger
}

type activeRun struct {
	cancel context.CancelFunc
	done   chan struct{}
}

// Manager owns active per-box log readers, a single global bounded buffer
// (drop-newest), and a background multi-box OTLP/HTTP uploader.
type Manager struct {
	cfg      ManagerConfig
	endpoint string
	client   *http.Client
	logger   *slog.Logger

	rootCtx context.Context
	mu      sync.Mutex
	active  map[string]*activeRun
	closed  bool

	qMu         sync.Mutex
	queue       []Record
	queuedBytes int
	inFlight    int
	notify      chan struct{}

	uploadCancel context.CancelFunc
	uploadDone   chan struct{}
}

func NewManager(parent context.Context, cfg ManagerConfig) *Manager {
	if cfg.MaxQueueBytes <= 0 {
		cfg.MaxQueueBytes = DefaultMaxQueueBytes
	}
	if cfg.FlushInterval <= 0 {
		cfg.FlushInterval = defaultFlushInterval
	}
	logger := cfg.Logger
	if logger == nil {
		logger = slog.Default()
	}
	client := cfg.HTTPClient
	if client == nil {
		client = &http.Client{
			Timeout: defaultHTTPTimeout,
			CheckRedirect: func(_ *http.Request, _ []*http.Request) error {
				return http.ErrUseLastResponse
			},
		}
	}
	endpoint := strings.TrimRight(cfg.CollectorEndpoint, "/")
	if endpoint != "" && !strings.HasSuffix(endpoint, "/v1/logs") {
		endpoint += "/v1/logs"
	}

	m := &Manager{
		cfg:      cfg,
		endpoint: endpoint,
		client:   client,
		logger:   logger,
		rootCtx:  parent,
		active:   make(map[string]*activeRun),
		notify:   make(chan struct{}, 1),
	}
	if endpoint != "" {
		uploadCtx, cancel := context.WithCancel(context.WithoutCancel(parent))
		m.uploadCancel = cancel
		m.uploadDone = make(chan struct{})
		go m.uploadLoop(uploadCtx)
	}
	return m
}

func (m *Manager) Enabled() bool {
	return m != nil && m.endpoint != ""
}

func (m *Manager) RateLimitConfig() RateLimitConfig {
	if m == nil {
		return RateLimitConfig{}
	}
	return m.cfg.RateLimit
}

func (m *Manager) AttachReader(boxID string, reader BatchReader) {
	if m == nil || reader == nil || !m.Enabled() || boxID == "" {
		if reader != nil {
			_ = reader.Close()
		}
		return
	}

	m.mu.Lock()
	if m.closed {
		m.mu.Unlock()
		_ = reader.Close()
		return
	}
	if prev, ok := m.active[boxID]; ok {
		prev.cancel()
		delete(m.active, boxID)
	}
	runCtx, cancel := context.WithCancel(context.WithoutCancel(m.rootCtx))
	run := &activeRun{cancel: cancel, done: make(chan struct{})}
	m.active[boxID] = run
	m.mu.Unlock()

	go func() {
		defer close(run.done)
		defer func() {
			_ = reader.Close()
			m.mu.Lock()
			if m.active[boxID] == run {
				delete(m.active, boxID)
			}
			m.mu.Unlock()
		}()

		for {
			entries, err := reader.NextBatch(runCtx)
			if err != nil {
				if !errors.Is(err, io.EOF) && !errors.Is(err, context.Canceled) {
					m.logger.Warn("runtime logs reader stopped with error", "box_id", boxID, "error", err)
				}
				return
			}
			if len(entries) > 0 {
				m.Enqueue(boxID, entries)
			}
		}
	}()
}

// Enqueue appends entries under the global host byte cap, dropping newest on overflow.
func (m *Manager) Enqueue(boxID string, entries []Entry) (dropped int) {
	if m == nil || boxID == "" || len(entries) == 0 {
		return 0
	}
	m.qMu.Lock()
	for _, e := range entries {
		rec := Record{
			BoxID:       boxID,
			TimestampNS: e.TimestampNS,
			Source:      e.Source,
			Stream:      e.Stream,
			ExecutionID: e.ExecutionID,
			Body:        e.Body,
		}
		cost := rec.approxBytes()
		if m.queuedBytes+cost > m.cfg.MaxQueueBytes {
			dropped++
			continue
		}
		m.queue = append(m.queue, rec)
		m.queuedBytes += cost
	}
	shouldWake := len(m.queue) >= defaultMaxBatchRecords || m.queuedBytes >= defaultMaxBatchBytes
	m.qMu.Unlock()

	if dropped > 0 {
		m.logger.Warn("runtime logs host queue full; dropped newest entries", "box_id", boxID, "dropped", dropped)
	}
	if shouldWake {
		select {
		case m.notify <- struct{}{}:
		default:
		}
	}
	return dropped
}

func (m *Manager) DetachBox(boxID string) {
	if m == nil {
		return
	}
	m.mu.Lock()
	run, ok := m.active[boxID]
	if ok {
		delete(m.active, boxID)
	}
	m.mu.Unlock()
	if ok {
		run.cancel()
	}
}

func (m *Manager) Shutdown(drainTimeout time.Duration) {
	if m == nil {
		return
	}
	if drainTimeout <= 0 {
		drainTimeout = 5 * time.Second
	}
	deadline := time.Now().Add(drainTimeout)

	m.mu.Lock()
	m.closed = true
	runs := make([]*activeRun, 0, len(m.active))
	for _, r := range m.active {
		runs = append(runs, r)
	}
	m.mu.Unlock()

	waitCtx, cancelWait := context.WithTimeout(context.Background(), min(2*time.Second, time.Until(deadline)))
	for _, r := range runs {
		select {
		case <-r.done:
		case <-waitCtx.Done():
			r.cancel()
		}
	}
	cancelWait()
	for _, r := range runs {
		r.cancel()
		<-r.done
	}

	if m.uploadCancel == nil {
		return
	}
	// Trigger final flush, then wait until empty or deadline.
	select {
	case m.notify <- struct{}{}:
	default:
	}
	ticker := time.NewTicker(25 * time.Millisecond)
	defer ticker.Stop()
	for m.hasPending() && time.Now().Before(deadline) {
		<-ticker.C
	}
	m.uploadCancel()
	<-m.uploadDone
}

func (m *Manager) QueuedBytes() int {
	m.qMu.Lock()
	defer m.qMu.Unlock()
	return m.queuedBytes
}

func (m *Manager) hasPending() bool {
	m.qMu.Lock()
	defer m.qMu.Unlock()
	return m.queuedBytes > 0 || m.inFlight > 0
}

func (m *Manager) takeBatch() []Record {
	m.qMu.Lock()
	defer m.qMu.Unlock()
	if len(m.queue) == 0 {
		return nil
	}
	n := 0
	bytesTaken := 0
	seenBoxes := make(map[string]struct{}, min(len(m.queue), defaultMaxBatchBoxes))
	for n < len(m.queue) && n < defaultMaxBatchRecords {
		rec := m.queue[n]
		cost := rec.approxBytes()
		if n > 0 && bytesTaken+cost > defaultMaxBatchBytes {
			break
		}
		if _, ok := seenBoxes[rec.BoxID]; !ok {
			if len(seenBoxes) >= defaultMaxBatchBoxes {
				break
			}
			seenBoxes[rec.BoxID] = struct{}{}
		}
		bytesTaken += cost
		n++
	}
	batch := make([]Record, n)
	copy(batch, m.queue[:n])
	clear(m.queue[:n])
	m.queue = m.queue[n:]
	if len(m.queue) == 0 {
		m.queue = nil
	} else if cap(m.queue) > 2*len(m.queue) {
		m.queue = append([]Record(nil), m.queue...)
	}
	m.queuedBytes = max(0, m.queuedBytes-bytesTaken)
	m.inFlight++
	return batch
}

func (m *Manager) doneInFlight() {
	m.qMu.Lock()
	m.inFlight = max(0, m.inFlight-1)
	m.qMu.Unlock()
}

func (m *Manager) uploadLoop(ctx context.Context) {
	defer close(m.uploadDone)
	ticker := time.NewTicker(m.cfg.FlushInterval)
	defer ticker.Stop()
	for {
		select {
		case <-ctx.Done():
			return
		case <-m.notify:
			m.drainReady(ctx)
		case <-ticker.C:
			m.drainReady(ctx)
		}
	}
}

func (m *Manager) drainReady(ctx context.Context) {
	for {
		if ctx.Err() != nil {
			return
		}
		batch := m.takeBatch()
		if len(batch) == 0 {
			return
		}
		m.sendWithRetry(ctx, batch)
		m.doneInFlight()
	}
}

func (m *Manager) sendWithRetry(ctx context.Context, batch []Record) {
	payload, err := EncodeOTLPBatch(batch)
	if err != nil {
		m.logger.Warn("failed to encode runtime logs batch", "error", err)
		return
	}
	backoff := 200 * time.Millisecond
	for attempt := 1; attempt <= maxSendAttempts; attempt++ {
		req, err := http.NewRequestWithContext(ctx, http.MethodPost, m.endpoint, bytes.NewReader(payload))
		if err != nil {
			return
		}
		req.Header.Set("Content-Type", "application/json")
		req.Header.Set("Content-Encoding", "zstd")
		req.Header.Set(HeaderMarker, HeaderMarkerValue)
		if m.cfg.RunnerToken != "" {
			req.Header.Set("Authorization", "Bearer "+m.cfg.RunnerToken)
		}
		resp, err := m.client.Do(req)
		if err == nil {
			_, _ = io.Copy(io.Discard, io.LimitReader(resp.Body, 4096))
			_ = resp.Body.Close()
			if resp.StatusCode >= 200 && resp.StatusCode < 300 {
				return
			}
			// Permanent 4xx (except 429): drop batch without retrying.
			if resp.StatusCode >= 400 && resp.StatusCode < 500 && resp.StatusCode != http.StatusTooManyRequests {
				m.logger.Warn("runtime logs batch rejected", "status", resp.StatusCode, "records", len(batch))
				return
			}
		} else if ctx.Err() != nil {
			return
		}
		if attempt < maxSendAttempts {
			timer := time.NewTimer(backoff)
			select {
			case <-ctx.Done():
				timer.Stop()
				return
			case <-timer.C:
			}
			backoff *= 2
		}
	}
	m.logger.Warn("dropped runtime logs batch after retries", "records", len(batch))
}
