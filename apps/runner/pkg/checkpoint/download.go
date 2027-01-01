// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package checkpoint

import (
	"context"
	"errors"
	"fmt"
	"os"
	"path/filepath"

	"github.com/boxlite-ai/runner/pkg/storage"
	"github.com/boxlite-ai/runner/pkg/validutil"
	"github.com/google/uuid"
	"go.opentelemetry.io/otel"
	"go.opentelemetry.io/otel/codes"
)

// DownloadedArchive owns one import attempt's source file. Keep it until native
// import finishes; each attempt has a distinct private staging directory.
type DownloadedArchive struct {
	RestoreKey string
	Path       string
	Artifact   Artifact
	directory  string
}

func (d *DownloadedArchive) Close() error { return os.RemoveAll(d.directory) }

// Download owns cloud integrity checks. Native import subsequently validates
// archive members, disks and configuration before publishing a replacement.
func (a Artifacts) Download(ctx context.Context, record Artifact, importJobID string, store storage.ArchiveStore) (_ *DownloadedArchive, err error) {
	if err := validateReference(record.Reference); err != nil {
		return nil, err
	}
	id, err := uuid.Parse(importJobID)
	if err != nil || id.String() != importJobID || record.SizeBytes <= 0 || !sha256Digest(record.SHA256) || !pinnedImage(record.PinnedImage) {
		return nil, fmt.Errorf("invalid checkpoint import identity or archive metadata")
	}
	if a.Root == "" || store == nil {
		return nil, fmt.Errorf("checkpoint download requires a work directory and archive store")
	}
	if scheme, ok := store.(*storage.SchemeArchiveStore); ok {
		if err := scheme.Check(record.ArcPath); err != nil {
			return nil, err
		}
	}
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	if err := os.MkdirAll(a.Root, 0700); err != nil {
		return nil, err
	}
	// Both IDs are already pinned to canonical UUIDs above; these copies carry
	// that proof into the paths so the joins never touch the raw input.
	checkpointID, err := validutil.SafePathElement(record.CheckpointID)
	if err != nil {
		return nil, err
	}
	importID, err := validutil.SafePathElement(importJobID)
	if err != nil {
		return nil, err
	}
	root := filepath.Join(a.Root, checkpointID)
	if err := privateDirectory(root); err != nil {
		return nil, err
	}
	directory, err := os.MkdirTemp(root, ".download-"+importID+"-")
	if err != nil {
		return nil, err
	}
	defer func() {
		if err != nil {
			err = errors.Join(err, os.RemoveAll(directory))
		}
	}()
	path := filepath.Join(directory, "archive.boxlite")
	tracer := otel.Tracer("runner")
	downloadCtx, download := tracer.Start(ctx, "box.checkpoint_download")
	err = store.Download(downloadCtx, record.ArcPath, path)
	if err != nil {
		download.SetStatus(codes.Error, "checkpoint download failed")
	}
	download.End()
	if err != nil {
		return nil, err
	}
	_, verify := tracer.Start(ctx, "box.checkpoint_checksum")
	err = verifyDownload(path, record)
	if err != nil {
		verify.SetStatus(codes.Error, "checkpoint verification failed")
	}
	verify.End()
	if err != nil {
		return nil, err
	}
	if err := os.Chmod(path, 0400); err != nil {
		return nil, err
	}
	return &DownloadedArchive{Path: path, Artifact: record, directory: directory}, nil
}

func verifyDownload(path string, record Artifact) error {
	size, digest, err := checksum(path)
	if err != nil {
		return err
	}
	if size != record.SizeBytes {
		return fmt.Errorf("downloaded checkpoint length does not match its recorded size")
	}
	if digest != record.SHA256 {
		return fmt.Errorf("downloaded checkpoint SHA-256 does not match its record")
	}
	return nil
}
