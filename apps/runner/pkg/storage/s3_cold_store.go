// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package storage

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"os"

	"github.com/minio/minio-go/v7"
)

type s3ColdStore struct{ archive *S3ArchiveStore }

func s3Conflict(err error) bool {
	response := minio.ToErrorResponse(err)
	return response.StatusCode == http.StatusPreconditionFailed || response.Code == "ConditionalRequestConflict"
}

func missingS3Version(err error) bool {
	switch minio.ToErrorResponse(err).Code {
	case "NoSuchKey", "NoSuchVersion", "NotFound":
		return true
	}
	return false
}

func fixedS3Version(id string) bool { return id != "" && id != "null" }

func (s *s3ColdStore) uploadImage(ctx context.Context, uri, digest, path string) (string, error) {
	bucket, key, err := s.archive.resolveArcPath(uri)
	if err != nil {
		return "", err
	}
	f, err := os.Open(path)
	if err != nil {
		return "", err
	}
	defer f.Close()
	sum := sha256.New()
	size, err := io.Copy(sum, f)
	if err != nil {
		return "", err
	}
	if hex.EncodeToString(sum.Sum(nil)) != digest {
		return "", fmt.Errorf("immutable image digest changed before upload")
	}
	if _, err = f.Seek(0, io.SeekStart); err != nil {
		return "", err
	}
	opts := minio.PutObjectOptions{}
	opts.SetMatchETagExcept("*")
	upload, err := s.archive.client.PutObject(ctx, bucket, key, f, size, opts)
	version := upload.VersionID
	if s3Conflict(err) {
		existing, statErr := s.archive.client.StatObject(ctx, bucket, key, minio.StatObjectOptions{})
		if statErr != nil {
			return "", fmt.Errorf("cannot identify existing image: %w", statErr)
		}
		version = existing.VersionID
	} else if err != nil {
		return "", err
	}
	ref := ObjectVersion{URI: uri, ID: version}
	if err = s.verify(ctx, ref, digest, io.Discard); err != nil {
		return "", err
	}
	if err = s.updateRefs(ctx, ref, true, retainCold); err != nil {
		return "", err
	}
	return version, nil
}

func (s *s3ColdStore) retainCheckpoint(ctx context.Context, ref ObjectVersion, sha string) error {
	if err := s.verify(ctx, ref, sha, io.Discard); err != nil {
		return err
	}
	return s.updateRefs(ctx, ref, false, retainCold)
}

func (s *s3ColdStore) download(ctx context.Context, ref ObjectVersion, sha, path string) error {
	file, err := os.OpenFile(path, os.O_TRUNC|os.O_WRONLY, 0600)
	if err != nil {
		return err
	}
	return errors.Join(s.verify(ctx, ref, sha, file), file.Close())
}

func (s *s3ColdStore) verify(ctx context.Context, ref ObjectVersion, sha string, out io.Writer) error {
	if !fixedS3Version(ref.ID) {
		return fmt.Errorf("S3 cold storage requires a versioned object")
	}
	bucket, key, err := s.archive.resolveArcPath(ref.URI)
	if err != nil {
		return err
	}
	body, info, _, err := (minio.Core{Client: s.archive.client}).GetObject(ctx, bucket, key, minio.GetObjectOptions{VersionID: ref.ID})
	if err != nil {
		return err
	}
	defer body.Close()
	if info.VersionID != ref.ID {
		return fmt.Errorf("S3 returned another object version")
	}
	sum := sha256.New()
	n, err := io.Copy(io.MultiWriter(out, sum), body)
	if err != nil {
		return err
	}
	if n != info.Size || hex.EncodeToString(sum.Sum(nil)) != sha {
		return fmt.Errorf("cold object failed content verification")
	}
	return nil
}

type s3RefChange uint8

const (
	retainCold s3RefChange = iota
	releaseCold
	releaseSource
)

// The control plane reads and writes the same JSON record. A terminal record
// survives deletion of the data version, so a delayed writer cannot revive it.
type s3Refs struct {
	Version  string `json:"version"`
	Revision int64  `json:"rev"`
	Original bool   `json:"original"`
	Cold     bool   `json:"cold"`
	Deleting bool   `json:"deleting"`
}

const maxRefRevision = 1<<53 - 1

func refKey(key, version string) string {
	sum := sha256.Sum256([]byte(version))
	return fmt.Sprintf("%s.refs/%x/refs.json", key, sum)
}

func (s *s3ColdStore) readRefs(ctx context.Context, bucket, key, version string, image bool) (s3Refs, string, error) {
	body, info, _, err := (minio.Core{Client: s.archive.client}).GetObject(ctx, bucket, key, minio.GetObjectOptions{})
	if missingS3Version(err) {
		return s3Refs{Version: version, Original: !image}, "", nil
	}
	if err != nil {
		return s3Refs{}, "", err
	}
	defer body.Close()
	var state s3Refs
	b, err := io.ReadAll(io.LimitReader(body, 8193))
	if err != nil {
		return state, "", err
	}
	var fields map[string]json.RawMessage
	if len(b) > 8192 || info.ETag == "" || json.Unmarshal(b, &fields) != nil || json.Unmarshal(b, &state) != nil {
		return state, "", fmt.Errorf("invalid S3 reference record")
	}
	for _, name := range []string{"version", "rev", "original", "cold", "deleting"} {
		if raw := fields[name]; len(raw) == 0 || string(raw) == "null" {
			return state, "", fmt.Errorf("incomplete S3 reference record")
		}
	}
	if state.Version != version || state.Revision <= 0 || state.Revision > maxRefRevision || state.Deleting != (!state.Cold && !state.Original) || (image && state.Original) {
		return state, "", fmt.Errorf("invalid S3 reference state")
	}
	return state, info.ETag, nil
}

func (s *s3ColdStore) release(ctx context.Context, o ColdObject, reason retention) error {
	change := releaseCold
	if reason == sourceReference {
		change = releaseSource
	}
	return s.updateRefs(ctx, o.ObjectVersion, o.ImageScope != "", change)
}

func (s *s3ColdStore) updateRefs(ctx context.Context, ref ObjectVersion, image bool, change s3RefChange) error {
	if !fixedS3Version(ref.ID) {
		return fmt.Errorf("S3 cold storage requires a fixed version")
	}
	bucket, key, err := s.archive.resolveArcPath(ref.URI)
	if err != nil {
		return err
	}
	sidecar := refKey(key, ref.ID)
	for attempt := 0; attempt < 8; attempt++ {
		state, etag, err := s.readRefs(ctx, bucket, sidecar, ref.ID, image)
		if err != nil {
			return err
		}
		if state.Deleting && change == retainCold {
			return fmt.Errorf("object version is being deleted")
		}
		if !state.Deleting {
			next := state
			switch change {
			case retainCold:
				next.Cold = true
			case releaseCold:
				next.Cold = false
			case releaseSource:
				next.Original = false
			}
			next.Deleting = !next.Original && !next.Cold
			if next == state && etag != "" {
				return nil
			}
			if state.Revision == maxRefRevision {
				return fmt.Errorf("reference revision exhausted")
			}
			next.Revision++
			b, err := json.Marshal(next)
			if err != nil {
				return err
			}
			opts := minio.PutObjectOptions{ContentType: "application/json", DisableMultipart: true}
			if etag == "" {
				opts.SetMatchETagExcept("*")
			} else {
				opts.SetMatchETag(etag)
			}
			_, err = s.archive.client.PutObject(ctx, bucket, sidecar, bytes.NewReader(b), int64(len(b)), opts)
			if s3Conflict(err) {
				continue
			}
			if err != nil {
				return err
			}
			if !next.Deleting {
				return nil
			}
		}
		// The terminal CAS is the last operation that can change reference state.
		err = s.archive.client.RemoveObject(ctx, bucket, key, minio.RemoveObjectOptions{VersionID: ref.ID})
		if missingS3Version(err) {
			return nil
		}
		return err
	}
	return fmt.Errorf("S3 reference update could not converge")
}
