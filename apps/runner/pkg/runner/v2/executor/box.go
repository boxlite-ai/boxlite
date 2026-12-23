/*
 * Copyright 2025 BoxLite AI (originally Daytona Platforms Inc.
 * SPDX-License-Identifier: AGPL-3.0
 */

package executor

import (
	"context"
	"errors"
	"fmt"
	boxlite "github.com/boxlite-ai/boxlite/sdks/go"

	apiclient "github.com/boxlite-ai/boxlite/libs/api-client-go"
	"github.com/boxlite-ai/runner/pkg/api/dto"
	"github.com/boxlite-ai/runner/pkg/backend"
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
	createBoxDto := payload.CreateBoxDTO
	if payload.SecretCredential != nil {
		if err := e.resolveCreateSecrets(prepareCtx, &createBoxDto, payload.SecretCredential.Token); err != nil {
			prepareSpan.RecordError(err)
			prepareSpan.SetStatus(codes.Error, "failed to resolve create secrets")
			prepareSpan.End()
			return nil, err
		}
	}
	prepareSpan.End()

	_, daemonVersion, err := e.backend.Create(ctx, createBoxDto)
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
	var payload StartBoxPayload
	err := e.parsePayload(job.Payload, &payload)
	if err != nil {
		return nil, fmt.Errorf("failed to unmarshal payload: %w", err)
	}

	daemonVersion, err := e.backend.Start(ctx, job.ResourceId, payload.AuthToken, payload.Metadata)
	if err != nil {
		return nil, common.FormatRecoverableError(err)
	}

	return dto.StartBoxResponse{
		DaemonVersion: daemonVersion,
	}, nil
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
