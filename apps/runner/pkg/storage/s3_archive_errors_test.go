// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package storage

import (
	"errors"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/minio/minio-go/v7"
)

func TestS3ArchiveInvalidEndpoints(t *testing.T) {
	for _, tc := range []struct{ endpoint, want string }{
		{"https://store.invalid:bad-port", "invalid AWS_ENDPOINT_URL"},
		{"https://-bad.host", "failed to create object store client for -bad.host"},
	} {
		store, err := NewS3ArchiveStore(S3ArchiveStoreConfig{Bucket: "archives", EndpointUrl: tc.endpoint})
		if store != nil || err == nil || !strings.Contains(err.Error(), tc.want) || errors.Unwrap(err) == nil {
			t.Errorf("endpoint %q: store=%v, err=%v; want wrapped %q", tc.endpoint, store, err, tc.want)
		}
	}
}

func TestS3ArchiveTransferErrors(t *testing.T) {
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path != "/other/key" {
			t.Errorf("unexpected object request: %s %s", r.Method, r.URL)
		}
		w.Header().Set("Content-Type", "application/xml")
		w.WriteHeader(http.StatusForbidden)
		_, _ = io.WriteString(w, `<Error><Code>AccessDenied</Code><Message>denied</Message></Error>`)
	}))
	defer server.Close()
	store, err := NewS3ArchiveStore(S3ArchiveStoreConfig{EndpointUrl: server.URL, Region: "us-east-1", Bucket: "default"})
	if err != nil {
		t.Fatal(err)
	}
	path := filepath.Join(t.TempDir(), "archive.boxlite")
	if err := os.WriteFile(path, []byte("original"), 0600); err != nil {
		t.Fatal(err)
	}
	ctx := t.Context()
	for _, op := range []struct {
		name string
		run  func(string) error
	}{
		{"upload", func(key string) error { return store.Upload(ctx, key, path) }},
		{"download", func(key string) error { return store.Download(ctx, key, path) }},
		{"remove", func(key string) error { return store.Remove(ctx, key) }},
	} {
		t.Run(op.name, func(t *testing.T) {
			if err := op.run("s3://other/"); err == nil || !strings.Contains(err.Error(), "invalid arcPath") {
				t.Fatalf("empty key: %v", err)
			}
			const location = "s3://other/key"
			err := op.run(location)
			var remote minio.ErrorResponse
			if !errors.As(err, &remote) || remote.Code != "AccessDenied" || !strings.Contains(err.Error(), "failed to "+op.name) || !strings.Contains(err.Error(), location) {
				t.Fatalf("want operation, object and wrapped access denial, got %v", err)
			}
			if data, err := os.ReadFile(path); err != nil || string(data) != "original" {
				t.Fatalf("failed transfer changed local archive: %q, %v", data, err)
			}
		})
	}
}
