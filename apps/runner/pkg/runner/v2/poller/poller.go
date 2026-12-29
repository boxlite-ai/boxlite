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
	"slices"
	"strings"
	"time"

	apiclient "github.com/boxlite-ai/boxlite/libs/api-client-go"
	"github.com/boxlite-ai/runner/pkg/api/dto"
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
	proxy        *proxyClient
	log          *slog.Logger
	pollTimeout  time.Duration
	pollLimit    int
	capabilities []string
	executor     *executor.Executor
	client       *apiclient.APIClient
}

// NewService creates a new poller service
func NewService(cfg *PollerServiceConfig) (*Service, error) {
	apiClient, err := runnerapiclient.GetApiClient()
	if err != nil {
		return nil, fmt.Errorf("failed to create API client: %w", err)
	}

	// The startup GetJob request can replay work claimed by a different
	// binary. It needs the same capability check as the initial poll.
	if len(cfg.Capabilities) != 0 {
		apiClient.GetConfig().AddDefaultHeader("X-BoxLite-Runner-Capabilities", strings.Join(cfg.Capabilities, ","))
	}
	return &Service{
		proxy:        newProxyClient(apiClient, cfg.Executor),
		log:          cfg.Logger.With(slog.String("component", "poller")),
		pollTimeout:  cfg.PollTimeout,
		pollLimit:    cfg.PollLimit,
		capabilities: cfg.Capabilities,
		executor:     cfg.Executor,
		client:       apiClient,
	}, nil
}

// A replacement Runner can inherit jobs assigned to a more capable binary.
// Leave unsupported jobs for a worker that can finish their cleanup.
func (s *Service) canRecover(kind apiclient.JobType) bool {
	switch kind {
	case apiclient.JOBTYPE_UNKNOWN_DEFAULT_OPEN_API:
		return false
	case apiclient.JOBTYPE_RESIZE_BOX:
		return slices.Contains(s.capabilities, dto.BoxResizeCapability)
	case apiclient.JOBTYPE_MOUNT_VOLUME, apiclient.JOBTYPE_UNMOUNT_VOLUME:
		return slices.Contains(s.capabilities, dto.RuntimeMountsCapability)
	case apiclient.JOBTYPE_EXPORT_BOX, apiclient.JOBTYPE_IMPORT_BOX,
		apiclient.JOBTYPE_ROLLBACK_EXPORT_BOX, apiclient.JOBTYPE_ROLLBACK_IMPORT_BOX,
		apiclient.JOBTYPE_DISCARD_EXPORTED_BOX:
		return slices.Contains(s.capabilities, dto.MigrationCapability)
	default:
		return true
	}
}

// Start runs until intake closes. The process context keeps admitted work and
// the last mutating poll alive while the runner drains.
func (s *Service) Start(ctx, intake context.Context) {
	defer s.log.InfoContext(ctx, "Job poller stopped")
	if intake.Err() != nil {
		return
	}
	ids, err := s.listStartupJobs(intake)
	if err != nil {
		return
	}
	for _, id := range ids {
		job, err := readStartup(intake, s.log, func(attempt context.Context) (*apiclient.Job, *http.Response, error) {
			req := s.client.JobsAPI.GetJob(attempt, id)
			if len(s.capabilities) > 0 {
				req = req.Capabilities(strings.Join(dto.LiveCapabilities(s.capabilities), ","))
			}
			job, response, err := req.Execute()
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
		if job != nil && job.Status == apiclient.JOBSTATUS_IN_PROGRESS && s.canRecover(job.Type) {
			go s.executor.Recover(ctx, job)
		}
	}

	s.log.InfoContext(ctx, "Starting job poller")
	if s.proxy != nil {
		defer s.proxy.active.Wait()
	}
	for intake.Err() == nil {
		batch, err := s.pollJobs(ctx)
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
		if s.proxy != nil {
			s.proxy.dispatch(ctx, batch.AdditionalProperties["proxyTicket"])
		}
		jobs := batch.GetJobs()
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
			req := s.client.JobsAPI.ListJobs(attempt).
				Status(apiclient.JOBSTATUS_IN_PROGRESS).AfterId(cursor).Limit(pageSize)
			if len(s.capabilities) > 0 {
				req = req.Capabilities(strings.Join(dto.LiveCapabilities(s.capabilities), ","))
			}
			page, response, err := req.Execute()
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

// pollJobs polls the API for pending jobs
func (s *Service) pollJobs(ctx context.Context) (*apiclient.PollJobsResponse, error) {
	// Build poll request
	timeout := float32(s.pollTimeout.Seconds())
	limit := float32(s.pollLimit)

	req := s.client.JobsAPI.PollJobs(ctx).
		Timeout(timeout).
		Limit(limit)

	// The capabilities travel on every poll rather than only on the stored
	// healthcheck report: the poll is the claim, so the binary on the other
	// end must state what it can do at claim time.
	live := dto.LiveCapabilities(s.capabilities)
	live = slices.DeleteFunc(live, func(c string) bool { return c == dto.OutboundProxyCapability })
	if s.proxy != nil {
		if len(s.proxy.slots) < cap(s.proxy.slots) {
			live = append(live, dto.OutboundProxyCapability)
		} else {
			// Keep serving ordinary work while all proxy workers are busy.
			req = req.Timeout(min(timeout, 5))
		}
	}
	if len(live) > 0 {
		req = req.Capabilities(strings.Join(live, ","))
	}

	// Execute poll request
	resp, httpResp, err := req.Execute()
	if err != nil {
		// Check if it's a timeout (expected for long polling)
		if httpResp != nil && httpResp.StatusCode == 408 {
			// Timeout is normal for long polling, just return empty
			return &apiclient.PollJobsResponse{}, nil
		}
		return nil, err
	}

	if resp == nil {
		return &apiclient.PollJobsResponse{}, nil
	}

	return resp, nil
}
