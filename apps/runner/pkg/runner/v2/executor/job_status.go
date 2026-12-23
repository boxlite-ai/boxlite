// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package executor

import (
	"context"
	"fmt"
	"math"
	"math/rand/v2"
	"net/http"
	"strconv"
	"strings"
	"time"

	apiclient "github.com/boxlite-ai/boxlite/libs/api-client-go"
)

func (e *Executor) reportJobStatus(ctx context.Context, job *apiclient.Job, update *apiclient.UpdateJobStatus) error {
	updatedAt, timestampErr := time.Parse(time.RFC3339Nano, job.GetUpdatedAt())
	if timestampErr == nil {
		// Match JobService's ten-minute stale threshold, allowing clock skew.
		var cancel context.CancelFunc
		ctx, cancel = context.WithDeadline(ctx, updatedAt.Add(10*time.Minute-5*time.Second))
		defer cancel()
	}

	backoff := time.Second
	for attempt := 1; ; attempt++ {
		if err := ctx.Err(); err != nil {
			return err
		}
		if deadline, ok := ctx.Deadline(); ok && !time.Now().Before(deadline) {
			return context.DeadlineExceeded
		}

		requestCtx, cancel := context.WithTimeout(ctx, 10*time.Second)
		persisted, response, err := e.client.JobsAPI.UpdateJobStatus(requestCtx, job.GetId()).UpdateJobStatus(*update).Execute()
		cancel()
		if err == nil {
			if job.Type == apiclient.JOBTYPE_EXPORT_BOX && update.Status == apiclient.JOBSTATUS_COMPLETED &&
				(persisted == nil || persisted.Id != job.Id || persisted.Type != job.Type || persisted.Status != update.Status ||
					persisted.ResourceType != job.ResourceType || persisted.ResourceId != job.ResourceId) {
				return fmt.Errorf("API did not confirm migration export %s", job.Id)
			}
			return nil
		}
		if ctx.Err() != nil {
			return fmt.Errorf("job status reporting stopped: %w; last request: %w", ctx.Err(), err)
		}
		if response != nil && response.StatusCode >= http.StatusBadRequest && response.StatusCode < http.StatusInternalServerError && response.StatusCode != http.StatusTooManyRequests {
			return fmt.Errorf("HTTP %d: %w", response.StatusCode, err)
		}
		if timestampErr != nil {
			return fmt.Errorf("job status retries require valid updatedAt: %v; request failed: %w", timestampErr, err)
		}

		delay := jobStatusRetryDelay(response, backoff)
		if deadline, ok := ctx.Deadline(); ok && delay >= time.Until(deadline) {
			return fmt.Errorf("job status retry exceeds remaining budget: %w; last request: %w", context.DeadlineExceeded, err)
		}
		e.log.WarnContext(ctx, "Job status report failed, retrying",
			"job_id", job.GetId(), "status", update.Status,
			"attempt", attempt, "retry_delay", delay, "error", err)

		timer := time.NewTimer(delay)
		select {
		case <-ctx.Done():
			timer.Stop()
			return fmt.Errorf("job status reporting stopped: %w; last request: %w", ctx.Err(), err)
		case <-timer.C:
		}
		backoff = min(backoff*2, 30*time.Second)
	}
}

func jobStatusRetryDelay(response *http.Response, backoff time.Duration) time.Duration {
	if response != nil {
		value := strings.TrimSpace(response.Header.Get("Retry-After"))
		if seconds, err := strconv.ParseUint(value, 10, 64); err == nil && seconds > 0 && seconds <= uint64(math.MaxInt64/int64(time.Second)) {
			return time.Duration(seconds) * time.Second
		}
		if date, err := http.ParseTime(value); err == nil {
			now := time.Now()
			if delay := date.Sub(now); delay > 0 && !now.Add(delay).Before(date) {
				return delay
			}
		}
	}
	return backoff/2 + time.Duration(rand.Int64N(int64(backoff/2)))
}
