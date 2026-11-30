/*
 * Copyright 2025 BoxLite AI (originally Daytona Platforms Inc.
 * SPDX-License-Identifier: AGPL-3.0
 */

package poller

import (
	"context"
	"fmt"
	"log/slog"
	"net/http"
	"strings"
	"sync"
	"time"

	apiclient "github.com/boxlite-ai/boxlite/libs/api-client-go"
	"github.com/boxlite-ai/runner/cmd/runner/config"
	runnerapiclient "github.com/boxlite-ai/runner/pkg/apiclient"
	"github.com/boxlite-ai/runner/pkg/runner/v2/executor"
)

type PollerServiceConfig struct {
	PollTimeout time.Duration
	PollLimit   int
	// Capabilities declares what this binary supports on every poll. Jobs
	// that demand a capability only return to a poll that declares it — the
	// stored healthcheck report can outlive the binary that wrote it, so a
	// same-ID rollback must not keep serving it capability-gated work.
	Capabilities []string
	Logger       *slog.Logger
	Executor     *executor.Executor
}

// Service handles job polling from the API
type Service struct {
	log           *slog.Logger
	pollTimeout   time.Duration
	pollLimit     int
	capabilities  []string
	executor      *executor.Executor
	client        *apiclient.APIClient
	completeLease string
}

// NewService creates a new poller service
func NewService(cfg *PollerServiceConfig) (*Service, error) {
	apiClient, err := runnerapiclient.GetApiClient()
	if err != nil {
		return nil, fmt.Errorf("failed to create API client: %w", err)
	}

	runnerConfig, err := config.GetConfig()
	if err != nil {
		return nil, fmt.Errorf("failed to read Runner config: %w", err)
	}

	return &Service{
		log:           cfg.Logger.With(slog.String("component", "poller")),
		pollTimeout:   cfg.PollTimeout,
		pollLimit:     cfg.PollLimit,
		capabilities:  cfg.Capabilities,
		executor:      cfg.Executor,
		client:        apiClient,
		completeLease: runnerConfig.CompleteOutboundLeaseToken,
	}, nil
}

// Start runs until intake closes. The process context keeps admitted work and
// the last mutating poll alive while the runner drains.
func (s *Service) Start(ctx, intake context.Context) {
	defer s.log.InfoContext(ctx, "Job poller stopped")
	if intake.Err() != nil {
		return
	}
	if s.completeLease != "" {
		protectedIntake, stopProtected := context.WithCancel(intake)
		var protectedPoller sync.WaitGroup
		protectedPoller.Go(func() { s.pollCompleteCreates(ctx, protectedIntake) })
		protectedPoller.Go(func() { s.pollProtectedCheckpoints(ctx, protectedIntake) })
		defer func() {
			stopProtected()
			protectedPoller.Wait()
		}()
	}
	ids, err := s.listStartupJobs(intake)
	if err != nil {
		return
	}
	for _, id := range ids {
		job, err := readStartup(intake, s.log, func(attempt context.Context) (*apiclient.Job, *http.Response, error) {
			job, response, err := s.client.JobsAPI.GetJob(attempt, id).Execute()
			if response != nil && response.StatusCode == http.StatusNotFound {
				return nil, response, nil
			}
			if err == nil && (job == nil || job.Id != id) {
				return nil, response, fmt.Errorf("invalid startup job response")
			}
			return job, response, err
		})
		if err != nil || intake.Err() != nil {
			return
		}
		if job != nil && job.Status == apiclient.JOBSTATUS_IN_PROGRESS {
			go s.executor.Recover(ctx, job)
		}
	}

	s.log.InfoContext(ctx, "Starting job poller")
	for intake.Err() == nil {
		jobs, err := s.pollJobs(ctx)
		// Receiving the response orders the API's claim before our exit. A batch
		// returned after intake closed belongs to the next runner's startup scan.
		if intake.Err() != nil {
			if err != nil {
				s.log.WarnContext(ctx, "Final job poll failed during shutdown", "error", err)
			}
			return
		}
		if err != nil {
			s.log.ErrorContext(ctx, "Failed to poll jobs", "error", err)
			select {
			case <-intake.Done():
				return
			case <-time.After(5 * time.Second):
			}
			continue
		}
		if len(jobs) > 0 {
			s.log.DebugContext(ctx, "Received jobs", "count", len(jobs))
			for _, job := range jobs {
				go s.executor.Execute(ctx, &job)
			}
		}
	}
}

func (s *Service) listStartupJobs(ctx context.Context) ([]string, error) {
	const pageSize = 100
	cursor := "00000000-0000-0000-0000-000000000000"
	var ids []string
	for {
		page, err := readStartup(ctx, s.log, func(attempt context.Context) (*apiclient.PaginatedJobs, *http.Response, error) {
			page, response, err := s.client.JobsAPI.ListJobs(attempt).
				Status(apiclient.JOBSTATUS_IN_PROGRESS).AfterId(cursor).Limit(pageSize).Execute()
			if err == nil && page == nil {
				return nil, response, fmt.Errorf("empty startup job page")
			}
			if err == nil {
				// An older API may ignore the cursor. Never dispatch a partial scan.
				previous := cursor
				for _, job := range page.Items {
					if job.Id <= previous {
						return nil, response, fmt.Errorf("startup job cursor did not advance")
					}
					previous = job.Id
				}
			}
			return page, response, err
		})
		if err != nil {
			return nil, err
		}
		for _, job := range page.Items {
			ids = append(ids, job.Id)
		}
		if len(page.Items) < pageSize {
			return ids, nil
		}
		cursor = ids[len(ids)-1]
	}
}

// Both startup reads are idempotent. Retry without logging response bodies,
// which may include a credential-bearing job payload.
func readStartup[T any](ctx context.Context, log *slog.Logger, read func(context.Context) (*T, *http.Response, error)) (*T, error) {
	for ctx.Err() == nil {
		attempt, cancel := context.WithTimeout(ctx, 30*time.Second)
		result, response, err := read(attempt)
		cancel()
		if err == nil {
			return result, nil
		}
		status := 0
		if response != nil {
			status = response.StatusCode
		}
		log.WarnContext(ctx, "Failed to read startup jobs, retrying", "http_status", status)
		select {
		case <-ctx.Done():
			return nil, ctx.Err()
		case <-time.After(time.Second):
		}
	}
	return nil, ctx.Err()
}

func (s *Service) pollProtectedCheckpoints(ctx, intake context.Context) {
	ticker := time.NewTicker(time.Second)
	defer ticker.Stop()
	for intake.Err() == nil {
		job, err := runnerapiclient.ClaimProtectedCheckpoint(ctx, s.client, s.completeLease)
		if err != nil && intake.Err() == nil {
			s.log.WarnContext(ctx, "Failed to claim protected checkpoint", "error", err)
		}
		if job != nil {
			s.executor.ExecuteProtectedCheckpoint(ctx, s.completeLease, *job)
		}
		select {
		case <-intake.Done():
			return
		case <-ticker.C:
		}
	}
}

func (s *Service) pollCompleteCreates(ctx, intake context.Context) {
	slots := make(chan struct{}, max(1, s.pollLimit))
	var inFlight sync.WaitGroup
	defer inFlight.Wait()
	for {
		if intake.Err() != nil {
			return
		}
		select {
		case slots <- struct{}{}:
		case <-intake.Done():
			return
		}

		if intake.Err() != nil {
			return
		}
		request, err := runnerapiclient.ClaimCompleteCreate(ctx, s.client, s.completeLease)
		if err == nil && request != nil {
			inFlight.Go(func() {
				defer func() { <-slots }()
				s.executor.ExecuteCompleteCreate(ctx, s.completeLease, *request)
			})
			continue
		}
		<-slots
		delay := time.Second
		if err != nil && intake.Err() == nil {
			s.log.WarnContext(ctx, "Failed to claim complete outbound create", "error", err)
			delay = 3 * time.Second
		}
		timer := time.NewTimer(delay)
		select {
		case <-timer.C:
		case <-intake.Done():
			timer.Stop()
			return
		}
	}
}

// pollJobs polls the API for pending jobs
func (s *Service) pollJobs(ctx context.Context) ([]apiclient.Job, error) {
	// Build poll request
	timeout := float32(s.pollTimeout.Seconds())
	limit := float32(s.pollLimit)

	req := s.client.JobsAPI.PollJobs(ctx).
		Timeout(timeout).
		Limit(limit)

	// The capabilities travel on every poll rather than only on the stored
	// healthcheck report: the poll is the claim, so the binary on the other
	// end must state what it can do at claim time.
	if len(s.capabilities) > 0 {
		req = req.Capabilities(strings.Join(s.capabilities, ","))
	}

	// Execute poll request
	resp, httpResp, err := req.Execute()
	if err != nil {
		// Check if it's a timeout (expected for long polling)
		if httpResp != nil && httpResp.StatusCode == 408 {
			// Timeout is normal for long polling, just return empty
			return []apiclient.Job{}, nil
		}
		return nil, err
	}

	if resp == nil {
		return []apiclient.Job{}, nil
	}

	return resp.GetJobs(), nil
}
