// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package checkpoint

import (
	"context"
	"errors"
	"os"
	"path/filepath"
	"testing"

	"github.com/google/uuid"
	"golang.org/x/sys/unix"
)

// An immutable file can be read and verified but cannot be chmod'ed to 0400.
func freezeArchive(t *testing.T, path string) error {
	if err := unix.Chflags(path, unix.UF_IMMUTABLE); err != nil {
		return err
	}
	t.Cleanup(func() {
		if err := unix.Chflags(path, 0); err != nil {
			t.Error(err)
		}
	})
	return nil
}

type frozenDownload struct {
	*downloadStore
	t *testing.T
}

func (s frozenDownload) Download(ctx context.Context, key, path string) error {
	if err := s.downloadStore.Download(ctx, key, path); err != nil {
		return err
	}
	return freezeArchive(s.t, path)
}

func TestCheckpointImmutableArchiveFailsClosed(t *testing.T) {
	a, record, store := uploaded(t)
	download, err := a.Download(t.Context(), record, uuid.NewString(), frozenDownload{store, t})
	var pathError *os.PathError
	if download != nil || !errors.As(err, &pathError) || pathError.Op != "chmod" {
		t.Fatalf("download exposed archive without sealing it: %v, %v", download, err)
	}
	ref := reference()
	_, err = a.Export(t.Context(), ref, func(ctx context.Context, dir string) (CaptureResult, error) {
		result, err := captureBytes("source")(ctx, dir)
		if err != nil {
			return CaptureResult{}, err
		}
		return result, freezeArchive(t, result.ArchivePath)
	})
	if !errors.As(err, &pathError) || pathError.Op != "chmod" {
		t.Fatalf("unsealed export: %v", err)
	}
	if _, err := os.Stat(filepath.Join(a.Root, ref.CheckpointID, ref.ExportJobID, "artifact.json")); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("unsealed export published metadata: %v", err)
	}
}
