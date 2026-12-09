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
	"maps"
	"os"
	"strconv"

	gcs "cloud.google.com/go/storage"
	"google.golang.org/api/googleapi"
)

type gcsColdStore struct{ objects *GCSArchiveStore }

func (s *gcsColdStore) uploadImage(ctx context.Context, uri, digest, path string) (string, error) {
	object, err := s.objects.object(ctx, uri)
	if err != nil {
		return "", err
	}
	file, err := os.Open(path)
	if err != nil {
		return "", err
	}
	defer file.Close()
	checksum := crc32.New(crc32.MakeTable(crc32.Castagnoli))
	sum := sha256.New()
	size, err := io.Copy(io.MultiWriter(checksum, sum), file)
	if err != nil {
		return "", err
	}
	if hex.EncodeToString(sum.Sum(nil)) != digest {
		return "", fmt.Errorf("immutable image digest changed before upload")
	}
	if _, err = file.Seek(0, io.SeekStart); err != nil {
		return "", err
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
		if attrs.Generation <= 0 || attrs.Size != size || attrs.CRC32C != checksum.Sum32() || !attrs.TemporaryHold || attrs.Metadata["boxlite-cold"] != "1" || attrs.Metadata["boxlite-deleting"] == "1" {
			return "", fmt.Errorf("GCS did not confirm a protected immutable image")
		}
		return strconv.FormatInt(attrs.Generation, 10), nil
	}
	var api *googleapi.Error
	if !errors.As(err, &api) || api.Code != 412 {
		return "", err
	}
	attrs, err := object.Attrs(ctx)
	if err != nil {
		return "", err
	}
	if attrs.Size != size || attrs.CRC32C != checksum.Sum32() || attrs.Generation <= 0 || !attrs.TemporaryHold || attrs.Metadata["boxlite-cold"] != "1" || attrs.Metadata["boxlite-deleting"] == "1" {
		return "", fmt.Errorf("existing image object has different content or no cold hold")
	}
	if err = readVerifiedGeneration(ctx, object, attrs.Generation, digest, io.Discard); err != nil {
		return "", err
	}
	return strconv.FormatInt(attrs.Generation, 10), nil
}

// RetainCheckpoint protects the exact archive that supplied the verified import.
func (s *gcsColdStore) retainCheckpoint(ctx context.Context, ref ObjectVersion, sha string) error {
	uri := ref.URI
	generation, parseErr := strconv.ParseInt(ref.ID, 10, 64)
	if parseErr != nil || generation <= 0 {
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
		if attrs.Metadata["boxlite-deleting"] == "1" {
			return fmt.Errorf("checkpoint version is being deleted")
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

func (s *gcsColdStore) download(ctx context.Context, ref ObjectVersion, sha, path string) error {
	uri := ref.URI
	generation, parseErr := strconv.ParseInt(ref.ID, 10, 64)
	if parseErr != nil || generation <= 0 {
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

// Mark the last release before dropping our hold. A delayed retain must see
// the terminal marker even if deletion is retried after a process restart.
func (s *gcsColdStore) release(ctx context.Context, o ColdObject, reason retention) error {
	gen, err := strconv.ParseInt(o.ID, 10, 64)
	if err != nil || gen <= 0 {
		return fmt.Errorf("invalid GCS object version")
	}
	obj, err := s.objects.object(ctx, o.URI)
	if err != nil {
		return err
	}
	pinned := obj.Generation(gen)
	for attempt := 0; attempt < 8; attempt++ {
		attrs, err := pinned.Attrs(ctx)
		if errors.Is(err, gcs.ErrObjectNotExist) {
			return nil
		}
		if err != nil {
			return err
		}
		if attrs.Generation != gen || attrs.Metageneration <= 0 {
			return fmt.Errorf("unexpected GCS object version")
		}
		conditional := pinned.If(gcs.Conditions{GenerationMatch: gen, MetagenerationMatch: attrs.Metageneration})
		meta := attrs.Metadata
		original := o.ImageScope == "" && meta["boxlite-original"] != "0"
		cold := meta["boxlite-cold"] == "1"
		if meta["boxlite-deleting"] == "1" {
			err = conditional.Delete(ctx)
		} else {
			if reason == sourceReference {
				original = false
			} else {
				cold = false
			}
			if attrs.TemporaryHold && meta["boxlite-cold"] != "1" {
				return fmt.Errorf("object has a foreign temporary hold")
			}
			update := maps.Clone(meta)
			if update == nil {
				update = map[string]string{}
			}
			if original {
				update["boxlite-original"] = "1"
			} else {
				update["boxlite-original"] = "0"
			}
			if cold {
				update["boxlite-cold"] = "1"
			} else {
				update["boxlite-cold"] = "0"
			}
			if !original && !cold {
				update["boxlite-deleting"] = "1"
			}
			if maps.Equal(update, meta) && attrs.TemporaryHold == cold {
				return nil
			}
			_, err = conditional.Update(ctx, gcs.ObjectAttrsToUpdate{Metadata: update, TemporaryHold: cold})
			if err == nil && !original && !cold {
				continue
			}
		}
		if err == nil || errors.Is(err, gcs.ErrObjectNotExist) {
			return nil
		}
		var api *googleapi.Error
		if !errors.As(err, &api) || api.Code != 412 {
			return err
		}
	}
	return fmt.Errorf("cold reference release could not converge")
}
