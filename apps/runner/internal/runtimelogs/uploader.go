// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package runtimelogs

import (
	"bytes"
	"context"
	"fmt"
	"io"
	"log/slog"
	"math/rand/v2"
	"net/http"
	"strconv"
	"strings"
	"sync"
	"time"
)

const (
	defaultUploadWorkers = 4
	defaultHTTPTimeout   = 15 * time.Second
	initialBackoff       = 500 * time.Millisecond
	maxBackoff           = 30 * time.Second
)

// UploaderConfig configures the central Collector OTLP/HTTP uploader.
type UploaderConfig struct {
	Endpoint    string
	RunnerToken string
	Workers     int
	HTTPClient  *http.Client
	Logger      *slog.Logger
}

// Uploader drains FairQueue with bounded concurrency (max 1 in-flight batch per box).
type Uploader struct {
	queue       *FairQueue
	endpoint    string
	runnerToken string
	workers     int
	client      *http.Client
	logger      *slog.Logger

	stopOnce sync.Once
	cancel   context.CancelFunc
	wg       sync.WaitGroup
}

func NewUploader(queue *FairQueue, cfg UploaderConfig) *Uploader {
	workers := cfg.Workers
	if workers <= 0 {
		workers = defaultUploadWorkers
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
	logger := cfg.Logger
	if logger == nil {
		logger = slog.Default()
	}
	endpoint := strings.TrimRight(cfg.Endpoint, "/")
	if endpoint != "" && !strings.HasSuffix(endpoint, "/v1/logs") {
		endpoint += "/v1/logs"
	}
	return &Uploader{
		queue:       queue,
		endpoint:    endpoint,
		runnerToken: cfg.RunnerToken,
		workers:     workers,
		client:      client,
		logger:      logger,
	}
}

// Start launches the bounded worker pool.
func (u *Uploader) Start(parent context.Context) {
	ctx, cancel := context.WithCancel(parent)
	u.cancel = cancel
	for range u.workers {
		u.wg.Add(1)
		go func() {
			defer u.wg.Done()
			u.workerLoop(ctx)
		}()
	}
}

// Shutdown attempts to drain queued/in-flight batches until drainCtx expires,
// then cancels workers and waits for them to exit.
func (u *Uploader) Shutdown(drainCtx context.Context) {
	ticker := time.NewTicker(50 * time.Millisecond)
	defer ticker.Stop()
	for u.queue.HasPending() {
		select {
		case <-drainCtx.Done():
			goto stop
		case <-ticker.C:
		}
	}
stop:
	u.stopOnce.Do(func() {
		if u.cancel != nil {
			u.cancel()
		}
	})
	u.wg.Wait()
}

func (u *Uploader) workerLoop(ctx context.Context) {
	var timer *time.Timer
	for {
		if ctx.Err() != nil {
			return
		}
		batch, wait := u.queue.Dequeue(time.Now())
		if batch != nil {
			u.sendBatch(ctx, batch)
			continue
		}
		if wait > 0 {
			if timer == nil {
				timer = time.NewTimer(wait)
			} else {
				if !timer.Stop() {
					select {
					case <-timer.C:
					default:
					}
				}
				timer.Reset(wait)
			}
			select {
			case <-ctx.Done():
				timer.Stop()
				return
			case <-u.queue.Notify():
			case <-timer.C:
			}
			continue
		}
		select {
		case <-ctx.Done():
			return
		case <-u.queue.Notify():
		}
	}
}

func (u *Uploader) sendBatch(ctx context.Context, batch *InFlightBatch) {
	if u.endpoint == "" {
		u.queue.AbortBoxEpoch(batch.BoxID, batch.Epoch)
		return
	}
	payload, err := EncodeOTLPBatch(batch.BoxID, batch.Epoch, batch.Records)
	if err != nil {
		u.logger.Warn("failed to encode runtime logs batch; dropping", "box_id", batch.BoxID, "epoch", batch.Epoch, "error", err)
		u.queue.HandlePermanentReject(batch.BoxID, batch.Epoch, time.Now().UTC().UnixMilli())
		return
	}

	req, err := http.NewRequestWithContext(ctx, http.MethodPost, u.endpoint, bytes.NewReader(payload))
	if err != nil {
		u.queue.HandlePermanentReject(batch.BoxID, batch.Epoch, time.Now().UTC().UnixMilli())
		return
	}
	req.Header.Set("Content-Type", "application/json")
	req.Header.Set("Content-Encoding", "zstd")
	req.Header.Set(HeaderBoxID, batch.BoxID)
	req.Header.Set(HeaderLogEpoch, strconv.FormatUint(uint64(batch.Epoch), 10))
	if u.runnerToken != "" {
		req.Header.Set("Authorization", "Bearer "+u.runnerToken)
	}

	resp, err := u.client.Do(req)
	if err != nil {
		if ctx.Err() != nil {
			return
		}
		u.queue.ScheduleRetry(batch.BoxID, batch.Epoch, time.Now().Add(backoffDelay(batch.Attempts, "")))
		return
	}
	defer func() {
		_, _ = io.Copy(io.Discard, io.LimitReader(resp.Body, 4096))
		_ = resp.Body.Close()
	}()

	switch {
	case resp.StatusCode >= 200 && resp.StatusCode < 300:
		u.queue.AckSuccess(batch.BoxID, batch.Epoch)
	case resp.StatusCode == http.StatusUnauthorized ||
		resp.StatusCode == http.StatusForbidden ||
		resp.StatusCode == http.StatusConflict:
		u.logger.Info("runtime logs rejected for auth/epoch; stopping epoch",
			"box_id", batch.BoxID, "epoch", batch.Epoch, "status", resp.StatusCode)
		u.queue.AbortBoxEpoch(batch.BoxID, batch.Epoch)
	case resp.StatusCode == http.StatusTooManyRequests ||
		resp.StatusCode == http.StatusRequestTimeout ||
		resp.StatusCode >= 500:
		delay := backoffDelay(batch.Attempts, resp.Header.Get("Retry-After"))
		u.queue.ScheduleRetry(batch.BoxID, batch.Epoch, time.Now().Add(delay))
	default:
		// Permanent 4xx rejection (e.g. 400/413/422): record collector_rejected gap and advance.
		droppedGap := u.queue.HandlePermanentReject(batch.BoxID, batch.Epoch, time.Now().UTC().UnixMilli())
		u.logger.Warn("runtime logs batch permanently rejected by collector",
			"box_id", batch.BoxID, "epoch", batch.Epoch, "status", resp.StatusCode, "dropped_pure_gap", droppedGap)
	}
}

func backoffDelay(attempts int, retryAfter string) time.Duration {
	if retryAfter != "" {
		if secs, err := strconv.Atoi(strings.TrimSpace(retryAfter)); err == nil && secs > 0 {
			d := time.Duration(secs) * time.Second
			if d > maxBackoff {
				return maxBackoff
			}
			return d
		}
		if t, err := http.ParseTime(retryAfter); err == nil {
			if d := time.Until(t); d > 0 {
				if d > maxBackoff {
					return maxBackoff
				}
				return d
			}
		}
	}
	shift := attempts - 1
	if shift < 0 {
		shift = 0
	}
	if shift > 6 {
		shift = 6
	}
	base := initialBackoff << shift
	if base > maxBackoff {
		base = maxBackoff
	}
	// Full jitter in [0.5*base, base]
	half := base / 2
	if half <= 0 {
		return base
	}
	return half + time.Duration(rand.Int64N(int64(half)+1))
}

// String implements fmt.Stringer for clean diagnostic logs without leaking tokens or bodies.
func (u *Uploader) String() string {
	return fmt.Sprintf("RuntimeLogsUploader(endpoint=%s, workers=%d)", u.endpoint, u.workers)
}
