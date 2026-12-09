// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package checkpoint

import (
	"context"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"sync"

	"github.com/boxlite-ai/runner/pkg/storage"
	"github.com/google/uuid"
)

// DownloadedArchive owns one import's path. Imports prepare target-specific
// files beside it and release the shared source when native import finishes.
type DownloadedArchive struct {
	ObjectVersion string
	Path          string
	Artifact      Artifact
	directory     string
	release       func() error
}

func (a *DownloadedArchive) Close() error {
	err := os.RemoveAll(a.directory)
	if a.release != nil {
		err = errors.Join(err, a.release())
	}
	return err
}

// Downloads shares verified archives among restores using one runner's storage credentials.
type Downloads struct {
	root   string
	store  storage.ArchiveStore
	mu     sync.Mutex
	active map[downloadKey]*archiveTransfer
}

type downloadKey struct {
	Reference
	size   int64
	digest string
}

type archiveTransfer struct {
	objectVersion string
	ready         chan struct{}
	cancel        context.CancelFunc
	users         int
	// The worker publishes directory and err by closing ready.
	directory string
	err       error
}

// NewDownloads scopes in-flight transfers to a single runner store and work directory.
func NewDownloads(root string, store storage.ArchiveStore) *Downloads {
	return &Downloads{root: root, store: store, active: make(map[downloadKey]*archiveTransfer)}
}

// Acquire returns a private import path to validated bytes. The caller owns Close.
func (d *Downloads) Acquire(ctx context.Context, record Artifact, importJobID string) (*DownloadedArchive, error) {
	if err := validateReference(record.Reference); err != nil {
		return nil, err
	}
	id, err := uuid.Parse(importJobID)
	if err != nil || id.String() != importJobID || record.SizeBytes <= 0 || !sha256Digest(record.SHA256) || !pinnedImage(record.PinnedImage) {
		return nil, fmt.Errorf("invalid checkpoint import identity or archive metadata")
	}
	if d == nil || d.root == "" || d.store == nil {
		return nil, fmt.Errorf("checkpoint download requires a work directory and archive store")
	}
	if scheme, ok := d.store.(*storage.SchemeArchiveStore); ok {
		if err := scheme.Check(record.ArcPath); err != nil {
			return nil, err
		}
	}
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	if err := os.MkdirAll(d.root, 0700); err != nil {
		return nil, err
	}
	root := filepath.Join(d.root, record.CheckpointID)
	if err := privateDirectory(root); err != nil {
		return nil, err
	}
	directory, err := os.MkdirTemp(root, ".download-"+importJobID+"-")
	if err != nil {
		return nil, err
	}

	ref := record.Reference
	ref.Kind = ref.NormalizedKind()
	key := downloadKey{Reference: ref, size: record.SizeBytes, digest: record.SHA256}
	transfer := d.join(ctx, root, key)
	archive := &DownloadedArchive{
		Path:      filepath.Join(directory, "archive.boxlite"),
		Artifact:  record,
		directory: directory,
		release:   sync.OnceValue(func() error { return d.release(key, transfer) }),
	}
	select {
	case <-ctx.Done():
		err = ctx.Err()
	case <-transfer.ready:
		err = errors.Join(ctx.Err(), transfer.err)
		if err == nil {
			archive.ObjectVersion = transfer.objectVersion
			err = os.Link(filepath.Join(transfer.directory, "archive.boxlite"), archive.Path)
		}
	}
	if err != nil {
		return nil, errors.Join(err, archive.Close())
	}
	return archive, nil
}

func (d *Downloads) join(ctx context.Context, root string, key downloadKey) *archiveTransfer {
	d.mu.Lock()
	defer d.mu.Unlock()
	if t := d.active[key]; t != nil {
		t.users++
		return t
	}
	// A caller may leave while another import still needs the transfer.
	worker, cancel := context.WithCancel(context.WithoutCancel(ctx))
	t := &archiveTransfer{ready: make(chan struct{}), cancel: cancel, users: 1}
	d.active[key] = t
	go func() {
		defer close(t.ready)
		t.directory, t.err = os.MkdirTemp(root, ".transfer-")
		if t.err == nil {
			t.objectVersion, t.err = d.download(worker, key, filepath.Join(t.directory, "archive.boxlite"))
		}
		if t.err != nil {
			// A fresh attempt may retry while earlier waiters collect their error.
			d.mu.Lock()
			d.forget(key, t)
			d.mu.Unlock()
		}
	}()
	return t
}

// Called with mu held. A retried transfer may already own the same key.
func (d *Downloads) forget(key downloadKey, t *archiveTransfer) {
	if d.active[key] == t {
		delete(d.active, key)
	}
}

func (d *Downloads) release(key downloadKey, t *archiveTransfer) error {
	d.mu.Lock()
	t.users--
	last := t.users == 0
	if last {
		d.forget(key, t)
		t.cancel()
	}
	d.mu.Unlock()
	if !last {
		return nil
	}
	// Wait outside the map lock before removing a possibly unfinished write.
	<-t.ready
	if t.directory == "" {
		return nil
	}
	return os.RemoveAll(t.directory)
}

func (d *Downloads) download(ctx context.Context, key downloadKey, path string) (string, error) {
	var objectVersion string
	var err error
	if versioned, ok := d.store.(storage.VersionDownloader); ok {
		objectVersion, err = versioned.DownloadWithVersion(ctx, key.ArcPath, path)
	} else {
		err = d.store.Download(ctx, key.ArcPath, path)
	}
	if err != nil {
		return "", err
	}
	size, digest, err := checksum(path)
	if err != nil {
		return "", err
	}
	if size != key.size {
		return "", fmt.Errorf("downloaded checkpoint length does not match its recorded size")
	}
	if digest != key.digest {
		return "", fmt.Errorf("downloaded checkpoint SHA-256 does not match its record")
	}
	return objectVersion, os.Chmod(path, 0400)
}
