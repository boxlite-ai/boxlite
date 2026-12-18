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
		Backend:    nativeCheckpointRecovery{client: c, target: request.Target, migration: request.Archive.SourceNativeID != ""},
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
	name := "checkpoint-" + req.OperationID
	info, err := c.runtime.GetInfo(ctx, name)
	if err != nil && !boxlite.IsNotFound(err) {
		return err
	}
	var found string
	if err == nil {
		if info.Name != name {
			return fmt.Errorf("unexpected candidate identity for migration %s", req.OperationID)
		}
		found = info.ID
	}
	id, err := lease.MigrationRollbackID(req, found)
	if err != nil || id == "" {
		return err
	}
	id, err = validutil.SafePathElement(id)
	if err != nil {
		return err
	}
	if found == id {
		if err := c.removeMigrationDisk(ctx, lease, req.Target, id); err != nil && !boxlite.IsNotFound(err) {
			return err
		}
	}
	if err := c.reclaimMigrationCandidate(ctx, id); err != nil {
		return err
	}
	if err := c.removeMigrationReceipt(id); err != nil {
		return err
	}
	return lease.FinishMigrationRollback(req)
}

// Runtime deletion can commit before unlinking the disk. Recheck the exact
// native ID before reclaiming an orphan, never the logical Box or its name.
func (c *Client) reclaimMigrationCandidate(ctx context.Context, id string) error {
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
		return fmt.Errorf("migration candidate %s still exists in the runtime", id)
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
		return fmt.Errorf("cannot confirm removal of migration candidate %s", id)
	}
	return nil
}

func (c *Client) DiscardMigrationSource(ctx context.Context, target, nativeID string) error {
	lease, err := c.checkpointOperations().Lock(ctx, target)
	if err != nil {
		return err
	}
	defer lease.Close()
	id, err := validutil.SafePathElement(nativeID)
	if err != nil {
		return err
	}
	// GetInfo also accepts names. A later Box may have the old ID as its name.
	info, err := c.runtime.GetInfo(ctx, id)
	if err != nil && !boxlite.IsNotFound(err) {
		return err
	}
	if err == nil && info.ID == id {
		if err := c.removeMigrationDisk(ctx, lease, target, id); err != nil && !boxlite.IsNotFound(err) {
			return err
		}
	}

	// Runtime deletion drops the database row before reclaiming the directory.
	// A missing row alone cannot release the source Runner for retirement.
	_, err = os.Lstat(filepath.Join(c.homeDir, "boxes", id))
	if errors.Is(err, os.ErrNotExist) {
		return c.removeMigrationReceipt(id)
	}
	if err != nil {
		return fmt.Errorf("verify migration source %s: %w", id, err)
	}
	return fmt.Errorf("migration source directory for %s still exists", id)
}

func (c *Client) removeMigrationReceipt(id string) error {
	root, _ := c.agentRoot()
	if err := os.Remove(codexReceipt(root, id)); err != nil && !os.IsNotExist(err) {
		return fmt.Errorf("remove migration Codex receipt: %w", err)
	}
	return nil
}

func (c *Client) removeMigrationDisk(ctx context.Context, lease *checkpoint.TargetLease, target, nativeID string) error {
	mapped, err := c.nativeBoxID(target)
	if err != nil {
		return err
	}
	if mapped == nativeID {
		if err := lease.Invalidate(); err != nil {
			return err
		}
		if err := lease.ClearPublished(); err != nil {
			return err
		}
	}
	return (nativeCheckpointRecovery{client: c, target: target}).Remove(ctx, nativeID)
}

// This adapter is invoked with the logical target lease already held. Calling
// public Client lifecycle methods here would acquire that lease recursively.
type nativeCheckpointRecovery struct {
	client    *Client
	target    string
	migration bool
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
	prep := checkpointImport{client: n.client}
	path, err := prep.prepareArchive(archive, env)
	if err != nil {
		return "", err
	}
	bx, err := n.client.runtime.RunnerRestore(ctx, path, name, archive.RestoreKey)
	if err != nil {
		return "", err
	}
	defer bx.Close()
	if m := prep.agents; m.codex != "" {
		if err := recordCodexMount(m.root, bx.ID(), m.codex); err != nil {
			return "", fmt.Errorf("record migration Codex bind: %w", err)
		}
	}
	return bx.ID(), nil
}
