// Copyright 2025 BoxLite AI (originally Daytona Platforms Inc.
// Modified by BoxLite AI, 2025-2026
// SPDX-License-Identifier: AGPL-3.0

// Package backend defines the BoxBackend interface abstracting
// Docker and BoxLite runtime operations for the executor.
package backend

import (
	"context"

	"github.com/boxlite-ai/runner/pkg/api/dto"
	"github.com/boxlite-ai/runner/pkg/checkpoint"
	"github.com/boxlite-ai/runner/pkg/models"
	"github.com/boxlite-ai/runner/pkg/storage"
)

// BoxBackend abstracts box lifecycle operations.
// Implemented by DockerAdapter and BoxliteAdapter.
type BoxBackend interface {
	// Box lifecycle — returns (containerId, daemonVersion, error)
	Create(ctx context.Context, boxDto dto.CreateBoxDTO) (string, string, error)
	// Start returns daemonVersion
	Start(ctx context.Context, boxId string, authToken *string, metadata map[string]string) (string, error)
	Stop(ctx context.Context, boxId string, force bool) error
	Destroy(ctx context.Context, boxId string) error
	RecoverBox(ctx context.Context, boxId string, recoverDto dto.RecoverBoxDTO) error
	UpdateNetworkSettings(ctx context.Context, boxId string, settings dto.UpdateNetworkSettingsDTO) error
	GetBoxInfo(ctx context.Context, boxId string) (models.BoxInfo, error)

	// Migration — move a box between runners through a portable archive.
	// ExportBox returns the archive path the runtime wrote inside destDir.
	ExportBox(ctx context.Context, boxId, destDir string) (string, error)
	ImportBox(ctx context.Context, boxId, archivePath string) error

	// Health
	Ping(ctx context.Context) error
}

// CheckpointExporter captures a disk archive and the source's original OCI
// build without extending the existing migration export contract.
type CheckpointExporter interface {
	ExportCheckpoint(ctx context.Context, boxId, destDir, kind string) (checkpoint.CaptureResult, error)
}

type CheckpointRestorer interface {
	RestoreCheckpoint(context.Context, checkpoint.RestoreRequest, string, checkpoint.Artifacts, storage.ArchiveStore) (checkpoint.RestoreResult, error)
	RetireCheckpointTarget(context.Context, string) error
}

// RuntimeLogsStarter starts a box with a control-plane runtime logs policy and epoch.
type RuntimeLogsStarter interface {
	StartWithRuntimeLogs(ctx context.Context, boxId string, authToken *string, metadata map[string]string, policy *dto.RuntimeLogsPolicyDTO) (string, error)
}
