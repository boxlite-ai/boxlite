// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package storage

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"fmt"
	"hash/crc32"
	"io"
	"net/url"
	"os"
	"strings"

	gcs "cloud.google.com/go/storage"
	"google.golang.org/api/googleapi"
)

// GCSColdStore protects and restores image disks and checkpoint archives by generation.
// Images use the configured prefix. Checkpoints retain their original archive URI.
type GCSColdStore struct {
	objects     GCSArchiveStore
	imagePrefix string
}

func NewGCSColdStore(prefix string) (*GCSColdStore, error) {
	parsed, err := url.Parse(prefix)
	if err != nil || parsed.Scheme != "gs" || parsed.Host == "" || parsed.User != nil || parsed.Host != parsed.Hostname() || parsed.RawQuery != "" || parsed.Fragment != "" || strings.ContainsAny(prefix, "?#\\\\") || strings.TrimSpace(prefix) != prefix {
		return nil, fmt.Errorf("invalid GCS immutable image prefix")
	}
	for _, part := range strings.Split(strings.Trim(parsed.Path, "/"), "/") {
		if part == "." || part == ".." {
			return nil, fmt.Errorf("invalid GCS prefix path")
		}
	}
	return &GCSColdStore{imagePrefix: strings.TrimRight(prefix, "/")}, nil
}

func (s *GCSColdStore) imageLocation(scope, digest string) (string, error) {
	for _, key := range []string{scope, digest} {
		bytes, err := hex.DecodeString(key)
		if err != nil || len(bytes) != sha256.Size || hex.EncodeToString(bytes) != key {
			return "", fmt.Errorf("invalid immutable image key")
		}
	}
	prefix := strings.TrimRight(s.imagePrefix, "/")
	if _, _, err := parseGCSURI(prefix + "/images"); err != nil {
		return "", err
	}
	return prefix + "/images/" + scope + "/" + digest, nil
}

func (s *GCSColdStore) PutImage(ctx context.Context, scope, digest, path string) (string, int64, error) {
	uri, err := s.imageLocation(scope, digest)
	if err != nil {
		return "", 0, err
	}
	object, err := s.objects.object(ctx, uri)
	if err != nil {
		return "", 0, err
	}
	file, err := os.Open(path)
	if err != nil {
		return "", 0, err
	}
	defer file.Close()
	checksum := crc32.New(crc32.MakeTable(crc32.Castagnoli))
	sum := sha256.New()
	size, err := io.Copy(io.MultiWriter(checksum, sum), file)
	if err != nil {
		return "", 0, err
	}
	if hex.EncodeToString(sum.Sum(nil)) != digest {
		return "", 0, fmt.Errorf("immutable image digest changed before upload")
	}
	if _, err = file.Seek(0, io.SeekStart); err != nil {
		return "", 0, err
	}
	cancellable, cancel := context.WithCancel(ctx)
	defer cancel()
	writer := object.If(gcs.Conditions{DoesNotExist: true}).NewWriter(cancellable)
	writer.Metadata = map[string]string{"boxlite-cold": "1", "boxlite-sha256": digest}
	writer.TemporaryHold = true
	writer.CRC32C = checksum.Sum32()
	writer.SendCRC32C = true
	if _, err = io.Copy(writer, file); err != nil {
		cancel()
		_ = writer.Close()
	} else {
		err = writer.Close()
	}
	if err == nil {
		attrs := writer.Attrs()
		if attrs.Generation <= 0 || attrs.Size != size || attrs.CRC32C != checksum.Sum32() || !attrs.TemporaryHold || attrs.Metadata["boxlite-cold"] != "1" {
			return "", 0, fmt.Errorf("GCS did not confirm a protected immutable image")
		}
		return uri, attrs.Generation, nil
	}
	var api *googleapi.Error
	if !errors.As(err, &api) || api.Code != 412 {
		return "", 0, err
	}
	attrs, err := object.Attrs(ctx)
	if err != nil {
		return "", 0, err
	}
	if attrs.Size != size || attrs.CRC32C != checksum.Sum32() || attrs.Generation <= 0 || !attrs.TemporaryHold || attrs.Metadata["boxlite-cold"] != "1" {
		return "", 0, fmt.Errorf("existing image object has different content or no cold hold")
	}
	if err = readVerifiedGeneration(ctx, object, attrs.Generation, digest, io.Discard); err != nil {
		return "", 0, err
	}
	return uri, attrs.Generation, nil
}

// FetchImage restores a pinned generation into a private, caller-owned staging file.
func (s *GCSColdStore) FetchImage(ctx context.Context, uri string, generation int64, scope, digest, path string) error {
	// The configured namespace bounds the Runner's access even on cache recovery.
	expected, err := s.imageLocation(scope, digest)
	if err != nil {
		return err
	}
	if generation <= 0 || uri != expected {
		return fmt.Errorf("invalid immutable image generation or object location")
	}
	object, err := s.objects.object(ctx, uri)
	if err != nil {
		return err
	}
	file, err := os.OpenFile(path, os.O_WRONLY|os.O_TRUNC, 0600)
	if err != nil {
		return err
	}
	err = readVerifiedGeneration(ctx, object, generation, digest, file)
	return errors.Join(err, file.Close())
}

// RetainCheckpoint protects the exact archive that supplied the verified import.
func (s *GCSColdStore) RetainCheckpoint(ctx context.Context, uri string, generation int64, sha string) error {
	if generation <= 0 {
		return fmt.Errorf("missing checkpoint generation")
	}
	obj, err := s.objects.object(ctx, uri)
	if err != nil {
		return err
	}
	if err = readVerifiedGeneration(ctx, obj, generation, sha, io.Discard); err != nil {
		return err
	}
	pinned := obj.Generation(generation)
	for attempt := 0; attempt < 4; attempt++ {
		attrs, err := pinned.Attrs(ctx)
		if err != nil {
			return err
		}
		if attrs.Generation != generation || attrs.Metageneration <= 0 {
			return fmt.Errorf("GCS returned unexpected checkpoint generation")
		}
		if attrs.TemporaryHold {
			if attrs.Metadata["boxlite-cold"] == "1" {
				return nil
			}
			return fmt.Errorf("checkpoint generation has a temporary hold owned by another caller")
		}
		meta := make(map[string]string, len(attrs.Metadata)+2)
		for k, v := range attrs.Metadata {
			meta[k] = v
		}
		if _, present := meta["boxlite-original"]; !present {
			meta["boxlite-original"] = "1"
		}
		meta["boxlite-cold"] = "1"
		attrs, err = pinned.If(gcs.Conditions{GenerationMatch: generation, MetagenerationMatch: attrs.Metageneration}).Update(ctx, gcs.ObjectAttrsToUpdate{Metadata: meta, TemporaryHold: true})
		if err == nil {
			if attrs.Generation == generation && attrs.TemporaryHold && attrs.Metadata["boxlite-cold"] == "1" {
				return nil
			}
			return fmt.Errorf("GCS did not confirm the checkpoint hold")
		}
		var api *googleapi.Error
		if !errors.As(err, &api) || api.Code != 412 {
			return err
		}
	}
	return fmt.Errorf("GCS checkpoint metadata changed during cold registration")
}

func (s *GCSColdStore) FetchCheckpoint(ctx context.Context, uri string, generation int64, sha, path string) error {
	if generation <= 0 {
		return fmt.Errorf("missing checkpoint generation")
	}
	obj, err := s.objects.object(ctx, uri)
	if err != nil {
		return err
	}
	file, err := os.OpenFile(path, os.O_WRONLY|os.O_TRUNC, 0600)
	if err != nil {
		return err
	}
	return errors.Join(readVerifiedGeneration(ctx, obj, generation, sha, file), file.Close())
}

func readVerifiedGeneration(ctx context.Context, obj *gcs.ObjectHandle, generation int64, digest string, output io.Writer) error {
	reader, err := obj.Generation(generation).ReadCompressed(true).NewReader(ctx)
	if err != nil {
		return err
	}
	defer reader.Close()
	if reader.Attrs.Generation != generation {
		return fmt.Errorf("GCS returned another generation")
	}
	sum := sha256.New()
	if _, err = io.Copy(io.MultiWriter(output, sum), reader); err != nil {
		return err
	}
	if hex.EncodeToString(sum.Sum(nil)) != digest {
		return fmt.Errorf("cold generation failed SHA-256 verification")
	}
	return nil
}
