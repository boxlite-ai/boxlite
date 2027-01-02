// Copyright 2025 BoxLite AI (originally Daytona Platforms Inc.
// Modified by BoxLite AI, 2025-2026
// SPDX-License-Identifier: AGPL-3.0

// Package backend defines the BoxBackend interface abstracting
// Docker and BoxLite runtime operations for the executor.
package backend

import (
	"context"

	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/pkg/api/dto"
	blclient "github.com/boxlite-ai/runner/pkg/boxlite"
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
	Start(ctx context.Context, boxId string, opts dto.StartBoxOptions) (string, error)
	Stop(ctx context.Context, boxId string, force bool) error
	Destroy(ctx context.Context, boxId string) error
	RecoverBox(ctx context.Context, boxId string, recoverDto dto.RecoverBoxDTO) error
	UpdateNetworkSettings(ctx context.Context, boxId string, settings dto.UpdateNetworkSettingsDTO) error
	GetBoxInfo(ctx context.Context, boxId string) (models.BoxInfo, error)

	// Health
	Ping(ctx context.Context) error
}

// CheckpointExporter captures a disk archive and the source's original OCI
// build without extending the existing migration export contract.
type CheckpointExporter interface {
	ExportCheckpoint(ctx context.Context, boxId, destDir, kind string) (checkpoint.CaptureResult, error)
}

// ImageDigestReporter exposes the image digest a box's create resolved to,
// while that report is still owed to the control plane. The CREATE_BOX
// completion callback reads it so a box that dies before the BoxSync tick can
// still pin its build for this runner. Optional capability on top of
// BoxBackend; the adapter for the boxlite runtime implements it.
type ImageDigestReporter interface {
	PendingImageReport(boxId string) (blclient.PulledImage, bool)
}

type CheckpointRestorer interface {
	RestoreCheckpoint(context.Context, checkpoint.RestoreRequest, string, checkpoint.Artifacts, storage.ArchiveStore) (checkpoint.RestoreResult, error)
	RetireCheckpointTarget(context.Context, string) error
}

type MigrationCleaner interface {
	CancelMigration(context.Context, checkpoint.RestoreRequest) error
	ReleaseMigrationSource(context.Context, checkpoint.Reference) error
	DiscardMigrationSource(context.Context, checkpoint.Reference, string) error
}

type BoxResizer interface {
	Resize(ctx context.Context, boxId string, opts boxlite.ResizeOptions) (boxlite.BoxResources, error)
}

type BoxVolumeMounter interface {
	MountVolume(ctx context.Context, boxId string, vol dto.VolumeDTO) (boxlite.MountInfo, error)
	UnmountVolume(ctx context.Context, boxId string, mountPath string) error
}
