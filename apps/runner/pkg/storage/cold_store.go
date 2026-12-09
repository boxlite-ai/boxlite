// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package storage

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"fmt"
	"net/url"
	"strings"
)

// ObjectVersion pins the bytes consumed by an upload or download.
type ObjectVersion struct {
	URI string
	ID  string
}

// ColdObject describes an image disk or its verified source checkpoint archive.
type ColdObject struct {
	ObjectVersion
	SHA256 string
	// ImageScope is the digest of the authorized repository scope for an image.
	ImageScope string
}

// A successful release removes one retention reason. The store removes the
// pinned bytes only after both the source and cold references are gone.
type ColdStore interface {
	UploadCold(context.Context, ColdObject, string) (ObjectVersion, error)
	DownloadCold(context.Context, ColdObject, string) error
	DeleteCold(context.Context, ColdObject) error
	DeleteSource(context.Context, ColdObject) error
}

type coldObjects struct {
	prefix string
	images coldBackend
	gcs    coldBackend
	s3     coldBackend
}

type coldBackend interface {
	uploadImage(context.Context, string, string, string) (string, error)
	retainCheckpoint(context.Context, ObjectVersion, string) error
	download(context.Context, ObjectVersion, string, string) error
	release(context.Context, ColdObject, retention) error
}

type retention uint8

const (
	sourceReference retention = iota
	coldReference
)

func (s *SchemeArchiveStore) ColdStore(prefix string) (ColdStore, error) {
	location, err := coldLocation(prefix)
	if err != nil {
		return nil, err
	}
	stores := &coldObjects{prefix: strings.TrimRight(prefix, "/")}
	if g, ok := s.GCS.(*GCSArchiveStore); ok && g != nil {
		stores.gcs = &gcsColdStore{objects: g}
	}
	if a, ok := s.S3.(*S3ArchiveStore); ok && a != nil {
		stores.s3 = &s3ColdStore{archive: a}
	}
	stores.images, err = stores.backend(location.Scheme)
	if err != nil {
		return nil, err
	}
	return stores, nil
}

func coldLocation(raw string) (*url.URL, error) {
	u, err := url.Parse(raw)
	if err != nil || (u.Scheme != "gs" && u.Scheme != "s3") || u.Host == "" || u.Host != u.Hostname() || u.User != nil || strings.TrimSpace(raw) != raw || strings.ContainsAny(raw, "?#\\") {
		return nil, fmt.Errorf("invalid cold object location")
	}
	for _, part := range strings.Split(strings.Trim(u.Path, "/"), "/") {
		if part == "." || part == ".." {
			return nil, fmt.Errorf("invalid cold object path")
		}
	}
	return u, nil
}

func (s *coldObjects) backend(scheme string) (coldBackend, error) {
	switch scheme {
	case "gs":
		if s.gcs != nil {
			return s.gcs, nil
		}
	case "s3":
		if s.s3 != nil {
			return s.s3, nil
		}
	}
	return nil, fmt.Errorf("cold storage backend %q is unavailable", scheme)
}

func isDigest(value string) bool {
	b, err := hex.DecodeString(value)
	return err == nil && len(b) == sha256.Size && hex.EncodeToString(b) == value
}

func (s *coldObjects) target(o ColdObject) (coldBackend, error) {
	u, err := coldLocation(o.URI)
	if err != nil || strings.Trim(u.Path, "/") == "" || o.ID == "" || !isDigest(o.SHA256) {
		return nil, fmt.Errorf("invalid pinned cold object")
	}
	if o.ImageScope != "" && (!isDigest(o.ImageScope) || o.URI != s.prefix+"/images/"+o.ImageScope+"/"+o.SHA256) {
		return nil, fmt.Errorf("image is outside the configured cold namespace")
	}
	return s.backend(u.Scheme)
}

func (s *coldObjects) UploadCold(ctx context.Context, o ColdObject, path string) (ObjectVersion, error) {
	if o.ImageScope != "" {
		if !isDigest(o.ImageScope) || !isDigest(o.SHA256) {
			return ObjectVersion{}, fmt.Errorf("invalid immutable image key")
		}
		uri := s.prefix + "/images/" + o.ImageScope + "/" + o.SHA256
		id, err := s.images.uploadImage(ctx, uri, o.SHA256, path)
		if err != nil {
			return ObjectVersion{}, err
		}
		return ObjectVersion{URI: uri, ID: id}, nil
	}
	backend, err := s.target(o)
	if err != nil {
		return ObjectVersion{}, err
	}
	if err := backend.retainCheckpoint(ctx, o.ObjectVersion, o.SHA256); err != nil {
		return ObjectVersion{}, err
	}
	return o.ObjectVersion, nil
}

func (s *coldObjects) DownloadCold(ctx context.Context, o ColdObject, path string) error {
	backend, err := s.target(o)
	if err != nil {
		return err
	}
	return backend.download(ctx, o.ObjectVersion, o.SHA256, path)
}

func (s *coldObjects) DeleteCold(ctx context.Context, o ColdObject) error {
	return s.release(ctx, o, coldReference)
}

func (s *coldObjects) DeleteSource(ctx context.Context, o ColdObject) error {
	if o.ImageScope != "" {
		return fmt.Errorf("image cold objects have no source reference")
	}
	return s.release(ctx, o, sourceReference)
}

func (s *coldObjects) release(ctx context.Context, o ColdObject, ref retention) error {
	backend, err := s.target(o)
	if err != nil {
		return err
	}
	return backend.release(ctx, o, ref)
}
