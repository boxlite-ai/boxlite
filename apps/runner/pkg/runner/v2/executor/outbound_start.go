// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package executor

import (
	"context"
	"crypto/sha256"
	"encoding/json"
	"fmt"
	"net/http"
	"strings"
	"time"

	api "github.com/boxlite-ai/boxlite/libs/api-client-go"
	sdk "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/pkg/api/dto"
	"go.opentelemetry.io/otel/trace"
)

// Keep only non-secret evidence needed to recheck a delayed success report.
type startupEvidence struct {
	box       string
	kind      api.JobType
	policy    [32]byte
	nativeID  string
	startedAt time.Time
	claimCaps string
}

func startupPolicy(job *api.Job) *dto.OutboundNetworkPolicy {
	if job.Type != api.JOBTYPE_CREATE_BOX && job.Type != api.JOBTYPE_START_BOX {
		return nil
	}
	return jobPolicy(job)
}

func jobPolicy(job *api.Job) *dto.OutboundNetworkPolicy {
	if job.Payload == nil {
		return nil
	}
	var p struct {
		Outbound *dto.OutboundNetworkPolicy `json:"outbound"`
	}
	if json.Unmarshal([]byte(*job.Payload), &p) != nil {
		return nil
	}
	return p.Outbound
}

func policyDigest(p *dto.OutboundNetworkPolicy) [32]byte {
	data, _ := json.Marshal(p)
	return sha256.Sum256(data)
}

func (e *Executor) savedStartup(ctx context.Context, id string, p *dto.OutboundNetworkPolicy) (*sdk.BoxInfo, error) {
	reader, ok := e.backend.(interface {
		SavedBoxInfo(context.Context, string) (*sdk.BoxInfo, error)
	})
	if !ok {
		return nil, fmt.Errorf("missing native policy reader")
	}
	info, err := dto.ReadStartupInfo(ctx, func(readCtx context.Context) (*sdk.BoxInfo, error) {
		return reader.SavedBoxInfo(readCtx, id)
	})
	if err != nil || info == nil || !p.Matches(info.Network) {
		return nil, fmt.Errorf("cannot confirm saved outbound policy")
	}
	return info, nil
}

// A temporary lookup failure can delay a report, but must never permit execution.
type assignmentUnavailable struct {
	error
	response *http.Response
}

func (e *Executor) readAssignment(ctx context.Context, id string, proof *startupEvidence, preflight bool) (*api.Job, error) {
	for attempt := 0; ; attempt++ {
		if err := ctx.Err(); err != nil {
			return nil, err
		}
		// Recheck the same assignment for reporting. A later route loss affects
		// new starts, but cannot invalidate an already observed startup.
		if preflight {
			proof.claimCaps = strings.Join(dto.LiveCapabilities(dto.CompiledCapabilities()), ",")
		}
		requestCtx, cancel := context.WithTimeout(ctx, 10*time.Second)
		job, response, err := e.client.JobsAPI.GetJob(requestCtx, id).Capabilities(proof.claimCaps).Execute()
		cancel()
		if response != nil && response.Body != nil {
			response.Body.Close()
		}
		if ctx.Err() != nil {
			return nil, ctx.Err()
		}
		if err == nil || (response != nil && response.StatusCode != http.StatusTooManyRequests && response.StatusCode < 500) {
			return job, err
		}
		// Terminal retries use the report deadline and back off outside the Box lock.
		if !preflight {
			return nil, &assignmentUnavailable{err, response}
		}
		if attempt != 0 {
			return nil, err
		}
		delay := jobStatusRetryDelay(response, time.Second)
		if until, ok := ctx.Deadline(); ok && time.Until(until) <= delay {
			return nil, err
		}
		select {
		case <-ctx.Done():
			return nil, ctx.Err()
		case <-time.After(delay):
		}
	}
}

func (e *Executor) currentStartup(ctx context.Context, id string, proof *startupEvidence, preflight bool) (*api.Job, error) {
	job, err := e.readAssignment(ctx, id, proof, preflight)
	if err != nil {
		return nil, err
	}
	if job == nil || job.Id != id || job.Type != proof.kind || job.ResourceId != proof.box || job.ResourceType != "BOX" {
		return nil, fmt.Errorf("cannot confirm job ownership")
	}
	p := startupPolicy(job)
	if job.Status != api.JOBSTATUS_IN_PROGRESS || p == nil || !p.Complete() || p.Validate() != nil || policyDigest(p) != proof.policy {
		return nil, fmt.Errorf("startup job no longer matches")
	}
	return job, nil
}

// A nil result means this worker never obtained execution authority. A
// competing worker may own the attempt, so even a failure report is unsafe.
func (e *Executor) runStartup(ctx context.Context, job *api.Job, p *dto.OutboundNetworkPolicy) *jobResult {
	unlock := e.lockBox(ctx, job.ResourceId)
	defer unlock()
	reason := "extended startup failed"
	deadline := jobDeadline(job)
	if deadline.IsZero() || !time.Now().Before(deadline) {
		return nil
	}
	failed := &jobResult{status: api.JOBSTATUS_FAILED, errorMessage: &reason, reportBy: deadline}
	if ctx.Value(startupRecoveryKey{}) == true {
		// Recovery only lists acknowledged attempts. A running guest cannot
		// tell us whether this particular attempt succeeded.
		return failed
	}
	proof := &startupEvidence{box: job.ResourceId, kind: job.Type, policy: policyDigest(p)}
	claimCtx, cancel := context.WithDeadline(trace.ContextWithSpan(e.reportCtx, trace.SpanFromContext(ctx)), deadline)
	defer cancel()
	stopClaim := context.AfterFunc(ctx, cancel)
	defer stopClaim()
	if ctx.Err() != nil {
		return nil
	}
	current, err := e.currentStartup(claimCtx, job.Id, proof, true)
	claim := &jobResult{status: api.JOBSTATUS_IN_PROGRESS, reportBy: deadline}
	if err != nil || e.updateJobStatus(claimCtx, job, claim) != nil || claimCtx.Err() != nil {
		return nil
	}
	failed.reportBy = claim.reportBy
	ctx, end := context.WithDeadline(ctx, claim.reportBy)
	defer end()
	stop := context.AfterFunc(e.reportCtx, end)
	defer stop()
	if ctx.Err() != nil || e.reportCtx.Err() != nil {
		return failed
	}
	ctx, observation := dto.ObserveStartup(ctx, p)
	if job.Type == api.JOBTYPE_START_BOX {
		before, err := e.savedStartup(ctx, proof.box, p)
		// Full checkpoints await their first start in Configured, disk imports in Stopped.
		if err != nil || (before.State != sdk.StateStopped && before.State != sdk.StateConfigured) {
			return failed
		}
	}
	result, err := e.dispatchJob(ctx, current, claim.reportBy)
	if err != nil {
		return failed
	}
	info, err := e.savedStartup(ctx, proof.box, p)
	if err != nil || !observation.Confirms(info) {
		return failed
	}
	proof.nativeID, proof.startedAt = info.ID, info.StartedAt
	return &jobResult{status: api.JOBSTATUS_COMPLETED, resultMetadata: result, startup: proof, reportBy: claim.reportBy}
}

func (e *Executor) confirmStartup(ctx context.Context, id string, proof *startupEvidence) error {
	unlock := e.lockBox(ctx, proof.box)
	defer unlock()
	current, err := e.currentStartup(ctx, id, proof, false)
	if err != nil {
		return err
	}
	info, err := e.savedStartup(ctx, proof.box, startupPolicy(current))
	if err != nil || info.ID != proof.nativeID || !info.StartedAt.Equal(proof.startedAt) ||
		(info.State != sdk.StateRunning && info.State != sdk.StateStopped) {
		return fmt.Errorf("startup instance changed")
	}
	return nil
}
