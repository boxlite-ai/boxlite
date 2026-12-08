// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package storage

import (
	"bytes"
	"crypto/sha256"
	"encoding/base64"
	"encoding/binary"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"hash/crc32"
	"io"
	"mime"
	"mime/multipart"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
)

func TestImmutableCacheRejectsInvalidPrefixes(t *testing.T) {
	for _, prefix := range []string{"http://bucket/cache", "gs:///cache", "gs://bucket/../cache", "gs://user@bucket/cache", "gs://bucket/cache?token=1"} {
		if _, err := NewImageColdStore(prefix); err == nil {
			t.Errorf("accepted prefix %q", prefix)
		}
	}
	if _, err := NewImageColdStore("gs://bucket/cache"); err != nil {
		t.Fatal(err)
	}
}

func TestCheckpointColdHoldSurvivesMetadataConflictAndRejectsOtherGenerations(t *testing.T) {
	archive := []byte("original checkpoint archive")
	checksum := sha256.Sum256(archive)
	sha := hex.EncodeToString(checksum[:])
	var mu sync.Mutex
	patches := 0
	meta := 2
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		mu.Lock()
		defer mu.Unlock()
		q := r.URL.Query()
		if q.Get("generation") != "41" {
			http.NotFound(w, r)
			return
		}
		if !strings.HasPrefix(r.URL.Path, "/storage/v1/") {
			w.Header().Set("X-Goog-Generation", "41")
			w.Header().Set("Content-Length", fmt.Sprint(len(archive)))
			_, _ = w.Write(archive)
			return
		}
		metadata := map[string]string{"external": "keep"}
		if meta >= 3 {
			metadata["boxlite-original"] = "0"
		}
		if r.Method == "PATCH" {
			patches++
			if q.Get("ifGenerationMatch") != "41" || q.Get("ifMetagenerationMatch") != fmt.Sprint(meta) {
				t.Errorf("missing CAS: %v", q)
			}
			if patches == 1 {
				meta++
				w.Header().Set("Content-Type", "application/json")
				http.Error(w, `{"error":{"code":412,"message":"changed"}}`, 412)
				return
			}
			var body struct {
				TemporaryHold bool
				Metadata      map[string]string
			}
			if err := json.NewDecoder(r.Body).Decode(&body); err != nil {
				t.Error(err)
			}
			if !body.TemporaryHold || body.Metadata["boxlite-original"] != "0" || body.Metadata["boxlite-cold"] != "1" || body.Metadata["external"] != "keep" {
				t.Errorf("lost retention metadata: %+v", body)
			}
			metadata = body.Metadata
			meta++
		}
		w.Header().Set("Content-Type", "application/json")
		_ = json.NewEncoder(w).Encode(map[string]any{"bucket": "bucket", "name": "capture", "generation": "41", "metageneration": fmt.Sprint(meta), "metadata": metadata, "temporaryHold": patches == 2})
	}))
	defer server.Close()
	t.Setenv("STORAGE_EMULATOR_HOST", server.URL)
	store := &GCSArchiveStore{}
	ctx := t.Context()
	uri := "gs://bucket/capture"
	if err := store.RetainCheckpoint(ctx, uri, 41, sha); err != nil {
		t.Fatal(err)
	}
	dst := filepath.Join(t.TempDir(), "stage")
	if err := os.WriteFile(dst, nil, 0600); err != nil {
		t.Fatal(err)
	}
	if err := store.FetchCheckpoint(ctx, uri, 41, sha, dst); err != nil {
		t.Fatal(err)
	}
	if err := store.RetainCheckpoint(ctx, uri, 42, sha); err == nil {
		t.Fatal("retained an unrelated object generation")
	}
	if err := store.RetainCheckpoint(ctx, uri, 41, strings.Repeat("0", 64)); err == nil {
		t.Fatal("retained the wrong archive bytes")
	}
}

func TestCheckpointColdStoreLeavesForeignHoldWithItsOwner(t *testing.T) {
	archive := []byte("original immutable bytes")
	sum := sha256.Sum256(archive)
	var patches atomic.Int32
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if !strings.HasPrefix(r.URL.Path, "/storage/v1/") {
			w.Header().Set("X-Goog-Generation", "41")
			_, _ = w.Write(archive)
			return
		}
		if r.Method == http.MethodPatch {
			patches.Add(1)
		}
		w.Header().Set("Content-Type", "application/json")
		_ = json.NewEncoder(w).Encode(map[string]any{
			"generation": "41", "metageneration": "2", "temporaryHold": true,
		})
	}))
	defer server.Close()
	t.Setenv("STORAGE_EMULATOR_HOST", server.URL)
	store := &GCSArchiveStore{}
	err := store.RetainCheckpoint(t.Context(), "gs://bucket/original", 41, hex.EncodeToString(sum[:]))
	if err == nil || patches.Load() != 0 {
		t.Fatalf("foreign hold must stay untouched: patches=%d err=%v", patches.Load(), err)
	}
}

func TestImageColdStorePinsGenerationAndValidatesExistingBytes(t *testing.T) {
	actual := []byte("materialized disk")
	sum := sha256.Sum256(actual)
	digest := hex.EncodeToString(sum[:])
	scope := strings.Repeat("a", 64)
	var mu sync.Mutex
	var data []byte
	var attrs map[string]any
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		mu.Lock()
		defer mu.Unlock()
		q := r.URL.Query()
		switch {
		case r.Method == "POST":
			if q.Get("ifGenerationMatch") != "0" {
				t.Error("missing create-only condition")
				http.Error(w, "no condition", 400)
				return
			}
			if data != nil {
				w.Header().Set("Content-Type", "application/json")
				http.Error(w, `{"error":{"code":412,"message":"exists"}}`, 412)
				return
			}
			_, params, err := mime.ParseMediaType(r.Header.Get("Content-Type"))
			if err != nil {
				t.Error(err)
				w.WriteHeader(400)
				return
			}
			parts := multipart.NewReader(r.Body, params["boundary"])
			meta, err := parts.NextPart()
			if err != nil {
				t.Error(err)
				w.WriteHeader(400)
				return
			}
			if err = json.NewDecoder(meta).Decode(&attrs); err != nil {
				t.Error(err)
				w.WriteHeader(400)
				return
			}
			p, err := parts.NextPart()
			if err != nil {
				t.Error(err)
				w.WriteHeader(400)
				return
			}
			data, err = io.ReadAll(p)
			if err != nil {
				t.Error(err)
				w.WriteHeader(400)
				return
			}
			checksum := binary.BigEndian.AppendUint32(nil, crc32.Checksum(data, crc32.MakeTable(crc32.Castagnoli)))
			attrs["size"] = fmt.Sprint(len(data))
			attrs["bucket"] = "bucket"
			attrs["generation"] = "41"
			attrs["crc32c"] = base64.StdEncoding.EncodeToString(checksum)
			if attrs["temporaryHold"] != true || attrs["metadata"].(map[string]any)["boxlite-cold"] != "1" {
				t.Error("unprotected cold blob")
			}
			w.Header().Set("Content-Type", "application/json")
			_ = json.NewEncoder(w).Encode(attrs)
		case strings.HasPrefix(r.URL.Path, "/storage/v1/") && q.Get("alt") != "media":
			w.Header().Set("Content-Type", "application/json")
			_ = json.NewEncoder(w).Encode(attrs)
		case r.Method == "GET":
			if q.Get("generation") != "41" {
				http.Error(w, "wrong generation", 404)
				return
			}
			w.Header().Set("Content-Length", fmt.Sprint(len(data)))
			w.Header().Set("X-Goog-Generation", "41")
			_, _ = w.Write(data)
		default:
			http.NotFound(w, r)
		}
	}))
	defer server.Close()
	t.Setenv("STORAGE_EMULATOR_HOST", server.URL)
	ctx := t.Context()
	store := ImageColdStore{GCS: &GCSArchiveStore{}, Prefix: "gs://bucket/cache"}
	src := filepath.Join(t.TempDir(), "disk")
	if err := os.WriteFile(src, actual, 0600); err != nil {
		t.Fatal(err)
	}
	uri, g, err := store.PutImage(ctx, scope, digest, src)
	if err != nil || g != 41 {
		t.Fatalf("put: %s %d %v", uri, g, err)
	}
	if _, g, err = store.PutImage(ctx, scope, digest, src); err != nil || g != 41 {
		t.Fatalf("repeat: %d %v", g, err)
	}
	dst := filepath.Join(t.TempDir(), "staged")
	if err = os.WriteFile(dst, nil, 0600); err != nil {
		t.Fatal(err)
	}
	if err = store.GetImage(ctx, uri, g, scope, digest, dst); err != nil {
		t.Fatal(err)
	}
	restored, err := os.ReadFile(dst)
	if err != nil || !bytes.Equal(restored, actual) {
		t.Fatalf("restored %q: %v", restored, err)
	}
	if err = store.GetImage(ctx, uri, 42, scope, digest, dst); err == nil {
		t.Fatal("substituted a different generation")
	}
	mu.Lock()
	data = bytes.Repeat([]byte{'x'}, len(data))
	mu.Unlock()
	if _, _, err = store.PutImage(ctx, scope, digest, src); err == nil {
		t.Fatal("trusted stale object metadata")
	}
}
