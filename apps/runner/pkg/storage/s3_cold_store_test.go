// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package storage

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/json"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/http/httptest"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/minio/minio-go/v7"
	"github.com/minio/minio-go/v7/pkg/credentials"
)

func TestS3ColdStoreConcurrentSourceRelease(t *testing.T) {
	fixture, err := os.ReadFile("testdata/s3-cold-refs.json")
	if err != nil {
		t.Fatal(err)
	}
	ref := ObjectVersion{"s3://archives/data", "v+1/sample"}
	disk := []byte("checkpoint")
	digest := fmt.Sprintf("%x", sha256.Sum256(disk))
	for _, deletedFirst := range []bool{false, true} {
		t.Run(fmt.Sprintf("deletedFirst=%t", deletedFirst), func(t *testing.T) {
			var mu sync.Mutex
			var registry []byte
			var etag string
			var writes, deletes int
			var injected bool
			snapshot := func() (string, int, int) { mu.Lock(); defer mu.Unlock(); return string(registry), writes, deletes }
			key := "/archives/" + refKey("data", ref.ID)
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				mu.Lock()
				defer mu.Unlock()
				switch {
				case r.URL.Path == "/archives/data" && r.Method == "GET":
					if r.URL.Query().Get("versionId") != ref.ID {
						t.Error("unpinned read")
					}
					w.Header().Set("X-Amz-Version-Id", ref.ID)
					w.Header().Set("Content-Length", fmt.Sprint(len(disk)))
					w.Header().Set("Last-Modified", time.Unix(0, 0).UTC().Format(http.TimeFormat))
					w.Header().Set("ETag", `"disk"`)
					_, _ = w.Write(disk)
				case r.URL.Path == key && r.Method == "GET":
					if registry == nil {
						w.WriteHeader(404)
						fmt.Fprint(w, "<Error><Code>NoSuchKey</Code></Error>")
						return
					}
					w.Header().Set("ETag", etag)
					w.Header().Set("Content-Length", fmt.Sprint(len(registry)))
					w.Header().Set("Last-Modified", time.Unix(0, 0).UTC().Format(http.TimeFormat))
					_, _ = w.Write(registry)
				case r.URL.Path == key && r.Method == "PUT":
					writes++
					if registry == nil && r.Header.Get("If-None-Match") != "*" {
						t.Error("unconditional create")
					}
					if deletedFirst && !injected {
						injected = true
						registry, _ = json.Marshal(s3Refs{Version: ref.ID, Revision: 1, Deleting: true})
						etag = `"terminal"`
						w.WriteHeader(412)
						fmt.Fprint(w, "<Error><Code>PreconditionFailed</Code></Error>")
						return
					}
					if registry != nil && r.Header.Get("If-Match") != etag {
						t.Error("unconditional update")
					}
					registry, _ = io.ReadAll(r.Body)
					etag = fmt.Sprintf("\"r%d\"", writes)
					w.Header().Set("ETag", etag)
				case r.URL.Path == "/archives/data" && r.Method == "DELETE":
					if r.URL.Query().Get("versionId") != ref.ID {
						t.Error("unpinned delete")
					}
					deletes++
					w.WriteHeader(204)
				default:
					t.Errorf("unexpected request %s %s", r.Method, r.URL)
					w.WriteHeader(400)
				}
			}))
			defer server.Close()
			a, err := NewS3ArchiveStore(S3ArchiveStoreConfig{EndpointUrl: server.URL, Region: "us-east-1", Bucket: "archives"})
			if err != nil {
				t.Fatal(err)
			}
			store, err := (&SchemeArchiveStore{S3: a}).ColdStore("s3://archives/cache")
			if err != nil {
				t.Fatal(err)
			}
			o := ColdObject{ObjectVersion: ref, SHA256: digest}
			_, err = store.UploadCold(t.Context(), o, "")
			record, writeCount, deleteCount := snapshot()
			if deletedFirst {
				if err == nil || strings.Contains(err.Error(), "412") || deleteCount != 0 || writeCount != 1 {
					t.Fatalf("stale cold registration: err=%v writes=%d deletes=%d", err, writeCount, deleteCount)
				}
				return
			}
			if err != nil || string(bytes.TrimSpace(fixture)) != record {
				t.Fatalf("Go reference record=%s err=%v", record, err)
			}
			err = store.DeleteSource(t.Context(), o)
			_, _, deleteCount = snapshot()
			if err != nil || deleteCount != 0 {
				t.Fatalf("source release deleted cold data: %v", err)
			}
			err = store.DeleteCold(t.Context(), o)
			_, _, deleteCount = snapshot()
			if err != nil || deleteCount != 1 {
				t.Fatalf("last release: %v", err)
			}
			err = store.DeleteCold(t.Context(), o)
			_, writeCount, _ = snapshot()
			if err != nil || writeCount != 3 {
				t.Fatalf("release retry rewrote terminal record: %v", err)
			}
		})
	}
}

// Exercise real S3 protocol semantics when the local MinIO test binary is available.
func TestS3ColdStoreVersionedBucket(t *testing.T) {
	binary, err := exec.LookPath("minio")
	if err != nil {
		t.Skip("MinIO test binary unavailable")
	}
	listener, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	addr := listener.Addr().String()
	listener.Close()
	ctx, cancel := context.WithTimeout(t.Context(), 30*time.Second)
	defer cancel()
	cmd := exec.CommandContext(ctx, binary, "server", t.TempDir(), "--address", addr, "--console-address", "127.0.0.1:0")
	cmd.Env = append(os.Environ(), "MINIO_ROOT_USER=localtest", "MINIO_ROOT_PASSWORD=local-test-password")
	if err = cmd.Start(); err != nil {
		t.Fatal(err)
	}
	defer func() { cancel(); _ = cmd.Wait() }()
	srv, err := minio.New(addr, &minio.Options{Region: "us-east-1", Creds: credentials.NewStaticV4("localtest", "local-test-password", "")})
	if err != nil {
		t.Fatal(err)
	}
	for {
		res, err := http.Get("http://" + addr + "/minio/health/ready")
		if err == nil {
			res.Body.Close()
			if res.StatusCode == 200 {
				break
			}
		}
		select {
		case <-ctx.Done():
			t.Fatal("MinIO failed to start")
		case <-time.After(50 * time.Millisecond):
		}
	}
	const bucket = "coldstore-test"
	if err = srv.MakeBucket(ctx, bucket, minio.MakeBucketOptions{}); err != nil {
		t.Fatal(err)
	}
	if err = srv.EnableVersioning(ctx, bucket); err != nil {
		t.Fatal(err)
	}
	a := &S3ArchiveStore{client: srv, bucket: bucket}
	store, err := (&SchemeArchiveStore{S3: a}).ColdStore("s3://" + bucket + "/cache")
	if err != nil {
		t.Fatal(err)
	}
	path := filepath.Join(t.TempDir(), "disk")
	data := []byte("original disk")
	digest := fmt.Sprintf("%x", sha256.Sum256(data))
	if err = os.WriteFile(path, data, 0600); err != nil {
		t.Fatal(err)
	}
	image := ColdObject{SHA256: digest, ImageScope: strings.Repeat("b", 64)}
	pinned, err := store.UploadCold(ctx, image, path)
	if err != nil {
		t.Fatal(err)
	}
	image.ObjectVersion = pinned
	again, err := store.UploadCold(ctx, image, path)
	if err != nil || again != pinned {
		t.Fatalf("reused image: %v %v", again, err)
	}
	if err = os.Truncate(path, 0); err != nil {
		t.Fatal(err)
	}
	if err = store.DownloadCold(ctx, image, path); err != nil {
		t.Fatal(err)
	}
	if got, err := os.ReadFile(path); err != nil || !bytes.Equal(got, data) {
		t.Fatalf("restored image %q: %v", got, err)
	}
	if err = store.DeleteCold(ctx, image); err != nil {
		t.Fatal(err)
	}
	if err = store.DownloadCold(ctx, image, path); err == nil {
		t.Fatal("released image remains downloadable")
	}
	const uri = "s3://" + bucket + "/archive"
	if err = os.WriteFile(path, data, 0600); err != nil {
		t.Fatal(err)
	}
	if err = a.Upload(ctx, uri, path); err != nil {
		t.Fatal(err)
	}
	id, err := a.DownloadWithVersion(ctx, uri, path)
	if err != nil || !fixedS3Version(id) {
		t.Fatalf("download version: %q %v", id, err)
	}
	checkpoint := ColdObject{ObjectVersion: ObjectVersion{uri, id}, SHA256: digest}
	if _, err = store.UploadCold(ctx, checkpoint, ""); err != nil {
		t.Fatal(err)
	}
	if _, err = srv.PutObject(ctx, bucket, "archive", strings.NewReader("new"), 3, minio.PutObjectOptions{}); err != nil {
		t.Fatal(err)
	}
	if err = store.DeleteSource(ctx, checkpoint); err != nil {
		t.Fatal(err)
	}
	if err = store.DownloadCold(ctx, checkpoint, path); err != nil {
		t.Fatal(err)
	}
	if err = store.DeleteCold(ctx, checkpoint); err != nil {
		t.Fatal(err)
	}
	if err = store.DeleteSource(ctx, checkpoint); err != nil {
		t.Fatal(err)
	}
	current, err := srv.StatObject(ctx, bucket, "archive", minio.StatObjectOptions{})
	if err != nil || current.Size != 3 || current.VersionID == id {
		t.Fatalf("replacement: %v %v", current.VersionID, err)
	}
}
