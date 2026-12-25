// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package boxlite

import (
	"context"
	"fmt"
	"path"
	"strings"

	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/pkg/api/dto"
)

// Resize updates CPU, memory, and/or root disk allocations for an existing box.
func (c *Client) Resize(ctx context.Context, boxId string, opts boxlite.ResizeOptions) (boxlite.BoxResources, error) {
	bx, err := c.getOrFetchBox(ctx, boxId)
	if err != nil {
		return boxlite.BoxResources{}, err
	}
	return bx.Resize(ctx, opts)
}

// MountVolume prepares the cloud volume backend (FUSE or Filestore NFS), records
// the box's host mount reference, and attaches it via the BoxLite runtime mounts API.
func (c *Client) MountVolume(ctx context.Context, boxId string, vol dto.VolumeDTO) (boxlite.MountInfo, error) {
	priorRecord, readErr := c.readBoxVolumeMountRecord(boxId)
	if readErr != nil {
		return boxlite.MountInfo{}, fmt.Errorf("failed to read volume mount record for box %s: %w", boxId, readErr)
	}

	mounts, err := c.getVolumeMounts(ctx, boxId, []dto.VolumeDTO{vol})
	if err != nil {
		return boxlite.MountInfo{}, err
	}
	if len(mounts) != 1 {
		return boxlite.MountInfo{}, fmt.Errorf("expected 1 prepared volume mount for box %s, got %d", boxId, len(mounts))
	}
	m := mounts[0]

	if err := c.mergeBoxVolumeMountRecord(ctx, boxId, mounts); err != nil {
		return boxlite.MountInfo{}, fmt.Errorf("failed to record volume mount for box %s: %w", boxId, err)
	}

	bx, err := c.getOrFetchBox(ctx, boxId)
	if err != nil {
		c.rollbackVolumeMountRecord(ctx, boxId, []dto.VolumeDTO{vol}, priorRecord)
		return boxlite.MountInfo{}, err
	}

	info, err := bx.Mount().Add(ctx, boxlite.MountOptions{
		Source:   m.hostPath,
		SubPath:  m.subPath,
		Target:   m.mountPath,
		ReadOnly: m.readOnly,
	})
	if err != nil {
		if c.confirmNativeMountAbsent(ctx, bx, m.mountPath) {
			c.rollbackVolumeMountRecord(ctx, boxId, []dto.VolumeDTO{vol}, priorRecord)
			return boxlite.MountInfo{}, err
		}
		c.logger.WarnContext(ctx, "retaining host volume mount record after native Add failure because mount removal could not be confirmed",
			"box", boxId, "target", m.mountPath, "error", err)
		return boxlite.MountInfo{
			Target:   m.mountPath,
			ReadOnly: m.readOnly,
			State:    boxlite.MountPreparing,
		}, err
	}
	return info, nil
}

// normalizeNativeMountTarget mirrors Rust's native mount target normalization:
// requires an absolute POSIX path without `..` segments, collapses repeated
// separators and `.` segments, and drops trailing slashes (except `/`).
func normalizeNativeMountTarget(raw string) (string, bool) {
	if raw == "" || !strings.HasPrefix(raw, "/") {
		return "", false
	}
	for _, seg := range strings.Split(raw, "/") {
		if seg == ".." {
			return "", false
		}
	}
	cleaned := path.Clean(raw)
	if !strings.HasPrefix(cleaned, "/") {
		return "", false
	}
	return cleaned, true
}

// confirmNativeMountAbsent verifies that the native runtime holds no mount
// entry at mountPath so host ownership is only rolled back once native absence
// is established. It never removes an existing mount (which could belong to an
// earlier request whose target was already occupied).
func (c *Client) confirmNativeMountAbsent(ctx context.Context, bx *boxlite.Box, mountPath string) bool {
	target, ok := normalizeNativeMountTarget(mountPath)
	if !ok {
		return false
	}
	mounts, err := bx.Mount().List(ctx)
	if err != nil {
		return false
	}
	for _, entry := range mounts {
		normalized, valid := normalizeNativeMountTarget(entry.Target)
		if !valid {
			return false
		}
		if normalized == target {
			return false
		}
	}
	return true
}

// UnmountVolume detaches a mounted volume target (whether attached dynamically
// or at box creation time), reconciles the box's mount ownership record, and
// triggers orphan cleanup so host FUSE/NFS mounts with zero references are unmounted.
func (c *Client) UnmountVolume(ctx context.Context, boxId string, mountPath string) error {
	bx, err := c.getOrFetchBox(ctx, boxId)
	if err != nil {
		return err
	}

	removeErr := bx.Mount().Remove(ctx, mountPath)
	if removeErr != nil && !boxlite.IsNotFound(removeErr) {
		return removeErr
	}

	remaining, listErr := bx.Mount().List(ctx)
	if listErr != nil {
		return fmt.Errorf("failed to list remaining mounts after unmount for box %s: %w", boxId, listErr)
	}

	record, readErr := c.readBoxVolumeMountRecord(boxId)
	if readErr != nil {
		return fmt.Errorf("failed to read volume mount record after unmount for box %s: %w", boxId, readErr)
	}

	kept := make([]boxVolumeMountEntry, 0, len(record.Entries))
	var removedInstances []string
	for _, entry := range record.Entries {
		if entryReferencedByMounts(entry, remaining) {
			kept = append(kept, entry)
		} else if entry.FilestoreInstance != "" {
			removedInstances = append(removedInstances, entry.FilestoreInstance)
		}
	}

	if len(kept) == len(record.Entries) {
		if removeErr != nil {
			return removeErr
		}
		return nil
	}

	if len(kept) == 0 {
		if err := c.removeBoxVolumeMountRecordLocked(ctx, boxId, removedInstances); err != nil {
			return fmt.Errorf("failed to remove empty volume mount record for box %s: %w", boxId, err)
		}
	} else {
		updated := boxVolumeMountRecord{
			BoxID:   boxId,
			Entries: kept,
			Paths:   dedupedRootPaths(kept),
		}
		if err := c.mutateBoxVolumeMountRecordLocked(ctx, boxId, removedInstances, func() error {
			return c.writeBoxVolumeMountRecord(ctx, boxId, updated)
		}); err != nil {
			return fmt.Errorf("failed to update volume mount record after unmount for box %s: %w", boxId, err)
		}
	}

	c.CleanupOrphanedVolumeMounts(ctx)
	return nil
}

func entryReferencedByMounts(entry boxVolumeMountEntry, mounts []boxlite.MountInfo) bool {
	root := normalizeVolumePath(entry.RootPath)
	dataDir := ""
	if entry.DataDir != "" {
		dataDir = normalizeVolumePath(entry.DataDir)
	}
	for _, m := range mounts {
		src := normalizeVolumePath(m.Source)
		if src == "" {
			continue
		}
		if dataDir != "" && (src == dataDir || strings.HasPrefix(src, dataDir+"/")) {
			return true
		}
		if root != "" && (src == root || strings.HasPrefix(src, root+"/")) {
			return true
		}
	}
	return false
}
