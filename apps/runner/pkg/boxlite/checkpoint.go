// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package boxlite

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"slices"

	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/pkg/api/dto"
	"github.com/boxlite-ai/runner/pkg/checkpoint"
	"github.com/boxlite-ai/runner/pkg/storage"
	"github.com/boxlite-ai/runner/pkg/validutil"
)

func (c *Client) checkpointOperations() checkpoint.Operations {
	return checkpoint.Operations{Root: filepath.Join(c.homeDir, "work", "checkpoint-operations")}
}

func (c *Client) lockCheckpointTarget(ctx context.Context, target string) (*checkpoint.TargetLease, error) {
	lease, err := c.checkpointOperations().Lock(ctx, target)
	if err != nil {
		return nil, err
	}
	if err := lease.CheckIdle(); err != nil {
		lease.Close()
		return nil, err
	}
	return lease, nil
}

func (c *Client) RestoreCheckpoint(ctx context.Context, request checkpoint.RestoreRequest, attemptID string, artifacts checkpoint.Artifacts, store storage.ArchiveStore) (checkpoint.RestoreResult, error) {
	restorer := checkpoint.Restorer{
		Operations: c.checkpointOperations(),
		Artifacts:  artifacts,
		Store:      store,
		Backend: nativeCheckpointRecovery{
			client: c, target: request.Target, migration: request.Archive.SourceNativeID != "",
			requiresAgents: request.Archive.RequiresAgents, restartPin: request.Archive.PinnedImage,
			bindings: request.Bindings, secrets: request.Secrets, restoreKey: request.RestoreKey(),
		},
	}
	return restorer.Restore(ctx, request, attemptID)
}

func (c *Client) RetireCheckpointTarget(ctx context.Context, target string) error {
	lease, err := c.checkpointOperations().Lock(ctx, target)
	if err != nil {
		return err
	}
	defer lease.Close()
	return lease.Retire()
}

func (c *Client) CancelMigration(ctx context.Context, req checkpoint.RestoreRequest) error {
	lease, err := c.checkpointOperations().Lock(ctx, req.Target)
	if err != nil {
		return err
	}
	defer lease.Close()
	id, err := lease.CancelMigration(req, func() (string, error) {
		candidate, err := c.unpublishedCheckpoint(ctx, lease)
		if err != nil || candidate == nil {
			return "", err
		}
		return candidate.ID, nil
	})
	if err != nil || id == "" {
		return err
	}
	if err := c.cleanupMigrationDisk(ctx, lease, req.Target, id, nil); err != nil {
		return err
	}
	return lease.FinishMigrationRollback(req)
}

// Runtime deletion can commit before unlinking the disk. Recheck the exact
// native ID before reclaiming an orphan, never the logical Box or its name.
func (c *Client) reclaimMigrationDirectory(ctx context.Context, id string) error {
	directory := filepath.Join(c.homeDir, "boxes", id)
	if _, err := os.Lstat(directory); errors.Is(err, os.ErrNotExist) {
		return nil
	} else if err != nil {
		return err
	}
	info, err := c.runtime.GetInfo(ctx, id)
	if err != nil && !boxlite.IsNotFound(err) {
		return err
	}
	if err == nil && info.ID == id {
		return fmt.Errorf("migration disk %s still exists in the runtime", id)
	}
	root, err := os.OpenRoot(filepath.Join(c.homeDir, "boxes"))
	if err != nil {
		return err
	}
	defer root.Close()
	if err := root.RemoveAll(id); err != nil {
		return err
	}
	if _, err := root.Lstat(id); !errors.Is(err, os.ErrNotExist) {
		return fmt.Errorf("cannot confirm removal of migration disk %s", id)
	}
	return nil
}

func (c *Client) DiscardMigrationSource(ctx context.Context, ref checkpoint.Reference, nativeID string) error {
	lease, err := c.checkpointOperations().Lock(ctx, ref.SourceBoxID)
	if err != nil {
		return err
	}
	defer lease.Close()
	return c.cleanupMigrationDisk(ctx, lease, ref.SourceBoxID, nativeID, &ref)
}

func (c *Client) cleanupMigrationDisk(ctx context.Context, lease *checkpoint.TargetLease, target, nativeID string, source *checkpoint.Reference) error {
	if _, err := validutil.SafePathElement(target); err != nil {
		return err
	}
	id, err := validutil.SafePathElement(nativeID)
	if err != nil {
		return err
	}
	mapped, err := c.nativeBoxID(target)
	if err != nil {
		return err
	}
	// GetInfo also accepts names. A later Box may have the old ID as its name.
	info, err := c.runtime.GetInfo(ctx, id)
	if err != nil && !boxlite.IsNotFound(err) {
		return err
	}
	ownsRecord := mapped == id
	if err == nil && info.ID == id {
		failedSource := source != nil && info.State == boxlite.StateFailed
		if info.PID != 0 || (info.State != boxlite.StateStopped && !failedSource) {
			return fmt.Errorf("migration disk %s is not stopped (got %s)", id, info.State)
		}
		ownsRecord = ownsRecord || (mapped == target && info.Name == target)
		ctx = context.WithoutCancel(ctx)
		backend := nativeCheckpointRecovery{client: c, target: target, source: source}
		if err := backend.Remove(ctx, id); err != nil && !boxlite.IsNotFound(err) {
			return fmt.Errorf("remove migration disk %s (%s): %w", id, info.State, err)
		}
	} else if mapped == target && !ownsRecord {
		// A retry may find that removal committed before reference cleanup.
		// Leave the record alone if a replacement owns the public name.
		_, err = c.runtime.GetInfo(ctx, target)
		if err != nil && !boxlite.IsNotFound(err) {
			return err
		}
		ownsRecord = boxlite.IsNotFound(err)
	}
	if err := c.reclaimMigrationDirectory(ctx, id); err != nil {
		return err
	}
	if ownsRecord {
		instances, err := c.readFilestoreInstancesFromRecord(target)
		if err != nil {
			return err
		}
		if err := c.removeBoxVolumeMountRecordLocked(ctx, target, instances); err != nil {
			return err
		}
	}
	if mapped == id {
		if err := lease.Invalidate(); err != nil {
			return err
		}
		return lease.ClearPublished()
	}
	return nil
}

// This adapter is invoked with the logical target lease already held. Calling
// public Client lifecycle methods here would acquire that lease recursively.
type nativeCheckpointRecovery struct {
	client         *Client
	target         string
	migration      bool
	requiresAgents bool
	restartPin     string
	bindings       *checkpoint.MigrationBindings
	secrets        []dto.SecretDTO
	restoreKey     string
	source         *checkpoint.Reference
}

func (n nativeCheckpointRecovery) Lookup(ctx context.Context, target, key string) (*checkpoint.NativeBox, error) {
	lookup := n.client.nativeBoxInfo
	if key != "" {
		lookup = n.client.runtime.GetInfo
	}
	info, err := lookup(ctx, target)
	if boxlite.IsNotFound(err) {
		return nil, nil
	}
	if err != nil {
		return nil, err
	}
	if key != "" || (n.migration && target == n.target) {
		bx, err := n.client.runtime.Get(ctx, info.ID)
		if err != nil {
			return nil, err
		}
		defer bx.Close()
		if key == "" {
			key = n.restoreKey
		}
		if info.Name != target || bx.ID() != info.ID || !bx.RunnerMatchesRestore(key) {
			return nil, fmt.Errorf("cannot verify checkpoint candidate %s for this restore", info.ID)
		}
		if n.migration {
			if err := n.verifyMigrationCandidate(ctx, bx, target == n.target); err != nil {
				return nil, err
			}
		}
	}
	return &checkpoint.NativeBox{ID: info.ID, State: string(info.State), PID: info.PID}, nil
}

func (c *Client) unpublishedCheckpoint(ctx context.Context, lease *checkpoint.TargetLease) (*checkpoint.NativeBox, error) {
	req, err := lease.UnpublishedCandidate()
	if err != nil || req == nil {
		return nil, err
	}
	backend := nativeCheckpointRecovery{client: c, target: req.Target}
	return backend.Lookup(ctx, req.CandidateName(), req.RestoreKey())
}

// A source can have an older layout. An interrupted import must already
// point at the destination directory before replay can publish it.
func (n nativeCheckpointRecovery) verifyMigrationCandidate(ctx context.Context, bx *boxlite.Box, published bool) error {
	return n.verifyMigrationDisk(ctx, bx, published, true)
}

func (n nativeCheckpointRecovery) verifyMigrationDisk(ctx context.Context, bx *boxlite.Box, published, requireDefaults bool) error {
	fields, err := bx.RunnerMigrationSource(ctx)
	if err != nil {
		return err
	}
	binds, err := n.client.checkMigrationBindings(fields, n.bindings, targetDisk)
	if err != nil {
		return err
	}
	if (len(binds) > 0) != n.requiresAgents {
		return fmt.Errorf("migration candidate mounts differ from the archive")
	}
	if n.requiresAgents {
		plan, err := n.client.prepareMigrationAgents()
		if err != nil {
			return err
		}
		if len(binds) != 1 || binds[0].Host != plan.source {
			return fmt.Errorf("migration candidate does not use the destination Agent directory")
		}
	}
	// Import and replay always require the pinned defaults. A disk imported
	// without external bindings can start with a cold local image cache.
	if raw := fields["cachedRestartPin"]; requireDefaults || raw != nil {
		var pin string
		if json.Unmarshal(raw, &pin) != nil || pin == "" || pin != n.restartPin {
			return fmt.Errorf("migration candidate lacks the pinned restart configuration")
		}
	}
	if n.bindings != nil && len(n.bindings.Volumes) != 0 {
		volumes := slices.Clone(n.bindings.Volumes)
		if err := n.client.preflightRecoveryVolumes(ctx, volumes); err != nil {
			return err
		}
		// Publish references only after the journal binds this disk to the
		// logical Box. A cancelled candidate has no Box record to release.
		if !published {
			return nil
		}
		mounts, err := n.client.getVolumeMounts(ctx, n.target, volumes)
		if err != nil {
			return err
		}
		return n.client.recordBoxVolumeMounts(ctx, n.target, mounts)
	}
	return nil
}

func (n nativeCheckpointRecovery) Remove(ctx context.Context, nativeID string) error {
	n.client.mu.Lock()
	if active := n.client.uploadCancels[n.target]; active != nil && (active.nativeID == "" || active.nativeID == nativeID) {
		n.client.cancelFileUploadsLocked(n.target)
	}
	n.client.mu.Unlock()
	if err := n.removeDisk(ctx, nativeID); err != nil {
		return err
	}
	n.client.mu.Lock()
	if cached := n.client.boxes[n.target]; cached != nil && cached.ID() == nativeID {
		delete(n.client.boxes, n.target)
	}
	delete(n.client.pendingImageReports, n.target)
	n.client.mu.Unlock()
	return nil
}

func (n nativeCheckpointRecovery) removeDisk(ctx context.Context, nativeID string) error {
	if n.source == nil {
		return n.client.runtime.Remove(ctx, nativeID)
	}
	bx, err := n.client.runtime.Get(ctx, nativeID)
	if err != nil {
		return err
	}
	defer bx.Close()
	if bx.ID() != nativeID {
		return fmt.Errorf("migration source %s was replaced", nativeID)
	}
	return bx.RunnerRemoveMigration(ctx, n.source.MigrationKey())
}

func (n nativeCheckpointRecovery) Import(ctx context.Context, archive *checkpoint.DownloadedArchive, env map[string]string, name string) (string, error) {
	path, err := n.client.checkpointImportArchive(archive, env)
	if err != nil {
		return "", err
	}
	var bx *boxlite.Box
	if n.migration {
		options, prepareErr := n.migrationOptions(ctx, archive.Artifact)
		if prepareErr != nil {
			return "", prepareErr
		}
		bx, err = n.client.runtime.RunnerMigrate(ctx, path, name, archive.RestoreKey, archive.Artifact.PinnedImage, options...)
	} else {
		bx, err = n.client.runtime.RunnerRestore(ctx, path, name, archive.RestoreKey)
	}
	if err != nil {
		return "", err
	}
	defer bx.Close()
	return bx.ID(), nil
}
