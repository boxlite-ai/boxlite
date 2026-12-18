// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package boxlite

import (
	"context"
	"crypto/sha256"
	"encoding/json"
	"fmt"

	sdk "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/pkg/checkpoint"
	"github.com/boxlite-ai/runner/pkg/storage"
)

type ProtectedCheckpointSource struct {
	BoxID     string `json:"boxId"`
	NativeID  string `json:"nativeId"`
	RunnerID  string `json:"runnerId"`
	AttemptID string `json:"attemptId"`
	Epoch     string `json:"epoch"`
}

// ExportProtectedCheckpoint accepts only the stopped disk of the boot retired
// by this Runner. Keep its lease until the archive has been materialized.
func (c *Client) ExportProtectedCheckpoint(ctx context.Context, source ProtectedCheckpointSource, destDir string, authorize func(context.Context) error) (checkpoint.CaptureResult, error) {
	return c.exportProtectedDisk(ctx, source, destDir, authorize, false)
}

func (c *Client) ExportProtectedMigration(ctx context.Context, source ProtectedCheckpointSource, destDir string, authorize func(context.Context) error) (checkpoint.CaptureResult, error) {
	return c.exportProtectedDisk(ctx, source, destDir, authorize, true)
}

func (c *Client) exportProtectedDisk(ctx context.Context, source ProtectedCheckpointSource, destDir string, authorize func(context.Context) error, migration bool) (checkpoint.CaptureResult, error) {
	var empty checkpoint.CaptureResult
	if authorize == nil || source.BoxID == "" || source.NativeID == "" || source.RunnerID == "" || source.AttemptID == "" || source.Epoch == "" {
		return empty, errProtectedBox
	}
	lease, err := c.checkpointOperations().Lock(ctx, source.BoxID)
	if err != nil {
		return empty, err
	}
	defer lease.Close()
	if err := lease.CheckIdle(); err != nil {
		return empty, err
	}
	owner, err := lease.ProtectedAllocation()
	if err != nil {
		return empty, err
	}
	if owner == nil || owner.Direct || owner.NativeID != source.NativeID {
		return empty, errProtectedBox
	}
	// A second drain can precede the first boot. Only an unstarted migration
	// import has disk provenance without a local retirement receipt.
	if migration && owner.UnstartedMigration() && owner.AttemptID == source.AttemptID {
		info, err := c.runtime.GetInfo(ctx, source.NativeID)
		if err != nil {
			return empty, err
		}
		if err := c.checkConfiguredAllocation(ctx, info, *owner, false); err != nil {
			return empty, err
		}
		if err := authorize(ctx); err != nil {
			return empty, err
		}
		// Ordinary lookups must continue to reject a never-started allocation.
		// Keep the verified lease and use only the native identity checked above.
		box, err := c.runtime.Get(ctx, source.NativeID)
		if err != nil {
			return empty, err
		}
		defer box.Close()
		if box.ID() != source.NativeID {
			return empty, errProtectedBox
		}
		pinned, err := checkpointImage(info)
		if err != nil {
			return empty, err
		}
		path, err := box.ExportWithOptions(context.WithoutCancel(ctx), destDir, sdk.ExportOptions{})
		return checkpoint.CaptureResult{ArchivePath: path, PinnedImage: pinned}, err
	}
	if !owner.Booted || owner.BootAttempt != source.AttemptID {
		return empty, errProtectedBox
	}
	proof, err := lease.ProtectedRetirement(source.AttemptID)
	if err != nil {
		return empty, err
	}
	if !source.matchesRetirement(proof) {
		return empty, errProtectedBox
	}
	info, err := c.runtime.GetInfo(ctx, source.NativeID)
	if err != nil {
		return empty, err
	}
	marker, err := c.nativeRunnerAllocation(ctx, source.NativeID)
	if err != nil {
		return empty, err
	}
	if info.ID != source.NativeID || info.Name != owner.NativeName() || info.PID != 0 || info.State != sdk.StateStopped || marker != owner.NativeMarker() {
		return empty, errProtectedBox
	}
	if err := authorize(ctx); err != nil {
		return empty, err
	}
	return c.captureCheckpoint(context.WithoutCancel(ctx), source.BoxID, destDir, info, sdk.StateStopped, sdk.ExportOptions{})
}

func (source ProtectedCheckpointSource) matchesRetirement(proof *checkpoint.ProtectedRetirement) bool {
	if proof == nil || !proof.Complete || proof.NativeID != source.NativeID {
		return false
	}
	var evidence protectedEvidence
	var key struct {
		RunnerID  string `json:"runner_id"`
		AttemptID string `json:"attempt_id"`
	}
	return json.Unmarshal(proof.Receipt, &evidence) == nil && evidence.Outcome == "retired" &&
		!evidence.AllocationClosed && !evidence.NoSpawn && evidence.NativeID == source.NativeID &&
		evidence.Epoch != nil && *evidence.Epoch == source.Epoch &&
		json.Unmarshal(evidence.Key, &key) == nil && key.RunnerID == source.RunnerID && key.AttemptID == source.AttemptID
}

func (c *Client) ImportProtectedCheckpoint(ctx context.Context, request checkpoint.RestoreRequest, prep ProtectedPreparation, artifacts checkpoint.Artifacts, store storage.ArchiveStore) (string, error) {
	if err := request.ValidateProtectedCreate(); err != nil {
		return "", err
	}
	return c.importProtectedDisk(ctx, request, prep, artifacts, store)
}

func (c *Client) ImportProtectedMigration(ctx context.Context, request checkpoint.RestoreRequest, prep ProtectedPreparation, artifacts checkpoint.Artifacts, store storage.ArchiveStore) (string, error) {
	if err := request.ValidateProtectedMigration(); err != nil || request.OperationID != prep.AttemptID {
		return "", errProtectedBox
	}
	return c.importProtectedDisk(ctx, request, prep, artifacts, store)
}

func (c *Client) importProtectedDisk(ctx context.Context, request checkpoint.RestoreRequest, prep ProtectedPreparation, artifacts checkpoint.Artifacts, store storage.ArchiveStore) (string, error) {
	return c.withProtectedPreparation(ctx, prep, func(ctx context.Context) (string, error) {
		lease, err := c.checkpointOperations().Lock(ctx, request.Target)
		if err != nil {
			return "", err
		}
		defer lease.Close()
		if err := lease.CheckIdle(); err != nil {
			return "", err
		}
		// Bind retries to both the authorization and the immutable restore request.
		payload, err := json.Marshal(request)
		if err != nil {
			return "", err
		}
		prep.Fingerprint = fmt.Sprintf("disk:%x:%s", sha256.Sum256(payload), prep.Fingerprint)
		if request.Mode == "migrate" {
			prep.Fingerprint = "migration:" + prep.Fingerprint
		}
		owner, existing, err := c.reserveProtectedAllocation(ctx, lease, request.Target, prep)
		if err != nil {
			return "", err
		}
		if existing {
			return owner.NativeID, nil
		}
		if err := lease.Invalidate(); err != nil {
			return "", err
		}
		archive, err := artifacts.Download(ctx, request.Archive, prep.AttemptID, store)
		if err != nil {
			return "", err
		}
		defer archive.Close()
		path, err := checkpointImportArchive(archive, request.PlatformEnv)
		if err != nil {
			return "", err
		}
		if err := prep.Authorize(ctx); err != nil {
			return "", err
		}
		if err := ctx.Err(); err != nil {
			return "", err
		}
		// The target lease must outlive native commit even if the caller disconnects.
		ctx = context.WithoutCancel(ctx)
		box, err := c.runtime.ImportRunnerCheckpoint(ctx, path, owner.NativeName(), prep.AttemptID, request.Archive.PinnedImage)
		if err != nil {
			return "", err
		}
		defer box.Close()
		owner.NativeID = box.ID()
		info, err := c.runtime.GetInfo(ctx, owner.NativeID)
		if err != nil {
			return "", err
		}
		if err := c.checkConfiguredAllocation(ctx, info, *owner, false); err != nil {
			return "", err
		}
		if err := lease.SaveProtectedAllocation(*owner); err != nil {
			return "", err
		}
		return owner.NativeID, nil
	})
}
