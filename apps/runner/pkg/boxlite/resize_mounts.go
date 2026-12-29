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
	priorRecord, err := c.readBoxVolumeMountRecord(boxId)
	if err != nil {
		return boxlite.MountInfo{}, fmt.Errorf("failed to read volume mount record for box %s: %w", boxId, err)
	}

	mounts, err := c.getVolumeMounts(ctx, boxId, []dto.VolumeDTO{vol})
	if err != nil {
		return boxlite.MountInfo{}, err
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

	if existing, getErr := bx.Mount().Get(ctx, m.mountPath); getErr == nil && existing != nil &&
		(existing.State == boxlite.MountMounted || existing.State == boxlite.MountConfigured) &&
		existing.ManagedVolume == "" &&
		normalizeVolumePath(existing.Source) == normalizeVolumePath(m.hostPath) &&
		existing.SubPath == m.subPath &&
		existing.ReadOnly == m.readOnly {
		return *existing, nil
	}

	info, err := bx.Mount().Add(ctx, boxlite.MountOptions{
		Source:   m.hostPath,
		SubPath:  m.subPath,
		Target:   m.mountPath,
		ReadOnly: m.readOnly,
	})
	if err != nil {
		c.rollbackVolumeMountRecord(ctx, boxId, []dto.VolumeDTO{vol}, priorRecord)
		return boxlite.MountInfo{}, err
	}
	return info, nil
}

// UnmountVolume detaches a mounted volume target, reconciles the box's mount
// ownership record, and triggers orphan cleanup for unreferenced host mounts.
func (c *Client) UnmountVolume(ctx context.Context, boxId string, mountPath string) error {
	bx, err := c.getOrFetchBox(ctx, boxId)
	if err != nil {
		return err
	}
	if err := bx.Mount().Remove(ctx, mountPath); err != nil && !boxlite.IsNotFound(err) {
		return err
	}

	remaining, err := bx.Mount().List(ctx)
	if err != nil {
		return fmt.Errorf("failed to list remaining mounts after unmount for box %s: %w", boxId, err)
	}
	record, err := c.readBoxVolumeMountRecord(boxId)
	if err != nil {
		return fmt.Errorf("failed to read volume mount record after unmount for box %s: %w", boxId, err)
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
			return fmt.Errorf("failed to remove empty volume mount record for box %s: %w", boxId, err)
		}
	} else {
		updated := boxVolumeMountRecord{BoxID: boxId, Entries: kept, Paths: dedupedRootPaths(kept)}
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
