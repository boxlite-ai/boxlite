// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package boxlite

import (
	"context"
	"fmt"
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
		priorRecord = nil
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
		} else {
			c.logger.WarnContext(ctx, "retaining host volume mount record after native Add failure because mount removal could not be confirmed",
				"box", boxId, "target", m.mountPath, "error", err)
		}
		return boxlite.MountInfo{}, err
	}
	return info, nil
}

// confirmNativeMountAbsent verifies whether the native runtime holds no mount
// entry at mountPath, attempting one native Remove if an entry remains so host
// ownership is only rolled back once native absence is confirmed.
func (c *Client) confirmNativeMountAbsent(ctx context.Context, bx *boxlite.Box, mountPath string) bool {
	target := strings.TrimRight(mountPath, "/")
	if target == "" {
		target = "/"
	}
	isPresent := func() (present bool, ok bool) {
		mounts, err := bx.Mount().List(ctx)
		if err != nil {
			return false, false
		}
		for _, entry := range mounts {
			normalized := strings.TrimRight(entry.Target, "/")
			if normalized == "" {
				normalized = "/"
			}
			if normalized == target {
				return true, true
			}
		}
		return false, true
	}

	present, ok := isPresent()
	if !ok {
		return false
	}
	if !present {
		return true
	}
	if err := bx.Mount().Remove(ctx, mountPath); err != nil {
		return false
	}
	present, ok = isPresent()
	return ok && !present
}

// UnmountVolume detaches a mounted volume target (whether attached dynamically
// or at box creation time), reconciles the box's mount ownership record, and
// triggers orphan cleanup so host FUSE/NFS mounts with zero references are unmounted.
func (c *Client) UnmountVolume(ctx context.Context, boxId string, mountPath string) error {
	bx, err := c.getOrFetchBox(ctx, boxId)
	if err != nil {
		return err
	}

	if err := bx.Mount().Remove(ctx, mountPath); err != nil {
		return err
	}

	remaining, listErr := bx.Mount().List(ctx)
	if listErr != nil {
		c.logger.WarnContext(ctx, "failed to list remaining mounts after unmount; skipping record prune", "box", boxId, "error", listErr)
		return nil
	}

	record, readErr := c.readBoxVolumeMountRecord(boxId)
	if readErr != nil {
		c.logger.WarnContext(ctx, "failed to read box volume mount record after unmount", "box", boxId, "error", readErr)
		return nil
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
		return nil
	}

	if len(kept) == 0 {
		if err := c.removeBoxVolumeMountRecordLocked(ctx, boxId, removedInstances); err != nil {
			c.logger.WarnContext(ctx, "failed to remove empty volume mount record", "box", boxId, "error", err)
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
			c.logger.WarnContext(ctx, "failed to update box volume mount record after unmount", "box", boxId, "error", err)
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
