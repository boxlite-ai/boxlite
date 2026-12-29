// Copyright 2025 BoxLite AI (originally Daytona Platforms Inc.
// Modified by BoxLite AI, 2025-2026
// SPDX-License-Identifier: AGPL-3.0

package backend

import (
	"context"
	sdk "github.com/boxlite-ai/boxlite/sdks/go"

	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/pkg/api/dto"
	blclient "github.com/boxlite-ai/runner/pkg/boxlite"
	"github.com/boxlite-ai/runner/pkg/checkpoint"
	"github.com/boxlite-ai/runner/pkg/models"
	"github.com/boxlite-ai/runner/pkg/storage"
)

// BoxliteAdapter wraps the BoxLite Client to implement BoxBackend.
type BoxliteAdapter struct {
	client *blclient.Client
}

func (a *BoxliteAdapter) SavedBoxInfo(ctx context.Context, id string) (*sdk.BoxInfo, error) {
	return a.client.SavedBoxInfo(ctx, id)
}

func NewBoxliteAdapter(c *blclient.Client) *BoxliteAdapter {
	return &BoxliteAdapter{client: c}
}

// BoxliteClient returns the underlying client for operations not covered by the interface.
func (a *BoxliteAdapter) BoxliteClient() *blclient.Client {
	return a.client
}

func (a *BoxliteAdapter) Create(ctx context.Context, boxDto dto.CreateBoxDTO) (string, string, error) {
	return a.client.Create(ctx, boxDto)
}

// PendingImageReport exposes what the box's create resolved its image to,
// while the report is still owed. The CREATE_BOX completion callback reads it
// so the control plane can pin the build even when the box dies before the
// BoxSync tick delivers it; the tick remains the delivery path it always was.
func (a *BoxliteAdapter) PendingImageReport(boxId string) (blclient.PulledImage, bool) {
	return a.client.PendingImageReport(boxId)
}

func (a *BoxliteAdapter) Start(ctx context.Context, boxId string, opts dto.StartBoxOptions) (string, error) {
	return a.client.Start(ctx, boxId, opts)
}

func (a *BoxliteAdapter) Stop(ctx context.Context, boxId string, force bool) error {
	return a.client.Stop(ctx, boxId, force)
}

func (a *BoxliteAdapter) StopForMigration(ctx context.Context, id string, preflight checkpoint.DrainStop) error {
	return a.client.StopForMigration(ctx, id, preflight)
}

func (a *BoxliteAdapter) Destroy(ctx context.Context, boxId string) error {
	return a.client.Destroy(ctx, boxId)
}

func (a *BoxliteAdapter) RecoverBox(ctx context.Context, boxId string, recoverDto dto.RecoverBoxDTO) error {
	return a.client.RecoverBox(ctx, boxId, recoverDto)
}

func (a *BoxliteAdapter) UpdateNetworkSettings(ctx context.Context, boxId string, settings dto.UpdateNetworkSettingsDTO) error {
	return a.client.UpdateNetworkSettings(ctx, boxId, settings)
}

func (a *BoxliteAdapter) GetBoxInfo(ctx context.Context, boxId string) (models.BoxInfo, error) {
	return a.client.GetBoxInfo(ctx, boxId)
}

func (a *BoxliteAdapter) BoxExists(ctx context.Context, boxId string) (bool, error) {
	return a.client.BoxExists(ctx, boxId)
}

func (a *BoxliteAdapter) Ping(ctx context.Context) error {
	return a.client.Ping(ctx)
}

func (a *BoxliteAdapter) ExportCheckpoint(ctx context.Context, boxId, destDir, kind string) (checkpoint.CaptureResult, error) {
	return a.client.ExportCheckpoint(ctx, boxId, destDir, kind)
}

func (a *BoxliteAdapter) RestoreCheckpoint(ctx context.Context, request checkpoint.RestoreRequest, attemptID string, artifacts checkpoint.Artifacts, store storage.ArchiveStore) (checkpoint.RestoreResult, error) {
	return a.client.RestoreCheckpoint(ctx, request, attemptID, artifacts, store)
}

func (a *BoxliteAdapter) RetireCheckpointTarget(ctx context.Context, target string) error {
	return a.client.RetireCheckpointTarget(ctx, target)
}

func (a *BoxliteAdapter) MigrationSource(ctx context.Context, id string, bindings *checkpoint.MigrationBindings) (checkpoint.MigrationSource, error) {
	return a.client.MigrationSource(ctx, id, bindings)
}

func (a *BoxliteAdapter) ExportMigration(ctx context.Context, ref checkpoint.Reference, dir string, bindings *checkpoint.MigrationBindings) (checkpoint.CaptureResult, error) {
	return a.client.ExportMigration(ctx, ref, dir, bindings)
}

func (a *BoxliteAdapter) CheckMigrationSource(ctx context.Context, archive checkpoint.Artifact) error {
	return a.client.CheckMigrationSource(ctx, archive)
}

func (a *BoxliteAdapter) CheckMigrationTarget(ctx context.Context, agents bool, pin string, bindings *checkpoint.MigrationBindings) error {
	return a.client.CheckMigrationTarget(ctx, agents, pin, bindings)
}

func (a *BoxliteAdapter) CancelMigration(ctx context.Context, req checkpoint.RestoreRequest) error {
	return a.client.CancelMigration(ctx, req)
}

func (a *BoxliteAdapter) ReleaseMigrationSource(ctx context.Context, ref checkpoint.Reference) error {
	return a.client.ReleaseMigrationSource(ctx, ref)
}

func (a *BoxliteAdapter) DiscardMigrationSource(ctx context.Context, ref checkpoint.Reference, nativeID string) error {
	return a.client.DiscardMigrationSource(ctx, ref, nativeID)
}

func (a *BoxliteAdapter) Resize(ctx context.Context, boxId string, opts boxlite.ResizeOptions) (boxlite.BoxResources, error) {
	return a.client.Resize(ctx, boxId, opts)
}

func (a *BoxliteAdapter) MountVolume(ctx context.Context, boxId string, vol dto.VolumeDTO) (boxlite.MountInfo, error) {
	return a.client.MountVolume(ctx, boxId, vol)
}

func (a *BoxliteAdapter) UnmountVolume(ctx context.Context, boxId string, mountPath string) error {
	return a.client.UnmountVolume(ctx, boxId, mountPath)
}
