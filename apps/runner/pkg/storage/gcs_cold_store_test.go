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

func TestGCSColdStoreRejectsInvalidImagePrefixes(t *testing.T) {
	for _, prefix := range []string{"http://bucket/cache", "gs:///cache", "gs://bucket/../cache", "gs://user@bucket/cache", "gs://bucket/cache?token=1"} {
		if _, err := (&SchemeArchiveStore{GCS: &GCSArchiveStore{}}).ColdStore(prefix); err == nil {
			t.Errorf("accepted prefix %q", prefix)
		}
	}
	if _, err := (&SchemeArchiveStore{GCS: &GCSArchiveStore{}}).ColdStore("gs://bucket/cache"); err != nil {
		t.Fatal(err)
	}
}

func TestGCSColdStoreCheckpointHoldSurvivesMetadataConflictAndRejectsOtherGenerations(t *testing.T) {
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
	store := &gcsColdStore{objects: &GCSArchiveStore{}}
	ctx := t.Context()
	uri := "gs://bucket/capture"
	if err := store.retainCheckpoint(ctx, ObjectVersion{uri, "41"}, sha); err != nil {
		t.Fatal(err)
	}
	dst := filepath.Join(t.TempDir(), "stage")
	if err := os.WriteFile(dst, nil, 0600); err != nil {
		t.Fatal(err)
	}
	if err := store.download(ctx, ObjectVersion{uri, "41"}, sha, dst); err != nil {
		t.Fatal(err)
	}
	if err := store.retainCheckpoint(ctx, ObjectVersion{uri, "42"}, sha); err == nil {
		t.Fatal("retained an unrelated object generation")
	}
	if err := store.retainCheckpoint(ctx, ObjectVersion{uri, "41"}, strings.Repeat("0", 64)); err == nil {
		t.Fatal("retained the wrong archive bytes")
	}
}

func TestGCSColdStoreCheckpointLeavesForeignHoldWithItsOwner(t *testing.T) {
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
	store := &gcsColdStore{objects: &GCSArchiveStore{}}
	err := store.retainCheckpoint(t.Context(), ObjectVersion{"gs://bucket/original", "41"}, hex.EncodeToString(sum[:]))
	if err == nil || patches.Load() != 0 {
		t.Fatalf("foreign hold must stay untouched: patches=%d err=%v", patches.Load(), err)
	}
}

func TestGCSColdStoreImagePinsGenerationAndValidatesExistingBytes(t *testing.T) {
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
	store, err := (&SchemeArchiveStore{GCS: &GCSArchiveStore{}}).ColdStore("gs://bucket/cache")
	if err != nil {
		t.Fatal(err)
	}
	image := ColdObject{ImageScope: scope, SHA256: digest}
	src := filepath.Join(t.TempDir(), "disk")
	if err := os.WriteFile(src, actual, 0600); err != nil {
		t.Fatal(err)
	}
	ref, err := store.UploadCold(ctx, image, src)
	if err != nil || ref.ID != "41" {
		t.Fatalf("put: %+v %v", ref, err)
	}
	if ref, err = store.UploadCold(ctx, image, src); err != nil || ref.ID != "41" {
		t.Fatalf("repeat: %+v %v", ref, err)
	}
	dst := filepath.Join(t.TempDir(), "staged")
	if err = os.WriteFile(dst, nil, 0600); err != nil {
		t.Fatal(err)
	}
	image.ObjectVersion = ref
	if err = store.DownloadCold(ctx, image, dst); err != nil {
		t.Fatal(err)
	}
	restored, err := os.ReadFile(dst)
	if err != nil || !bytes.Equal(restored, actual) {
		t.Fatalf("restored %q: %v", restored, err)
	}
	image.ID = "42"
	if err = store.DownloadCold(ctx, image, dst); err == nil {
		t.Fatal("substituted a different generation")
	}
	mu.Lock()
	data = bytes.Repeat([]byte{'x'}, len(data))
	mu.Unlock()
	if _, err = store.UploadCold(ctx, image, src); err == nil {
		t.Fatal("trusted stale object metadata")
	}
}

func TestGCSColdStoreReleasePreservesSourceAndGuardsFinalDelete(t *testing.T) {
	var mu sync.Mutex
	metadata := map[string]string{"boxlite-original": "1", "boxlite-cold": "1", "owner": "test"}
	epoch := 1
	held := true
	deleted := false
	conflict := true
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		mu.Lock()
		defer mu.Unlock()
		w.Header().Set("Content-Type", "application/json")
		if deleted {
			w.WriteHeader(404)
			fmt.Fprint(w, `{"error":{"code":404}}`)
			return
		}
		if r.Method != "GET" {
			if r.URL.Query().Get("ifGenerationMatch") != "41" || r.URL.Query().Get("ifMetagenerationMatch") != fmt.Sprint(epoch) {
				t.Error("mutation did not check both versions")
			}
			if conflict {
				conflict = false
				epoch++
				w.WriteHeader(412)
				fmt.Fprint(w, `{"error":{"code":412}}`)
				return
			}
		}
		switch r.Method {
		case http.MethodPatch:
			var update struct {
				Metadata map[string]string `json:"metadata"`
				Hold     bool              `json:"temporaryHold"`
			}
			if err := json.NewDecoder(r.Body).Decode(&update); err != nil {
				t.Error(err)
			}
			metadata = update.Metadata
			held = update.Hold
			epoch++
		case http.MethodDelete:
			if held || metadata["boxlite-deleting"] != "1" || metadata["owner"] != "test" {
				t.Error("deleted without marking final release")
			}
			deleted = true
			w.WriteHeader(204)
			return
		}
		_ = json.NewEncoder(w).Encode(map[string]any{"generation": "41", "metageneration": fmt.Sprint(epoch), "metadata": metadata, "temporaryHold": held})
	}))
	defer server.Close()
	t.Setenv("STORAGE_EMULATOR_HOST", server.URL)
	store, err := (&SchemeArchiveStore{GCS: &GCSArchiveStore{}}).ColdStore("gs://bucket/cache")
	if err != nil {
		t.Fatal(err)
	}
	ref := ColdObject{ObjectVersion: ObjectVersion{"gs://bucket/capture", "41"}, SHA256: strings.Repeat("a", 64)}
	if err = store.DeleteCold(t.Context(), ref); err != nil {
		t.Fatal(err)
	}
	mu.Lock()
	if deleted || held || metadata["boxlite-original"] != "1" || metadata["boxlite-cold"] != "0" {
		t.Error("deleting cold did not preserve source")
	}
	mu.Unlock()
	if err = store.DeleteSource(t.Context(), ref); err != nil {
		t.Fatal(err)
	}
	if err = store.DeleteSource(t.Context(), ref); err != nil {
		t.Fatal(err)
	}
	mu.Lock()
	defer mu.Unlock()
	if !deleted {
		t.Fatal("last release did not delete data")
	}
}
