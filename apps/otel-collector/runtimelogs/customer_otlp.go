// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package runtimelogs

import (
	"bytes"
	"context"
	"encoding/json"
	"io"
	"net/http"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	"go.uber.org/zap"
)

type customerJob struct {
	orgID  string
	boxID  string
	epoch  uint32
	config CustomerOtelConfig
	rows   []BoxLogRow
}

// CustomerOTLPForwarder asynchronously forwards authorized non-gap runtime logs
// to customer-configured OTLP endpoints using a bounded queue and independent
// retries. Customer endpoint failures never block or affect ClickHouse writes,
// and secrets/log bodies are never written to platform logs.
type CustomerOTLPForwarder struct {
	queue      chan customerJob
	workers    int
	maxRetries int
	client     *http.Client
	logger     *zap.Logger

	dropped atomic.Uint64
	sent    atomic.Uint64
	failed  atomic.Uint64

	cancel context.CancelFunc
	wg     sync.WaitGroup
}

func NewCustomerOTLPForwarder(queueSize, workers int, client *http.Client, logger *zap.Logger) *CustomerOTLPForwarder {
	if queueSize <= 0 {
		queueSize = 256
	}
	if workers <= 0 {
		workers = 4
	}
	if client == nil {
		client = &http.Client{
			Timeout: 10 * time.Second,
			CheckRedirect: func(_ *http.Request, _ []*http.Request) error {
				return http.ErrUseLastResponse
			},
		}
	}
	if logger == nil {
		logger = zap.NewNop()
	}
	return &CustomerOTLPForwarder{
		queue:      make(chan customerJob, queueSize),
		workers:    workers,
		maxRetries: 3,
		client:     client,
		logger:     logger,
	}
}

func (f *CustomerOTLPForwarder) Start(parent context.Context) {
	ctx, cancel := context.WithCancel(parent)
	f.cancel = cancel
	for range f.workers {
		f.wg.Add(1)
		go func() {
			defer f.wg.Done()
			f.worker(ctx)
		}()
	}
}

func (f *CustomerOTLPForwarder) Shutdown() {
	if f.cancel != nil {
		f.cancel()
	}
	f.wg.Wait()
}

// Enqueue filters out internal gap rows and enqueues non-blockingly.
func (f *CustomerOTLPForwarder) Enqueue(auth *AuthResult, rows []BoxLogRow) {
	if f == nil || auth == nil || auth.OtelConfig == nil || strings.TrimSpace(auth.OtelConfig.Endpoint) == "" {
		return
	}
	filtered := make([]BoxLogRow, 0, len(rows))
	for _, r := range rows {
		// Filter out platform-internal gap rows by default.
		if r.GapReason != "" {
			continue
		}
		filtered = append(filtered, r)
	}
	if len(filtered) == 0 {
		return
	}

	// Copy headers map to avoid sharing mutable state across goroutines.
	cfgCopy := CustomerOtelConfig{
		Endpoint: strings.TrimRight(strings.TrimSpace(auth.OtelConfig.Endpoint), "/"),
	}
	if len(auth.OtelConfig.Headers) > 0 {
		cfgCopy.Headers = make(map[string]string, len(auth.OtelConfig.Headers))
		for k, v := range auth.OtelConfig.Headers {
			cfgCopy.Headers[k] = v
		}
	}

	select {
	case f.queue <- customerJob{
		orgID:  auth.OrganizationID,
		boxID:  auth.BoxID,
		epoch:  auth.Epoch,
		config: cfgCopy,
		rows:   filtered,
	}:
	default:
		f.dropped.Add(1)
	}
}

func (f *CustomerOTLPForwarder) Stats() (sent, failed, dropped uint64) {
	return f.sent.Load(), f.failed.Load(), f.dropped.Load()
}

func (f *CustomerOTLPForwarder) worker(ctx context.Context) {
	for {
		select {
		case <-ctx.Done():
			return
		case job := <-f.queue:
			f.deliver(ctx, job)
		}
	}
}

func (f *CustomerOTLPForwarder) deliver(ctx context.Context, job customerJob) {
	payload, err := encodeCustomerOTLP(job)
	if err != nil {
		f.failed.Add(1)
		return
	}
	endpoint := job.config.Endpoint
	if !strings.HasSuffix(endpoint, "/v1/logs") {
		endpoint += "/v1/logs"
	}

	backoff := 500 * time.Millisecond
	for attempt := 0; attempt <= f.maxRetries; attempt++ {
		if ctx.Err() != nil {
			return
		}
		req, err := http.NewRequestWithContext(ctx, http.MethodPost, endpoint, bytes.NewReader(payload))
		if err != nil {
			f.failed.Add(1)
			return
		}
		req.Header.Set("Content-Type", "application/json")
		for k, v := range job.config.Headers {
			req.Header.Set(k, v)
		}

		resp, err := f.client.Do(req)
		if err == nil {
			_, _ = io.Copy(io.Discard, io.LimitReader(resp.Body, 1024))
			_ = resp.Body.Close()
			if resp.StatusCode >= 200 && resp.StatusCode < 300 {
				f.sent.Add(1)
				return
			}
			// Permanent 4xx (except 408/429): do not retry.
			if resp.StatusCode >= 400 && resp.StatusCode < 500 &&
				resp.StatusCode != http.StatusRequestTimeout &&
				resp.StatusCode != http.StatusTooManyRequests {
				f.failed.Add(1)
				// Never log customer headers or log body content.
				f.logger.Warn("customer OTLP export rejected",
					zap.String("organization_id", job.orgID),
					zap.String("box_id", job.boxID),
					zap.Int("status", resp.StatusCode))
				return
			}
		}

		if attempt < f.maxRetries {
			t := time.NewTimer(backoff)
			select {
			case <-ctx.Done():
				t.Stop()
				return
			case <-t.C:
			}
			backoff *= 2
		}
	}
	f.failed.Add(1)
	f.logger.Warn("customer OTLP export failed after retries",
		zap.String("organization_id", job.orgID),
		zap.String("box_id", job.boxID))
}

func encodeCustomerOTLP(job customerJob) ([]byte, error) {
	recs := make([]map[string]any, 0, len(job.rows))
	for _, r := range job.rows {
		ts, err := time.Parse("2006-01-02 15:04:05.000", r.Timestamp)
		if err != nil {
			ts = time.Now().UTC()
		}
		recs = append(recs, map[string]any{
			"timeUnixNano": strconv.FormatInt(ts.UnixNano(), 10),
			"body":         map[string]any{"stringValue": r.Body},
			"attributes": []map[string]any{
				{"key": "box.log.seq", "value": map[string]any{"intValue": strconv.FormatUint(r.Seq, 10)}},
				{"key": "box.log.source", "value": map[string]any{"stringValue": r.Source}},
				{"key": "box.log.stream", "value": map[string]any{"stringValue": r.Stream}},
				{"key": "box.log.execution_id", "value": map[string]any{"stringValue": r.ExecutionID}},
				{"key": "box.log.is_partial", "value": map[string]any{"boolValue": r.IsPartial}},
				{"key": "box.log.is_truncated", "value": map[string]any{"boolValue": r.IsTruncated}},
			},
		})
	}
	doc := map[string]any{
		"resourceLogs": []map[string]any{
			{
				"resource": map[string]any{
					"attributes": []map[string]any{
						{"key": "service.name", "value": map[string]any{"stringValue": "box-" + job.boxID}},
						{"key": "box.id", "value": map[string]any{"stringValue": job.boxID}},
						{"key": "box.organization_id", "value": map[string]any{"stringValue": job.orgID}},
						{"key": "box.log.epoch", "value": map[string]any{"intValue": strconv.FormatUint(uint64(job.epoch), 10)}},
					},
				},
				"scopeLogs": []map[string]any{
					{"logRecords": recs},
				},
			},
		},
	}
	return json.Marshal(doc)
}
