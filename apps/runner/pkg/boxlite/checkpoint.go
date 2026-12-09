// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package boxlite

import (
	"context"
	"fmt"
	"path/filepath"

	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/pkg/checkpoint"
	"github.com/boxlite-ai/runner/pkg/storage"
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
		Backend:    nativeCheckpointRecovery{client: c, target: request.Target},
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
	if err := lease.CancelMigration(req); err != nil {
		return err
	}
	return c.removeMigrationDisk(ctx, lease, req.Target, "checkpoint-"+req.OperationID)
}

func (c *Client) DiscardMigrationSource(ctx context.Context, target, nativeID string) error {
	lease, err := c.checkpointOperations().Lock(ctx, target)
	if err != nil {
		return err
	}
	defer lease.Close()
	return c.removeMigrationDisk(ctx, lease, target, nativeID)
}

// Resolve the operation's native name directly. Logical target lookup may
// already point to a newer disk by the time a cleanup job is redelivered.
func (c *Client) removeMigrationDisk(ctx context.Context, lease *checkpoint.TargetLease, target, identity string) error {
	info, err := c.runtime.GetInfo(ctx, identity)
	if boxlite.IsNotFound(err) {
		return nil
	}
	if err != nil {
		return err
	}
	mapped, err := c.nativeBoxID(target)
	if err != nil {
		return err
	}
	if mapped == info.ID {
		if err := lease.Invalidate(); err != nil {
			return err
		}
		if err := lease.ClearPublished(); err != nil {
			return err
		}
	}
	return (nativeCheckpointRecovery{client: c, target: target}).Remove(ctx, info.ID)
}

// This adapter is invoked with the logical target lease already held. Calling
// public Client lifecycle methods here would acquire that lease recursively.
type nativeCheckpointRecovery struct {
	client *Client
	target string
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
	if key != "" {
		bx, err := n.client.runtime.Get(ctx, info.ID)
		if err != nil {
			return nil, err
		}
		defer bx.Close()
		if info.Name != target || bx.ID() != info.ID || !bx.RunnerMatchesRestore(key) {
			return nil, fmt.Errorf("cannot verify checkpoint candidate %s for this restore", info.ID)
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

func (n nativeCheckpointRecovery) Remove(ctx context.Context, nativeID string) error {
	n.client.mu.Lock()
	if active := n.client.uploadCancels[n.target]; active != nil && (active.nativeID == "" || active.nativeID == nativeID) {
		n.client.cancelFileUploadsLocked(n.target)
	}
	n.client.mu.Unlock()
	if err := n.client.runtime.Remove(ctx, nativeID); err != nil {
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

func (n nativeCheckpointRecovery) Import(ctx context.Context, archive *checkpoint.DownloadedArchive, env map[string]string, name string) (string, error) {
	path, err := n.client.checkpointImportArchive(archive, env)
	if err != nil {
		return "", err
	}
	bx, err := n.client.runtime.RunnerRestore(ctx, path, name, archive.RestoreKey)
	if err != nil {
		return "", err
	}
	defer bx.Close()
	return bx.ID(), nil
}
