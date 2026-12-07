// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package checkpoint

import (
	"context"
	"errors"
	"os"
	"path/filepath"
	"strings"
	"sync/atomic"
	"testing"
	"testing/synctest"

	"github.com/google/uuid"
)

type pausedArchiveStore struct {
	*downloadStore
	started atomic.Int32
	resume  chan struct{}
}

func (s *pausedArchiveStore) Download(ctx context.Context, key, path string) error {
	s.started.Add(1)
	select {
	case <-s.resume:
		return s.downloadStore.Download(ctx, key, path)
	case <-ctx.Done():
		return ctx.Err()
	}
}

type archiveResult struct {
	file *DownloadedArchive
	err  error
}

func TestConcurrentCheckpointDownloads(t *testing.T) {
	for _, name := range []string{"both finish", "first caller cancels"} {
		t.Run(name, func(t *testing.T) {
			artifacts, record, store := uploaded(t)
			synctest.Test(t, func(t *testing.T) {
				paused := &pausedArchiveStore{downloadStore: store, resume: make(chan struct{})}
				downloads := NewDownloads(artifacts.Root, paused)
				firstCtx, cancel := context.WithCancel(t.Context())
				defer cancel()
				start := func(ctx context.Context) <-chan archiveResult {
					ch := make(chan archiveResult, 1)
					go func() {
						file, err := downloads.Acquire(ctx, record, uuid.NewString())
						ch <- archiveResult{file, err}
					}()
					return ch
				}
				first := start(firstCtx)
				synctest.Wait()
				second := start(t.Context())
				synctest.Wait()
				if name == "first caller cancels" {
					cancel()
					synctest.Wait()
				}
				close(paused.resume)
				a, b := <-first, <-second
				if b.err != nil {
					t.Fatal(b.err)
				}
				defer b.file.Close()
				if name == "first caller cancels" {
					if !errors.Is(a.err, context.Canceled) {
						t.Fatalf("first caller got %v", a.err)
					}
				} else {
					if a.err != nil {
						t.Fatal(a.err)
					}
					defer a.file.Close()
				}
				if n := paused.started.Load(); n != 1 {
					t.Fatalf("concurrent imports started %d downloads, want 1", n)
				}
				if a.file != nil {
					left, err := os.Stat(a.file.Path)
					if err != nil {
						t.Fatal(err)
					}
					right, err := os.Stat(b.file.Path)
					if err != nil {
						t.Fatal(err)
					}
					if a.file.Path == b.file.Path || !os.SameFile(left, right) {
						t.Fatal("imports must own distinct paths to the same verified inode")
					}
					if err := a.file.Close(); err != nil {
						t.Fatal(err)
					}
				}
				if _, digest, err := checksum(b.file.Path); err != nil || digest != record.SHA256 {
					t.Fatalf("remaining import lost its bytes: %q, %v", digest, err)
				}
			})
		})
	}
}

func TestCheckpointDownloadsSeparateObjectIdentity(t *testing.T) {
	artifacts, record, store := uploaded(t)
	downloads := NewDownloads(artifacts.Root, store)
	first, err := downloads.Acquire(t.Context(), record, uuid.NewString())
	if err != nil {
		t.Fatal(err)
	}
	defer first.Close()
	for _, change := range []func(*Artifact){
		func(a *Artifact) { a.ArcPath = "gs://other-tenant/checkpoint.boxlite" },
		func(a *Artifact) { a.SHA256 = strings.Repeat("0", 64) },
		func(a *Artifact) { a.SizeBytes++ },
	} {
		other := record
		change(&other)
		before := store.calls.Load()
		file, err := downloads.Acquire(t.Context(), other, uuid.NewString())
		if err == nil {
			file.Close()
			t.Fatal("incompatible identity reused a live archive")
		}
		if store.calls.Load() != before+1 {
			t.Fatal("different identity did not fetch its own object")
		}
	}
}

func TestCheckpointDownloadsCancelLastWaiterAndRetry(t *testing.T) {
	artifacts, record, store := uploaded(t)
	synctest.Test(t, func(t *testing.T) {
		paused := &pausedArchiveStore{downloadStore: store, resume: make(chan struct{})}
		downloads := NewDownloads(artifacts.Root, paused)
		ctx, cancel := context.WithCancel(t.Context())
		result := make(chan error, 1)
		go func() {
			_, err := downloads.Acquire(ctx, record, uuid.NewString())
			result <- err
		}()
		synctest.Wait()
		cancel()
		if err := <-result; !errors.Is(err, context.Canceled) {
			t.Fatal(err)
		}
		requireNoDownloads(t, artifacts.Root, record.CheckpointID)
		close(paused.resume)
		retry, err := downloads.Acquire(t.Context(), record, uuid.NewString())
		if err != nil {
			t.Fatal(err)
		}
		if err := retry.Close(); err != nil {
			t.Fatal(err)
		}
		if paused.started.Load() != 2 {
			t.Fatalf("expected one canceled transfer and one retry, got %d", paused.started.Load())
		}
		requireNoDownloads(t, artifacts.Root, record.CheckpointID)
	})
}

func requireNoDownloads(t *testing.T, root, checkpointID string) {
	t.Helper()
	entries, err := os.ReadDir(filepath.Join(root, checkpointID))
	if err != nil {
		t.Fatal(err)
	}
	for _, entry := range entries {
		if strings.HasPrefix(entry.Name(), ".download-") || strings.HasPrefix(entry.Name(), ".transfer-") {
			t.Fatalf("orphaned checkpoint download: %s", entry.Name())
		}
	}
}

func TestCheckpointRestoresShareArchiveUntilImportFinishes(t *testing.T) {
	first, request, native, store := recoveryHarness(t)
	second, other, secondNative, _ := recoveryHarness(t)
	other.Archive = request.Archive
	second.Downloads, second.Operations = first.Downloads, first.Operations
	secondNative.operations = first.Operations
	synctest.Test(t, func(t *testing.T) {
		native.entered, native.resume = make(chan struct{}), make(chan struct{})
		done := make(chan error, 1)
		go func() {
			_, err := first.Restore(t.Context(), request, uuid.NewString())
			done <- err
		}()
		<-native.entered
		result, err := second.Restore(t.Context(), other, uuid.NewString())
		close(native.resume)
		if firstErr := <-done; firstErr != nil {
			t.Fatal(firstErr)
		}
		if err != nil || result.NativeID == "" {
			t.Fatalf("second restore: %+v, %v", result, err)
		}
		if store.calls.Load() != 1 || native.imports != 1 || secondNative.imports != 1 {
			t.Fatalf("downloads=%d, native imports=%d and %d", store.calls.Load(), native.imports, secondNative.imports)
		}
		requireNoDownloads(t, first.Downloads.root, request.Archive.CheckpointID)
	})
}
