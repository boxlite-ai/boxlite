// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package boxlite

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"slices"
	"strings"

	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/pkg/checkpoint"
)

func checkpointImage(info *boxlite.BoxInfo) (string, error) {
	digest := ""
	if info.ResolvedImage != nil {
		digest = info.ResolvedImage.ManifestDigest
	}
	return checkpoint.PinImage(info.Image, digest)
}

// Preflight and capture inspect the same native fields. In particular a cache
// hit cannot override a recorded build or repair a malformed digest.
func (c *Client) inspectMigration(ctx context.Context, info *boxlite.BoxInfo, bx *boxlite.Box, bindings *checkpoint.MigrationBindings) (checkpoint.MigrationSource, error) {
	var source checkpoint.MigrationSource
	if bx.ID() != info.ID {
		return source, fmt.Errorf("migration source was replaced")
	}
	fields, err := bx.RunnerMigrationSource(ctx)
	if err != nil {
		return source, err
	}
	pin, err := checkpointImage(info)
	var cached string
	if raw := fields["cachedRestartPin"]; raw != nil {
		if json.Unmarshal(raw, &cached) != nil || cached == "" {
			return source, checkpoint.ErrImageDigest
		}
		if err != nil && info.ResolvedImage == nil && !strings.Contains(info.Image, "@") {
			pin, err = checkpoint.PinImage(cached, "")
		}
		if cached != pin {
			return source, checkpoint.ErrImageDigest
		}
	}
	if err != nil {
		return source, err
	}
	source.RequiresImage = cached == ""
	agents, err := c.checkMigrationBindings(fields, bindings, sourceDisk)
	if err != nil {
		return source, err
	}
	source.PinnedImage, source.NativeID, source.AgentMounts = pin, info.ID, "none"
	if len(agents) != 0 {
		source.AgentMounts = "required"
	}
	return source, nil
}

func (c *Client) MigrationSource(ctx context.Context, id string, bindings *checkpoint.MigrationBindings) (checkpoint.MigrationSource, error) {
	var source checkpoint.MigrationSource
	info, err := c.nativeBoxInfo(ctx, id)
	if err != nil {
		return source, err
	}
	if info.State != boxlite.StateRunning {
		return source, fmt.Errorf("migration source is not running")
	}
	bx, err := c.runtime.Get(ctx, info.ID)
	if err != nil {
		return source, err
	}
	defer bx.Close()
	source, err = c.inspectMigration(ctx, info, bx, bindings)
	if errors.Is(err, checkpoint.ErrMigrationMounts) {
		return checkpoint.MigrationSource{AgentMounts: "unsupported"}, nil
	}
	if errors.Is(err, checkpoint.ErrImageDigest) {
		return checkpoint.MigrationSource{}, nil
	}
	return source, err
}

func (c *Client) ExportMigration(ctx context.Context, ref checkpoint.Reference, dir string, bindings *checkpoint.MigrationBindings) (checkpoint.CaptureResult, error) {
	id := ref.SourceBoxID
	lease, err := c.lockCheckpointTarget(ctx, id)
	if err != nil {
		return checkpoint.CaptureResult{}, err
	}
	defer lease.Close()
	ctx = context.WithoutCancel(ctx)
	info, err := c.nativeBoxInfo(ctx, id)
	if err != nil {
		return checkpoint.CaptureResult{}, err
	}
	if info.State != boxlite.StateStopped && info.State != boxlite.StateFailed {
		return checkpoint.CaptureResult{}, fmt.Errorf("migration source must be stopped (got %s)", info.State)
	}
	bx, err := c.runtime.Get(ctx, info.ID)
	if err != nil {
		return checkpoint.CaptureResult{}, fmt.Errorf("open migration source %s: %w", info.State, err)
	}
	defer bx.Close()
	source, err := c.inspectMigration(ctx, info, bx, bindings)
	if err != nil {
		return checkpoint.CaptureResult{}, fmt.Errorf("migration source %s: %w", info.State, err)
	}
	path, err := bx.RunnerExport(ctx, dir, ref.MigrationKey())
	if err != nil {
		return checkpoint.CaptureResult{}, fmt.Errorf("migration source %s: %w", info.State, err)
	}
	current, err := c.nativeBoxInfo(ctx, id)
	if err != nil {
		return checkpoint.CaptureResult{}, fmt.Errorf("recheck migration source %s: %w", info.State, err)
	}
	if current.ID != info.ID || current.State != info.State {
		return checkpoint.CaptureResult{}, fmt.Errorf("migration source changed during capture (got %s)", current.State)
	}
	return checkpoint.CaptureResult{ArchivePath: path, SourceNativeID: info.ID, PinnedImage: source.PinnedImage,
		RequiresImage: source.RequiresImage, RequiresAgents: source.AgentMounts == "required"}, nil
}

// The source restriction cannot be released until the archive has been
// retired. Upload checks retirement under the same lock that records it.
func (c *Client) CheckMigrationSource(ctx context.Context, archive checkpoint.Artifact) error {
	bx, err := c.publishedBox(ctx, archive.SourceBoxID)
	if err != nil {
		return err
	}
	defer bx.Close()
	if bx.ID() != archive.SourceNativeID {
		return fmt.Errorf("migration source was replaced")
	}
	return bx.RunnerCheckMigration(ctx, archive.MigrationKey())
}

// A failed export may leave a protected source before it writes a receipt.
// The native operation key prevents a late rollback releasing another export.
func (c *Client) ReleaseMigrationSource(ctx context.Context, ref checkpoint.Reference) error {
	lease, err := c.checkpointOperations().Lock(ctx, ref.SourceBoxID)
	if err != nil {
		return err
	}
	defer lease.Close()
	bx, err := c.publishedBox(ctx, ref.SourceBoxID)
	if boxlite.IsNotFound(err) {
		return nil
	}
	if err != nil {
		return err
	}
	defer bx.Close()
	return bx.RunnerReleaseMigration(context.WithoutCancel(ctx), ref.MigrationKey())
}

func (c *Client) ExportCheckpoint(ctx context.Context, boxId, destDir, kind string) (checkpoint.CaptureResult, error) {
	requiredState, options := boxlite.StateStopped, boxlite.ExportOptions{}
	switch kind {
	case "", checkpoint.KindDisk:
	case checkpoint.KindFull:
		requiredState, options.IncludeMemory = boxlite.StateRunning, true
	default:
		return checkpoint.CaptureResult{}, fmt.Errorf("invalid checkpoint kind %q", kind)
	}
	operation, err := c.lockCheckpointTarget(ctx, boxId)
	if err != nil {
		return checkpoint.CaptureResult{}, err
	}
	defer operation.Close()
	ctx = context.WithoutCancel(ctx)
	info, err := c.nativeBoxInfo(ctx, boxId)
	if err != nil {
		return checkpoint.CaptureResult{}, err
	}
	if info.State != requiredState {
		return checkpoint.CaptureResult{}, fmt.Errorf("checkpoint source must be %s (got %s)", requiredState, info.State)
	}
	if kind == checkpoint.KindFull {
		bx, err := c.getOrFetchBox(ctx, boxId)
		if err != nil {
			return checkpoint.CaptureResult{}, err
		}
		if _, err = bx.RunnerProxy(ctx, []byte("{\"operation\":\"check_full\"}")); err != nil {
			return checkpoint.CaptureResult{}, err
		}
	}
	pinned, err := checkpointImage(info)
	if err != nil {
		return checkpoint.CaptureResult{}, err
	}
	archive, err := c.exportBoxWithOptions(ctx, boxId, destDir, options)
	if err != nil {
		return checkpoint.CaptureResult{}, err
	}
	result := checkpoint.CaptureResult{ArchivePath: archive, PinnedImage: pinned, SourceNativeID: info.ID}
	if options.IncludeMemory {
		result.MemorySizeBytes, err = readExportedCheckpointMemorySizeBytes(destDir, archive)
		if err != nil {
			return checkpoint.CaptureResult{}, err
		}
	}
	return result, nil
}

// ExportBox packs a box into a portable .boxlite archive inside destDir and
// returns the archive path the runtime chose. The caller owns the file — the
// runtime never deletes it.
func (c *Client) ExportBox(ctx context.Context, boxId, destDir string) (string, error) {
	operation, err := c.lockCheckpointTarget(ctx, boxId)
	if err != nil {
		return "", err
	}
	defer operation.Close()
	return c.exportBoxWithOptions(context.WithoutCancel(ctx), boxId, destDir, boxlite.ExportOptions{})
}

func (c *Client) exportBoxWithOptions(ctx context.Context, boxId, destDir string, options boxlite.ExportOptions) (string, error) {
	if err := os.MkdirAll(destDir, 0755); err != nil {
		return "", fmt.Errorf("failed to create export directory %s: %w", destDir, err)
	}

	bx, err := c.getOrFetchBox(ctx, boxId)
	if err != nil {
		return "", err
	}

	archivePath, err := bx.ExportWithOptions(ctx, destDir, options)
	if err != nil {
		return "", fmt.Errorf("failed to export box %s: %w", boxId, err)
	}

	c.logger.InfoContext(ctx, "exported box", "box", boxId, "archive", archivePath)

	return archivePath, nil
}

func (c *Client) discardUnpublished(ctx context.Context, operation *checkpoint.TargetLease) error {
	candidate, err := c.unpublishedCheckpoint(ctx, operation)
	if err != nil {
		return err
	}
	if candidate == nil || ctx.Err() != nil {
		return ctx.Err()
	}
	// Keep the target lease until native removal has finished.
	err = c.runtime.ForceRemove(context.WithoutCancel(ctx), candidate.ID)
	if boxlite.IsNotFound(err) {
		return nil
	}
	return err
}

// A native replacement can commit before Runner records its ID. Only a matching
// host-supplied key permits claiming a Box found under the public name.
func (c *Client) reconcileReturn(ctx context.Context, lease *checkpoint.TargetLease, target string) (bool, error) {
	key, err := lease.ReturnKey()
	if err != nil || key == "" {
		return false, err
	}
	info, err := c.runtime.GetInfo(ctx, target)
	if boxlite.IsNotFound(err) {
		return false, nil
	}
	if err != nil {
		return false, err
	}
	if info.Name != target {
		return false, nil
	}
	bx, err := c.runtime.Get(ctx, info.ID)
	if err != nil {
		return false, err
	}
	defer bx.Close()
	if bx.ID() != info.ID || !bx.RunnerMatchesRestore(key) {
		return false, nil
	}
	return true, lease.PublishReplacement(bx.ID())
}

// Before using a public name again, reject a native Box outside the journal.
func (c *Client) checkPublicName(ctx context.Context, lease *checkpoint.TargetLease, target string) error {
	ids, err := lease.NativeTargets()
	if err != nil || slices.Contains(ids, target) {
		return err
	}
	// NativeTargets lists the published Box first, then its predecessor.
	// Recreating the public name would discard both cleanup identities.
	if len(ids) == 2 {
		previous, err := c.runtime.GetInfo(ctx, ids[1])
		if err != nil && !boxlite.IsNotFound(err) {
			return err
		}
		if err == nil && previous.ID == ids[1] {
			return fmt.Errorf("checkpoint predecessor %s still needs cleanup", previous.ID)
		}
	}
	info, err := c.runtime.GetInfo(ctx, target)
	if boxlite.IsNotFound(err) {
		return nil
	}
	if err != nil {
		return err
	}
	if !slices.Contains(ids, info.ID) {
		if matched, err := c.reconcileReturn(ctx, lease, target); err != nil || matched {
			return err
		}
		return fmt.Errorf("public name %s belongs to a different native Box", target)
	}
	return nil
}

// ImportBox opens an archive under its native name. A caller requesting an
// existing name gets the existing Box. Migration uses RestoreCheckpoint to
// validate operation ownership before publishing a candidate.
func (c *Client) ImportBox(ctx context.Context, boxId, archivePath string) error {
	operation, err := c.lockCheckpointTarget(ctx, boxId)
	if err != nil {
		return err
	}
	defer operation.Close()
	ctx = context.WithoutCancel(ctx)
	if err := c.checkPublicName(ctx, operation, boxId); err != nil {
		return err
	}
	present, err := c.boxPresent(ctx, boxId)
	if err != nil {
		return err
	}
	if present {
		c.logger.InfoContext(ctx, "import skipped, box already present", "box", boxId)
		return nil
	}

	path, err := prepareImportArchive(archivePath, c.rebindAgentBundle)
	if err != nil {
		return fmt.Errorf("prepare migration import: %w", err)
	}
	if path != archivePath {
		defer os.Remove(path)
	}
	if err := c.discardUnpublished(ctx, operation); err != nil {
		return err
	}
	if err := operation.Invalidate(); err != nil {
		return err
	}
	key, err := operation.ReturnKey()
	if err != nil {
		return err
	}
	var bx *boxlite.Box
	if key == "" {
		bx, err = c.runtime.Import(ctx, path, boxId)
	} else {
		bx, err = c.runtime.RunnerRestore(ctx, path, boxId, key)
		if err == nil {
			if err := operation.PublishReplacement(bx.ID()); err != nil {
				bx.Close()
				return err
			}
		}
	}
	if err != nil {
		return fmt.Errorf("failed to import box %s from %s: %w", boxId, archivePath, err)
	}

	c.mu.Lock()
	c.cancelFileUploadsLocked(boxId)
	c.boxes[boxId] = bx
	c.mu.Unlock()

	c.logger.InfoContext(ctx, "imported box", "box", boxId, "id", bx.ID(), "archive", archivePath)

	return nil
}

// boxPresent reports whether the runtime still holds a record for the box. It
// reads through the runtime rather than the handle cache so it sees boxes this
// process never created — an imported box after a runner restart, for one.
func (c *Client) boxPresent(ctx context.Context, boxId string) (bool, error) {
	if _, err := c.nativeBoxInfo(ctx, boxId); err != nil {
		if boxlite.IsNotFound(err) {
			return false, nil
		}
		return false, fmt.Errorf("failed to look up box %s: %w", boxId, err)
	}
	return true, nil
}
