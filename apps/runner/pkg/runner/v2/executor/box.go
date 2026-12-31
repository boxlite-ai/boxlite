/*
 * Copyright 2025 BoxLite AI (originally Daytona Platforms Inc.
 * SPDX-License-Identifier: AGPL-3.0
 */

package executor

import (
	"context"
	"errors"
	"fmt"
	"strings"
	"time"

	apiclient "github.com/boxlite-ai/boxlite/libs/api-client-go"
	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/pkg/api/dto"
	"github.com/boxlite-ai/runner/pkg/backend"
	bl "github.com/boxlite-ai/runner/pkg/boxlite"
	"github.com/boxlite-ai/runner/pkg/checkpoint"
	"github.com/boxlite-ai/runner/pkg/common"
	"go.opentelemetry.io/otel"
	"go.opentelemetry.io/otel/attribute"
	"go.opentelemetry.io/otel/codes"
	"go.opentelemetry.io/otel/trace"
)

func (e *Executor) createBox(ctx context.Context, job *apiclient.Job) (any, error) {
	prepareCtx, prepareSpan := otel.Tracer("runner").Start(ctx, "job.prepare",
		trace.WithAttributes(attribute.String("box_id", job.GetResourceId())))
	// Terminal status callbacks need only the job ID. Drop the wire payload on
	// every exit, including malformed credentials, without retaining its token.
	defer func() { job.Payload = nil }()
	var payload createBoxJobPayload
	err := e.parsePayload(job.Payload, &payload)
	if err != nil {
		prepareSpan.SetStatus(codes.Error, "failed to unmarshal CREATE_BOX payload")
		prepareSpan.End()
		// JSON/type errors can include credential or policy contents.
		return nil, fmt.Errorf("invalid create payload")
	}
	if err := validateCreateSecrets(job, payload); err != nil {
		prepareSpan.RecordError(err)
		prepareSpan.SetStatus(codes.Error, "invalid create secrets")
		prepareSpan.End()
		return nil, err
	}
	createBoxDto, err := createWithOutbound(payload, job.ResourceId)
	if err != nil {
		prepareSpan.End()
		return nil, err
	}
	if payload.SecretCredential != nil {
		if err := e.resolveCreateSecrets(prepareCtx, &createBoxDto, payload.SecretCredential.Token); err != nil {
			prepareSpan.RecordError(err)
			prepareSpan.SetStatus(codes.Error, "failed to resolve create secrets")
			prepareSpan.End()
			return nil, err
		}
	}
	prepareSpan.End()

	createBoxDto.BootLimits = payload.BootLimits
	_, daemonVersion, err := e.backend.Create(bl.DirectV2(ctx), createBoxDto)
	if err != nil {
		common.ContainerOperationCount.WithLabelValues("create", string(common.PrometheusOperationStatusFailure)).Inc()
		if payload.SecretCredential != nil {
			return nil, fmt.Errorf("box creation failed after secret credential processing")
		}
		return nil, common.FormatRecoverableError(err)
	}

	common.ContainerOperationCount.WithLabelValues("create", string(common.PrometheusOperationStatusSuccess)).Inc()

	return dto.StartBoxResponse{
		DaemonVersion: daemonVersion,
	}, nil
}

func (e *Executor) startBox(ctx context.Context, job *apiclient.Job) (any, error) {
	var payload dto.StartBoxOptions
	err := e.parsePayload(job.Payload, &payload)
	if err != nil {
		return nil, fmt.Errorf("failed to unmarshal payload: %w", err)
	}

	payload.AuthorizeMigrationStart = func(ctx context.Context) (string, error) {
		return e.authorizeMigrationStart(ctx, job)
	}
	daemonVersion, err := e.backend.Start(bl.DirectV2(ctx), job.ResourceId, payload)
	if err != nil {
		return nil, common.FormatRecoverableError(err)
	}

	return dto.StartBoxResponse{
		DaemonVersion: daemonVersion,
	}, nil
}

// Only a held source needs a fresh assignment. Never take the release key
// from the delivered job, which may have arrived after a handoff.
func (e *Executor) authorizeMigrationStart(ctx context.Context, job *apiclient.Job) (string, error) {
	if err := ctx.Err(); err != nil {
		return "", err
	}
	if job.ResourceType != "BOX" || job.Id == "" || job.ResourceId == "" {
		return "", fmt.Errorf("invalid migration start assignment")
	}
	ctx, cancel := context.WithTimeout(ctx, 10*time.Second)
	defer cancel()
	caps := append(dto.LiveCapabilities(dto.CompiledCapabilities()), "migration-start")
	current, response, err := e.client.JobsAPI.GetJob(ctx, job.Id).Capabilities(strings.Join(caps, ",")).Execute()
	if response != nil && response.Body != nil {
		response.Body.Close()
	}
	if err != nil || ctx.Err() != nil || current == nil || current.Id != job.Id ||
		current.Type != apiclient.JOBTYPE_START_BOX || current.Status != apiclient.JOBSTATUS_IN_PROGRESS ||
		current.ResourceType != "BOX" || current.ResourceId != job.ResourceId {
		return "", fmt.Errorf("cannot confirm migration start assignment")
	}
	var grant map[string]string
	if e.parsePayload(current.Payload, &grant) != nil || len(grant) != 1 || grant["migrationKey"] == "" ||
		current.GetPayload() == job.GetPayload() {
		return "", fmt.Errorf("missing migration start authorization")
	}
	return grant["migrationKey"], nil
}

func (e *Executor) stopBox(ctx context.Context, job *apiclient.Job) (any, error) {
	var payload struct {
		dto.StopBoxDTO
		checkpoint.DrainStop
		Reason string `json:"reason"`
	}
	if job.Payload != nil {
		_ = e.parsePayload(job.Payload, &payload)
	}
	if payload.Reason == "runner_drain" {
		drain, ok := e.backend.(interface {
			StopForMigration(context.Context, string, checkpoint.DrainStop) error
		})
		if !ok || job.ResourceType != "BOX" || payload.Source.NativeID == "" || !payload.Force {
			return nil, fmt.Errorf("invalid migration stop")
		}
		err := drain.StopForMigration(ctx, job.ResourceId, payload.DrainStop)
		if errors.Is(err, checkpoint.ErrDrainChanged) {
			return map[string]bool{"drainSkipped": true}, err
		}
		return nil, err
	}

	err := e.backend.Stop(ctx, job.ResourceId, payload.Force)
	if err != nil {
		return nil, common.FormatRecoverableError(err)
	}

	return nil, nil
}

func (e *Executor) destroyBox(ctx context.Context, job *apiclient.Job) (any, error) {
	if restorer, ok := e.backend.(backend.CheckpointRestorer); ok {
		if err := restorer.RetireCheckpointTarget(ctx, job.ResourceId); err != nil {
			return nil, err
		}
	}
	err := e.backend.Destroy(ctx, job.ResourceId)
	if err != nil && !boxlite.IsNotFound(err) {
		common.ContainerOperationCount.WithLabelValues("destroy", string(common.PrometheusOperationStatusFailure)).Inc()
		return nil, common.FormatRecoverableError(err)
	}

	common.ContainerOperationCount.WithLabelValues("destroy", string(common.PrometheusOperationStatusSuccess)).Inc()

	return nil, nil
}

func (e *Executor) resizeBox(ctx context.Context, job *apiclient.Job) (any, error) {
	resizer, ok := e.backend.(backend.BoxResizer)
	if !ok {
		return nil, fmt.Errorf("unsupported: backend does not implement box resize")
	}

	var payload ResizeBoxPayload
	if job.Payload != nil && *job.Payload != "" {
		if err := e.parsePayload(job.Payload, &payload); err != nil {
			return nil, fmt.Errorf("invalid argument: failed to unmarshal resize payload: %w", err)
		}
	}

	res, err := resizer.Resize(ctx, job.ResourceId, boxlite.ResizeOptions{
		CPUs:       payload.CPUs,
		MemoryMiB:  payload.MemoryMiB,
		DiskSizeGB: payload.DiskSizeGB,
	})
	if err != nil {
		actual, queryErr := resizer.Resize(ctx, job.ResourceId, boxlite.ResizeOptions{})
		if queryErr != nil {
			if e.log != nil {
				e.log.WarnContext(ctx, "Failed to query actual resources after resize error",
					"boxId", job.ResourceId, "error", queryErr)
			}
			return nil, err
		}
		return resizeResultMetadata(actual), err
	}

	return resizeResultMetadata(res), nil
}

func resizeResultMetadata(res boxlite.BoxResources) map[string]any {
	metadata := map[string]any{
		"disk_size_gb": res.DiskSizeGB,
		"effective_at": time.Now().UTC().Format(time.RFC3339Nano),
	}
	if res.CPUs != nil {
		metadata["cpus"] = *res.CPUs
	}
	if res.MemoryMiB != nil {
		metadata["memory_mib"] = *res.MemoryMiB
	}
	return metadata
}

func (e *Executor) mountVolume(ctx context.Context, job *apiclient.Job) (any, error) {
	mounter, ok := e.backend.(backend.BoxVolumeMounter)
	if !ok {
		return nil, fmt.Errorf("unsupported: backend does not implement runtime mounts")
	}

	var vol dto.VolumeDTO
	if err := e.parsePayload(job.Payload, &vol); err != nil {
		return nil, fmt.Errorf("invalid argument: failed to unmarshal mount payload: %w", err)
	}

	info, err := mounter.MountVolume(ctx, job.ResourceId, vol)
	if err != nil {
		return nil, err
	}

	return map[string]any{
		"target":    info.Target,
		"read_only": info.ReadOnly,
		"state":     string(info.State),
	}, nil
}

func (e *Executor) unmountVolume(ctx context.Context, job *apiclient.Job) (any, error) {
	mounter, ok := e.backend.(backend.BoxVolumeMounter)
	if !ok {
		return nil, fmt.Errorf("unsupported: backend does not implement runtime mounts")
	}

	var payload UnmountVolumePayload
	if err := e.parsePayload(job.Payload, &payload); err != nil {
		return nil, fmt.Errorf("invalid argument: failed to unmarshal unmount payload: %w", err)
	}
	if payload.MountPath == "" {
		return nil, fmt.Errorf("invalid argument: mountPath is required")
	}

	if err := mounter.UnmountVolume(ctx, job.ResourceId, payload.MountPath); err != nil {
		return nil, err
	}
	return nil, nil
}

func createWithOutbound(payload createBoxJobPayload, id string) (dto.CreateBoxDTO, error) {
	createBoxDto := payload.CreateBoxDTO
	if policy := payload.Outbound; policy != nil {
		if createBoxDto.Id != id || createBoxDto.OutboundEnabled != nil || createBoxDto.OutboundAllowNet != nil || !policy.Complete() || policy.Validate() != nil {
			return createBoxDto, fmt.Errorf("invalid extended create policy")
		}
		enabled := policy.Mode == "enabled"
		createBoxDto.OutboundEnabled = &enabled
		createBoxDto.OutboundAllowNet = policy.AllowNet
		createBoxDto.OutboundDenyNet = policy.DenyNet
	}
	return createBoxDto, nil
}
