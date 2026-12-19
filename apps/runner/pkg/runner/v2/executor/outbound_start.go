// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package executor

import (
	"context"
	"crypto/sha256"
	"encoding/json"
	"fmt"
	"strings"
	"time"

	api "github.com/boxlite-ai/boxlite/libs/api-client-go"
	sdk "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/pkg/api/dto"
)

// Keep only non-secret evidence needed to recheck a delayed success report.
type startupEvidence struct {
	box       string
	kind      api.JobType
	policy    [32]byte
	nativeID  string
	startedAt time.Time
}

func startupPolicy(job *api.Job) *dto.OutboundNetworkPolicy {
	if job.Payload == nil || (job.Type != api.JOBTYPE_CREATE_BOX && job.Type != api.JOBTYPE_START_BOX) {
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
	info, err := reader.SavedBoxInfo(ctx, id)
	if err != nil || info == nil || !p.Matches(info.Network) {
		return nil, fmt.Errorf("cannot confirm saved outbound policy")
	}
	return info, nil
}

func (e *Executor) currentStartup(ctx context.Context, id string, proof *startupEvidence) (*api.Job, error) {
	ctx, cancel := context.WithTimeout(ctx, 10*time.Second)
	defer cancel()
	job, response, err := e.client.JobsAPI.GetJob(ctx, id).Capabilities(strings.Join(dto.CompiledCapabilities(), ",")).Execute()
	if response != nil && response.Body != nil {
		response.Body.Close()
	}
	if err != nil || job == nil || job.Id != id || job.Type != proof.kind || job.ResourceId != proof.box || job.ResourceType != "BOX" {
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
	unlock := e.lockBox(job.ResourceId)
	defer unlock()
	reason := "extended startup failed"
	failed := &jobResult{status: api.JOBSTATUS_FAILED, errorMessage: &reason}
	if ctx.Value(startupRecoveryKey{}) == true {
		// Recovery only lists acknowledged attempts. A running guest cannot
		// tell us whether this particular attempt succeeded.
		return failed
	}
	proof := &startupEvidence{box: job.ResourceId, kind: job.Type, policy: policyDigest(p)}
	claimCtx := e.reportCtx
	if updated, err := time.Parse(time.RFC3339Nano, job.GetUpdatedAt()); err == nil {
		var cancel context.CancelFunc
		claimCtx, cancel = context.WithDeadline(claimCtx, updated.Add(10*time.Minute-5*time.Second))
		defer cancel()
	}
	current, err := e.currentStartup(claimCtx, job.Id, proof)
	if err != nil || e.updateJobStatus(claimCtx, job, &jobResult{status: api.JOBSTATUS_IN_PROGRESS}) != nil {
		return nil
	}
	ctx, observation := dto.ObserveStartup(ctx, p)
	if job.Type == api.JOBTYPE_START_BOX {
		before, err := e.savedStartup(ctx, proof.box, p)
		if err != nil || before.State != sdk.StateStopped {
			return failed
		}
	}
	result, err := e.dispatchJob(ctx, current)
	if err != nil {
		return failed
	}
	info, err := e.savedStartup(ctx, proof.box, p)
	if err != nil || !observation.Confirms(info) {
		return failed
	}
	proof.nativeID, proof.startedAt = info.ID, info.StartedAt
	return &jobResult{status: api.JOBSTATUS_COMPLETED, resultMetadata: result, startup: proof}
}

func (e *Executor) confirmStartup(ctx context.Context, id string, proof *startupEvidence) error {
	unlock := e.lockBox(proof.box)
	defer unlock()
	current, err := e.currentStartup(ctx, id, proof)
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
