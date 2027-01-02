// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package executor

import (
	"context"
	"errors"
	"fmt"
	"strings"

	apiclient "github.com/boxlite-ai/boxlite/libs/api-client-go"
	"github.com/boxlite-ai/runner/pkg/api/dto"
	"github.com/boxlite-ai/runner/pkg/backend"
	"github.com/boxlite-ai/runner/pkg/checkpoint"
)

// Migration owns the BACKUP slot while ordinary lifecycle jobs retain the BOX slot.
func (e *Executor) migrationReference(job *apiclient.Job) (checkpoint.Reference, error) {
	var ref checkpoint.Reference
	if err := e.parsePayload(job.Payload, &ref); err != nil {
		return ref, err
	}
	if job.Type == apiclient.JOBTYPE_EXPORT_BOX {
		ref.ExportJobID = job.Id
	}
	if job.ResourceType != "BACKUP" || ref.SourceBoxID != job.ResourceId || !strings.HasPrefix(ref.ArcPath, "gs://") || ref.NormalizedKind() != checkpoint.KindDisk {
		return ref, fmt.Errorf("invalid migration capture for %s", job.ResourceId)
	}
	return ref, nil
}

func (e *Executor) exportBox(ctx context.Context, job *apiclient.Job) (any, error) {
	var check struct {
		CheckImageAt string                        `json:"checkImageAt"`
		Bindings     *checkpoint.MigrationBindings `json:"bindings"`
	}
	if err := e.parsePayload(job.Payload, &check); err != nil {
		return nil, err
	}
	if check.CheckImageAt != "" {
		source, ok := e.backend.(interface {
			MigrationSource(context.Context, string, *checkpoint.MigrationBindings) (checkpoint.MigrationSource, error)
		})
		if !ok || job.ResourceType != "BACKUP" || job.ResourceId == "" {
			return nil, fmt.Errorf("invalid migration image check")
		}
		result, err := source.MigrationSource(ctx, job.ResourceId, check.Bindings)
		if err != nil {
			return nil, err
		}
		return result, nil
	}
	ref, err := e.migrationReference(job)
	if err != nil {
		return nil, err
	}
	artifacts, err := e.checkpointSetup(ref.ArcPath)
	if err != nil {
		return nil, err
	}
	exporter, ok := e.backend.(interface {
		ExportMigration(context.Context, checkpoint.Reference, string, *checkpoint.MigrationBindings) (checkpoint.CaptureResult, error)
		CheckMigrationSource(context.Context, checkpoint.Artifact) error
	})
	if !ok {
		return nil, fmt.Errorf("backend cannot capture a migration")
	}
	archive, err := artifacts.Export(ctx, ref, func(ctx context.Context, directory string) (checkpoint.CaptureResult, error) {
		capture, err := exporter.ExportMigration(ctx, ref, directory, check.Bindings)
		if err == nil && capture.SourceNativeID == "" {
			return capture, fmt.Errorf("migration requires the captured native box ID")
		}
		return capture, err
	})
	if err != nil {
		block := ""
		switch {
		case errors.Is(err, checkpoint.ErrImageDigest):
			block = "image"
		case errors.Is(err, checkpoint.ErrMigrationMounts):
			block = "mounts"
		default:
			return nil, err
		}
		return map[string]string{"operationId": ref.CheckpointID, "sourceBlock": block}, err
	}
	// A replay can reuse the archive without invoking the capture callback.
	if err := exporter.CheckMigrationSource(ctx, archive); err != nil {
		return nil, err
	}
	return artifacts.Upload(ctx, archive, e.archiveStore)
}

// A retry can report the sealed result without the original job payload.
// Release only the uploaded bytes. Retirement still needs the native identity.
func (e *Executor) acknowledgeMigrationExport(ctx context.Context, job *apiclient.Job, result any) {
	archive, ok := result.(checkpoint.Artifact)
	if !ok || archive.ExportJobID != job.Id || archive.SourceBoxID != job.ResourceId {
		return
	}
	artifacts := checkpoint.Artifacts{Root: e.checkpointWorkDir}
	if err := artifacts.Acknowledge(ctx, archive); err != nil {
		e.log.WarnContext(ctx, "failed to release local migration archive", "job_id", job.Id, "error", err)
	}
}

func (e *Executor) migrationRestore(job *apiclient.Job) (checkpoint.RestoreRequest, error) {
	var req checkpoint.RestoreRequest
	if err := e.parsePayload(job.Payload, &req); err != nil {
		return req, err
	}
	if job.ResourceType != "BACKUP" || req.Mode != "create" || req.Target != job.ResourceId || req.Archive.SourceBoxID != req.Target || req.OperationID != req.Archive.CheckpointID || req.Archive.NormalizedKind() != checkpoint.KindDisk || !strings.HasPrefix(req.Archive.ArcPath, "gs://") {
		return req, fmt.Errorf("invalid migration restore for %s", job.ResourceId)
	}
	return req, nil
}

func (e *Executor) importBox(ctx context.Context, job *apiclient.Job) (any, error) {
	// Terminal callbacks and replay caches must never retain a delivery token
	// or inline value. Only use the claim response for this attempt.
	defer func() { job.Payload = nil }()
	var probe struct {
		CheckAgentsFor string                        `json:"checkAgentsFor"`
		RequiresAgents bool                          `json:"requiresAgents"`
		RestartPin     string                        `json:"restartPin"`
		Bindings       *checkpoint.MigrationBindings `json:"bindings"`
		Secrets        []dto.SecretDTO               `json:"secrets"`
		Credential     *struct {
			Token string `json:"token"`
		} `json:"secretCredential"`
	}
	if err := e.parsePayload(job.Payload, &probe); err != nil {
		if job.Payload == nil || *job.Payload == "" {
			return nil, err
		}
		return nil, fmt.Errorf("failed to unmarshal migration payload")
	}
	if probe.CheckAgentsFor != "" {
		target, ok := e.backend.(interface {
			CheckMigrationTarget(context.Context, bool, string, *checkpoint.MigrationBindings) error
		})
		if !ok || job.ResourceType != "BACKUP" || job.ResourceId == "" || probe.Credential != nil || len(probe.Secrets) != 0 {
			return nil, fmt.Errorf("invalid migration target check")
		}
		err := target.CheckMigrationTarget(ctx, probe.RequiresAgents, probe.RestartPin, probe.Bindings)
		if err == nil && probe.Bindings != nil && probe.Bindings.SecretServer {
			_, err = e.secretFetcher.identity(ctx)
		}
		if err != nil {
			e.log.WarnContext(ctx, "destination unavailable for migration", "job_id", job.Id, "error", err)
		}
		return map[string]bool{"agentsReady": err == nil}, nil
	}
	req, err := e.migrationRestore(job)
	if err != nil {
		return nil, err
	}
	failed := checkpoint.RestoreResult{OperationID: req.OperationID, Sequence: req.Sequence}
	artifacts, err := e.checkpointSetup(req.Archive.ArcPath)
	if err != nil {
		return failed, err
	}
	restorer, ok := e.backend.(backend.CheckpointRestorer)
	if !ok {
		return failed, fmt.Errorf("backend cannot restore a migration")
	}
	if req.Bindings != nil && len(req.Bindings.SecretNames) > 0 {
		if ctx.Value(startupRecoveryKey{}) == true {
			return failed, fmt.Errorf("migration requires a fresh secret delivery")
		}
		if req.Archive.SourceNativeID == "" {
			return failed, fmt.Errorf("missing migration source identity")
		}
		names := req.Bindings.SecretNames
		if req.Bindings.SecretServer {
			if probe.Credential == nil || probe.Credential.Token == "" || len(probe.Secrets) != 0 || e.secretFetcher == nil {
				return failed, fmt.Errorf("invalid migration secret credential")
			}
			requested := make([]dto.SecretDTO, len(names))
			for i, name := range names {
				requested[i].Name = name
			}
			req.Secrets, err = e.secretFetcher.fetch(ctx, req.Target, probe.Credential.Token, requested)
			if err != nil {
				return failed, err
			}
		} else {
			if probe.Credential != nil || len(probe.Secrets) != len(names) {
				return failed, fmt.Errorf("missing inline migration secrets")
			}
			req.Secrets = probe.Secrets
		}
	} else if probe.Credential != nil || len(probe.Secrets) != 0 {
		return failed, fmt.Errorf("unexpected migration secrets")
	}
	result, err := restorer.RestoreCheckpoint(ctx, req, job.Id, artifacts, e.archiveStore)
	if err == nil {
		return result, nil
	}
	// The restore worker may still publish after cancellation. An accepted
	// disk with a cleanup error also needs reconciliation on this target.
	if result.NativeID != "" || errors.Is(err, context.Canceled) || errors.Is(err, context.DeadlineExceeded) {
		return nil, err
	}
	return failed, err
}

func (e *Executor) rollbackImportBox(ctx context.Context, job *apiclient.Job) (any, error) {
	req, err := e.migrationRestore(job)
	if err != nil {
		return nil, err
	}
	cleaner, ok := e.backend.(backend.MigrationCleaner)
	if !ok {
		return nil, fmt.Errorf("backend cannot roll back a migration")
	}
	return nil, cleaner.CancelMigration(ctx, req)
}

func (e *Executor) rollbackExportBox(ctx context.Context, job *apiclient.Job) (any, error) {
	return nil, e.retireMigration(ctx, job, false)
}

func (e *Executor) discardExportedBox(ctx context.Context, job *apiclient.Job) (any, error) {
	return nil, e.retireMigration(ctx, job, true)
}

func (e *Executor) retireMigration(ctx context.Context, job *apiclient.Job, discard bool) error {
	ref, err := e.migrationReference(job)
	if err != nil {
		return err
	}
	artifacts, err := e.checkpointSetup(ref.ArcPath)
	if err != nil {
		return err
	}
	nativeID, err := artifacts.RetireMigration(ctx, ref, e.archiveStore, discard)
	if err != nil {
		return err
	}
	cleaner, ok := e.backend.(backend.MigrationCleaner)
	if !ok {
		return fmt.Errorf("backend cannot discard a migrated disk")
	}
	if !discard {
		return cleaner.ReleaseMigrationSource(ctx, ref)
	}
	return cleaner.DiscardMigrationSource(ctx, ref, nativeID)
}
