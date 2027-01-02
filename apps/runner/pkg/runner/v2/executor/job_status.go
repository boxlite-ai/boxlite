// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package executor

import (
	"context"
	"errors"
	"fmt"
	"math"
	"math/rand/v2"
	"net/http"
	"strconv"
	"strings"
	"time"

	apiclient "github.com/boxlite-ai/boxlite/libs/api-client-go"
	"go.opentelemetry.io/otel/attribute"
	"go.opentelemetry.io/otel/trace"
)

// Match JobService's ten-minute stale threshold, allowing clock skew.
func jobDeadline(job *apiclient.Job) time.Time {
	if job == nil {
		return time.Time{}
	}
	updatedAt, err := time.Parse(time.RFC3339Nano, job.GetUpdatedAt())
	if err != nil {
		return time.Time{}
	}
	return updatedAt.Add(10*time.Minute - 5*time.Second)
}

func (e *Executor) reportJobStatus(ctx context.Context, job *apiclient.Job, update *apiclient.UpdateJobStatus, result *jobResult, report trace.Span) error {
	var retries int
	var waited time.Duration
	if report != nil && report.IsRecording() {
		defer func() {
			report.SetAttributes(attribute.Int("retry_count", retries), attribute.Int64("backoff_ms", waited.Milliseconds()))
		}()
	}
	deadline := result.reportBy
	if deadline.IsZero() {
		deadline = jobDeadline(job)
	}
	// A stop that outlived its budget may still report its result
	// once, without backoff. The API refuses a late result that would
	// overwrite a settled job.
	late := heartbeated(job) && !deadline.IsZero() && !time.Now().Before(deadline) && update.Status != apiclient.JOBSTATUS_IN_PROGRESS
	var cancel context.CancelFunc
	if late {
		e.log.WarnContext(ctx, "Job status report is past its budget, making one late attempt",
			"job_id", job.GetId(), "status", update.Status)
		ctx, cancel = context.WithTimeout(ctx, lateReportBudget)
	} else if !deadline.IsZero() {
		ctx, cancel = context.WithDeadline(ctx, deadline)
	}
	if cancel != nil {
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

		retries = attempt - 1
		var response *http.Response
		var err error
		if result.startup != nil {
			if err = e.confirmStartup(ctx, job.Id, result.startup); err != nil {
				temporary, ok := err.(*assignmentUnavailable)
				if !ok {
					return err
				}
				response = temporary.response
			}
		}
		var persisted *apiclient.Job
		if err == nil {
			requestCtx, cancel := context.WithTimeout(ctx, 10*time.Second)
			persisted, response, err = e.client.JobsAPI.UpdateJobStatus(requestCtx, job.GetId()).UpdateJobStatus(*update).Execute()
			cancel()
		}
		if err == nil {
			if job.Type == apiclient.JOBTYPE_EXPORT_BOX && update.Status == apiclient.JOBSTATUS_COMPLETED &&
				(persisted == nil || persisted.Id != job.Id || persisted.Type != job.Type || persisted.Status != update.Status ||
					persisted.ResourceType != job.ResourceType || persisted.ResourceId != job.ResourceId) {
				return fmt.Errorf("API did not confirm migration export %s", job.Id)
			}
			// Only the private claim result can change. Cached terminal reports
			// retain the deadline even if redelivery carries another timestamp.
			if update.Status == apiclient.JOBSTATUS_IN_PROGRESS {
				if refreshed := jobDeadline(persisted); !refreshed.IsZero() {
					result.reportBy = refreshed
				}
			}
			return nil
		}
		if ctx.Err() != nil {
			return fmt.Errorf("job status reporting stopped: %w; last request: %w", ctx.Err(), err)
		}
		if response != nil && response.StatusCode >= http.StatusBadRequest && response.StatusCode < http.StatusInternalServerError && response.StatusCode != http.StatusTooManyRequests {
			return &jobStatusRejected{response.StatusCode, err}
		}
		if late {
			return fmt.Errorf("late job status report failed: %w", err)
		}
		if deadline.IsZero() {
			return fmt.Errorf("job status retries require valid updatedAt: %w", err)
		}

		delay := jobStatusRetryDelay(response, backoff)
		if deadline, ok := ctx.Deadline(); ok && delay >= time.Until(deadline) {
			return fmt.Errorf("job status retry exceeds remaining budget: %w; last request: %w", context.DeadlineExceeded, err)
		}
		e.log.WarnContext(ctx, "Job status report failed, retrying",
			"job_id", job.GetId(), "status", update.Status,
			"attempt", attempt, "retry_delay", delay, "error", err)

		start := time.Now()
		timer := time.NewTimer(delay)
		select {
		case <-ctx.Done():
			waited += time.Since(start)
			timer.Stop()
			return fmt.Errorf("job status reporting stopped: %w; last request: %w", ctx.Err(), err)
		case <-timer.C:
			waited += time.Since(start)
		}
		backoff = min(backoff*2, 30*time.Second)
	}
}

// jobStatusRejected is a status report the API refused definitively: the job
// is settled or no longer this Runner's, so no retry may change the answer.
type jobStatusRejected struct {
	status int
	err    error
}

func (e *jobStatusRejected) Error() string { return fmt.Sprintf("HTTP %d: %v", e.status, e.err) }
func (e *jobStatusRejected) Unwrap() error { return e.err }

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

// jobHeartbeatInterval renews the API's stale budget while native work runs.
// The API fails a job after ten minutes without an update.
const jobHeartbeatInterval = 2 * time.Minute

// lateReportBudget bounds the single result report a job may still make once
// its budget ran out: a stop that finished locally should reach the API once.
const lateReportBudget = 10 * time.Second

// maxHeartbeatLifetime caps how long a job may keep renewing itself, so a
// hung operation cannot stay open indefinitely on the API side.
const maxHeartbeatLifetime = 30 * time.Minute

// heartbeated reports whether a job runs native Box work long enough to
// outlast the stale budget, and so renews it while it runs. Only the stop
// qualifies: the API already accepts a repeated IN_PROGRESS for it, while an
// extended startup treats one as a second claim and must keep its fixed budget.
func heartbeated(job *apiclient.Job) bool {
	return job.GetType() == apiclient.JOBTYPE_STOP_BOX
}

type jobHeartbeat struct {
	reportBy time.Time
	cancel   context.CancelFunc
	done     chan struct{}
}

// Only the heartbeat goroutine owns reportBy until stop joins it.
func (e *Executor) startHeartbeat(ctx context.Context, job *apiclient.Job) *jobHeartbeat {
	hbCtx, cancel := context.WithTimeout(ctx, maxHeartbeatLifetime)
	hb := &jobHeartbeat{cancel: cancel, done: make(chan struct{})}
	go func() {
		defer close(hb.done)
		defer cancel()
		stopShutdown := context.AfterFunc(e.reportCtx, cancel)
		defer stopShutdown()
		ticker := time.NewTicker(jobHeartbeatInterval)
		defer ticker.Stop()
		for {
			select {
			case <-hbCtx.Done():
				return
			case <-ticker.C:
			}
			ping := &jobResult{status: apiclient.JOBSTATUS_IN_PROGRESS, reportBy: hb.reportBy}
			pingCtx, pingCancel := context.WithTimeout(hbCtx, 30*time.Second)
			err := e.reportJobStatus(pingCtx, job, apiclient.NewUpdateJobStatus(apiclient.JOBSTATUS_IN_PROGRESS), ping, nil)
			pingCancel()
			var rejected *jobStatusRejected
			if errors.As(err, &rejected) {
				// The API refused the heartbeat for good: the attempt is no
				// longer open there, so renewing it again cannot help.
				e.log.WarnContext(ctx, "Job heartbeat refused, not renewing", "job_id", job.GetId(), "error", err)
				return
			}
			if err != nil {
				if hbCtx.Err() != nil {
					return
				}
				e.log.WarnContext(ctx, "Job heartbeat failed", "job_id", job.GetId(), "error", err)
				continue
			}
			hb.reportBy = ping.reportBy
		}
	}()
	return hb
}

// stop ends the loop and returns the deadline the API last confirmed.
func (hb *jobHeartbeat) stop() time.Time {
	hb.cancel()
	<-hb.done
	return hb.reportBy
}
