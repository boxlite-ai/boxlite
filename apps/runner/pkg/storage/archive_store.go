// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package storage

import (
	"context"
	"fmt"
	"strings"
)

// s3URIScheme prefixes an arcPath that names its own bucket.
const s3URIScheme = "s3://"

// ArchiveStore transfers portable .boxlite archives between runners and object
// storage. The caller owns archive retention and removal.
//
// The arcPath addressing every object is chosen by the control plane and travels
// in the job payload, so a redelivered job acts on the object its first delivery
// did — and on the object the control plane recorded for the box.
type ArchiveStore interface {
	Upload(ctx context.Context, arcPath, localPath string) error
	Download(ctx context.Context, arcPath, localPath string) error
	Remove(ctx context.Context, arcPath string) error
}

// SchemeArchiveStore hands each arcPath to the store its scheme names: gs:// to
// Cloud Storage, s3:// or a bare key to S3. Either store may be absent — a GCP
// runner has no S3 bucket — and an arcPath that needs the absent one fails its
// job with the reason instead of the runner refusing to start.
type SchemeArchiveStore struct {
	GCS ArchiveStore
	S3  ArchiveStore
}

func (s *SchemeArchiveStore) storeFor(arcPath string) (ArchiveStore, error) {
	if strings.HasPrefix(arcPath, gcsURIScheme) {
		if _, _, err := parseGCSURI(arcPath); err != nil {
			return nil, err
		}
		if s.GCS == nil {
			return nil, fmt.Errorf("no Cloud Storage archive store on this runner for %q", arcPath)
		}
		return s.GCS, nil
	}
	if arcPath == "" {
		return nil, fmt.Errorf("arcPath must not be empty")
	}
	if strings.HasPrefix(arcPath, s3URIScheme) {
		bucket, key, found := strings.Cut(strings.TrimPrefix(arcPath, s3URIScheme), "/")
		if !found || bucket == "" || key == "" {
			return nil, fmt.Errorf("invalid arcPath %q: want s3://<bucket>/<key>", arcPath)
		}
	} else if strings.Contains(arcPath, "://") {
		return nil, fmt.Errorf("unsupported archive scheme in %q", arcPath)
	}
	if s.S3 == nil {
		return nil, fmt.Errorf("S3 archive store is not configured: set AWS_DEFAULT_BUCKET and the AWS credentials on this runner")
	}
	return s.S3, nil
}

// VersionDownloader returns the immutable object version read by a completed transfer.
type VersionDownloader interface {
	DownloadWithVersion(context.Context, string, string) (string, error)
}

// The caller may evict local bytes only when the transfer identifies a fixed object version.
func (s *SchemeArchiveStore) DownloadWithVersion(ctx context.Context, uri, path string) (string, error) {
	store, err := s.storeFor(uri)
	if err != nil {
		return "", err
	}
	if g, ok := store.(VersionDownloader); ok {
		return g.DownloadWithVersion(ctx, uri, path)
	}
	return "", store.Download(ctx, uri, path)
}

// Check reports why a job cannot serve arcPath before it starts work.
func (s *SchemeArchiveStore) Check(arcPath string) error {
	_, err := s.storeFor(arcPath)
	return err
}

func (s *SchemeArchiveStore) Upload(ctx context.Context, arcPath, localPath string) error {
	store, err := s.storeFor(arcPath)
	if err != nil {
		return err
	}
	return store.Upload(ctx, arcPath, localPath)
}

func (s *SchemeArchiveStore) Download(ctx context.Context, arcPath, localPath string) error {
	store, err := s.storeFor(arcPath)
	if err != nil {
		return err
	}
	return store.Download(ctx, arcPath, localPath)
}

func (s *SchemeArchiveStore) Remove(ctx context.Context, arcPath string) error {
	store, err := s.storeFor(arcPath)
	if err != nil {
		return err
	}
	return store.Remove(ctx, arcPath)
}
