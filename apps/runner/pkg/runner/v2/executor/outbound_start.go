// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package executor

import (
	"context"
	"crypto/sha256"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"time"

	api "github.com/boxlite-ai/boxlite/libs/api-client-go"
	sdk "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/pkg/api/dto"
	"github.com/google/uuid"
)

// The file name binds the result to one attempt. Never store the create
// payload: it may contain credentials and customer environment variables.
type startupRecord struct {
	Box       string
	Type      api.JobType
	Policy    [32]byte
	Phase     string
	NativeID  string
	StartedAt time.Time
	Version   string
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

func newRecord(job *api.Job, p *dto.OutboundNetworkPolicy) startupRecord {
	data, _ := json.Marshal(p)
	return startupRecord{Box: job.ResourceId, Type: job.Type, Policy: sha256.Sum256(data), Phase: "unexecuted"}
}

func (e *Executor) startupFile(id string) (string, error) {
	parsed, err := uuid.Parse(id)
	if err != nil || parsed.String() != id || e.checkpointWorkDir == "" {
		return "", fmt.Errorf("invalid startup path or job ID")
	}
	return filepath.Join(filepath.Dir(e.checkpointWorkDir), "outbound-starts", parsed.String()+".json"), nil
}

func (r startupRecord) save(path string, first bool) error {
	dir := filepath.Dir(path)
	if err := os.MkdirAll(dir, 0700); err != nil {
		return err
	}
	tmp, err := os.CreateTemp(dir, ".startup-*")
	if err != nil {
		return err
	}
	defer os.Remove(tmp.Name())
	if err = json.NewEncoder(tmp).Encode(r); err == nil {
		err = tmp.Sync()
	}
	if closeErr := tmp.Close(); err == nil {
		err = closeErr
	}
	if err != nil {
		return err
	}
	if first {
		err = os.Link(tmp.Name(), path)
	} else {
		err = os.Rename(tmp.Name(), path)
	}
	if err != nil {
		return err
	}
	folder, err := os.Open(dir)
	if err != nil {
		return err
	}
	defer folder.Close()
	return folder.Sync()
}

func readStartupRecord(path string) (startupRecord, error) {
	var r startupRecord
	data, err := os.ReadFile(path)
	if err == nil {
		err = json.Unmarshal(data, &r)
	}
	return r, err
}

func (e *Executor) HandoffStartup(job *api.Job) error {
	p := startupPolicy(job)
	if p == nil {
		return nil
	}
	path, err := e.startupFile(job.Id)
	if err != nil {
		return err
	}
	return newRecord(job, p).save(path, true)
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

func (e *Executor) currentStartup(ctx context.Context, id string, r startupRecord) (*api.Job, error) {
	job, response, err := e.client.JobsAPI.GetJob(ctx, id).Capabilities(strings.Join(dto.CompiledCapabilities(), ",")).Execute()
	if response != nil && response.Body != nil {
		response.Body.Close()
	}
	if err != nil || job == nil || job.Id != id || job.Type != r.Type || job.ResourceId != r.Box || job.ResourceType != "BOX" {
		return nil, fmt.Errorf("cannot confirm job ownership")
	}
	if job.Status == api.JOBSTATUS_COMPLETED || job.Status == api.JOBSTATUS_FAILED {
		return nil, nil
	}
	p := startupPolicy(job)
	if job.Status != api.JOBSTATUS_IN_PROGRESS || p == nil || !p.Complete() || p.Validate() != nil || newRecord(job, p).Policy != r.Policy {
		return nil, fmt.Errorf("startup job no longer matches")
	}
	return job, nil
}

func (e *Executor) runStartup(ctx context.Context, job *api.Job, p *dto.OutboundNetworkPolicy, entry *jobCacheEntry) error {
	unlock := e.lockBox(job.ResourceId)
	defer unlock()
	if entry != nil {
		// Retries for these jobs always use the durable result, never a cached
		// HTTP response that could predate a different lifecycle.
		defer func() { cache := e.directJobCache(); cache.markReported(entry); cache.complete(entry, nil) }()
	}
	path, err := e.startupFile(job.Id)
	if err != nil {
		return err
	}
	_, replaying := ctx.Value(startupRecoveryKey{}).(bool)
	if !replaying {
		if err = e.HandoffStartup(job); err != nil {
			return err
		}
		if err = e.updateJobStatus(ctx, job, api.JOBSTATUS_IN_PROGRESS, nil, nil); err != nil {
			return err
		}
	}
	r, err := readStartupRecord(path)
	if err != nil {
		return err
	}
	return e.resumeStartup(ctx, path, job, p, r)
}

// Caller holds the Box lock. An executing receipt left by a previous
// executor cannot prove whether the native operation took effect.
func (e *Executor) resumeStartup(ctx context.Context, path string, job *api.Job, p *dto.OutboundNetworkPolicy, r startupRecord) error {
	if r.Box != job.ResourceId || r.Type != job.Type || r.Policy != newRecord(job, p).Policy {
		return fmt.Errorf("startup receipt mismatch")
	}
	if r.Phase != "unexecuted" && r.Phase != "executing" {
		return e.reportStartup(ctx, path, job.Id, r)
	}
	current, err := e.currentStartup(ctx, job.Id, r)
	if err != nil {
		return err
	}
	if current == nil {
		return os.Remove(path)
	}
	if r.Phase == "executing" {
		r.Phase = "failed"
		if err = r.save(path, false); err != nil {
			return err
		}
		return e.reportStartup(ctx, path, job.Id, r)
	}
	r.Phase = "executing"
	if err = r.save(path, false); err != nil {
		return err
	}
	var result any
	ctx, observation := dto.ObserveStartup(ctx, p)
	if job.Type == api.JOBTYPE_START_BOX {
		var before *sdk.BoxInfo
		before, err = e.savedStartup(ctx, r.Box, p)
		if err == nil && before.State == sdk.StateRunning {
			err = fmt.Errorf("startup target already running")
		}
	}
	if err == nil {
		result, err = e.dispatchJob(ctx, current)
	}
	if err != nil {
		r.Phase = "failed"
	} else {
		info, lookupErr := e.savedStartup(ctx, r.Box, p)
		if lookupErr != nil || !observation.Confirms(info) {
			r.Phase = "failed"
		} else {
			r.Phase = "started"
			r.NativeID, r.StartedAt = info.ID, info.StartedAt
			r.Version = result.(dto.StartBoxResponse).DaemonVersion
		}
	}
	if err = r.save(path, false); err != nil {
		return err
	}
	return e.reportStartup(ctx, path, job.Id, r)
}

func (e *Executor) reportStartup(ctx context.Context, path, id string, r startupRecord) error {
	if r.Phase != "failed" && r.Phase != "started" {
		return fmt.Errorf("startup result uncertain")
	}
	job, err := e.currentStartup(ctx, id, r)
	if err != nil {
		return err
	}
	if job == nil {
		return os.Remove(path)
	}
	if r.Phase == "failed" {
		reason := "extended startup failed"
		err = e.updateJobStatus(ctx, job, api.JOBSTATUS_FAILED, nil, &reason)
	} else {
		info, lookupErr := e.savedStartup(ctx, r.Box, startupPolicy(job))
		if lookupErr != nil || info.ID != r.NativeID || !info.StartedAt.Equal(r.StartedAt) || (info.State != sdk.StateRunning && info.State != sdk.StateStopped) {
			return fmt.Errorf("startup instance changed")
		}
		err = e.updateJobStatus(ctx, job, api.JOBSTATUS_COMPLETED, dto.StartBoxResponse{DaemonVersion: r.Version}, nil)
	}
	if err != nil {
		return err
	}
	return os.Remove(path)
}

func (e *Executor) RetryStartupReports(ctx context.Context) {
	if e.checkpointWorkDir == "" {
		return
	}
	dir := filepath.Join(filepath.Dir(e.checkpointWorkDir), "outbound-starts")
	files, err := os.ReadDir(dir)
	if err != nil && !errors.Is(err, os.ErrNotExist) {
		e.log.WarnContext(ctx, "Cannot list startup receipts", "error", err)
	}
	for _, file := range files {
		id, ok := strings.CutSuffix(file.Name(), ".json")
		if !ok || ctx.Err() != nil {
			continue
		}
		path, err := e.startupFile(id)
		if err != nil {
			continue
		}
		r, err := readStartupRecord(path)
		if err != nil {
			continue
		}
		unlock := e.lockBox(r.Box)
		if saved, readErr := readStartupRecord(path); readErr == nil && saved == r {
			if err = e.retryStartup(ctx, path, id, r); err != nil {
				e.log.WarnContext(ctx, "Startup callback pending", "job_id", id, "error", err)
			}
		}
		unlock()
	}
}

func (e *Executor) retryStartup(ctx context.Context, path, id string, r startupRecord) error {
	if r.Phase != "unexecuted" && r.Phase != "executing" {
		return e.reportStartup(ctx, path, id, r)
	}
	job, err := e.currentStartup(ctx, id, r)
	if err != nil {
		return err
	}
	if job == nil {
		return os.Remove(path)
	}
	if r.Phase == "unexecuted" {
		if err := e.updateJobStatus(ctx, job, api.JOBSTATUS_IN_PROGRESS, nil, nil); err != nil {
			return err
		}
	}
	return e.resumeStartup(context.WithValue(ctx, startupRecoveryKey{}, true), path, job, startupPolicy(job), r)
}
