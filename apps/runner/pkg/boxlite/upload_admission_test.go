// SPDX-License-Identifier: AGPL-3.0-only

package boxlite

import (
	"context"
	"io"
	"net/http"
	"testing"

	sdk "github.com/boxlite-ai/boxlite/sdks/go"
)

func TestUploadAdmissionMissingBox(t *testing.T) {
	c := checkpointRESTClient(t, http.NotFound)
	box, live, err := c.PrepareFileUpload(t.Context(), "missing")
	if !sdk.IsNotFound(err) || box != nil || live != nil || len(c.uploadCancels) != 0 {
		t.Fatalf("missing box: box=%p, live=%v, err=%v, uploads=%d", box, live, err, len(c.uploadCancels))
	}
}

func TestUploadAdmissionClosesDuringFetch(t *testing.T) {
	c := &Client{homeDir: t.TempDir()}
	c.uploadBoxFetcher = func(context.Context, string) (*sdk.Box, error) {
		c.mu.Lock()
		defer c.mu.Unlock()
		c.closeUploadAdmissionsLocked()
		return &sdk.Box{}, nil
	}
	box, live, err := c.PrepareFileUpload(t.Context(), "box-1")
	if !sdk.IsStopped(err) || box != nil || live != nil || len(c.uploadCancels) != 0 {
		t.Fatalf("shutdown during fetch: box=%p, live=%v, err=%v, uploads=%d", box, live, err, len(c.uploadCancels))
	}
}

func TestUploadAdmissionResolvesExistingContext(t *testing.T) {
	c := checkpointRESTClient(t, func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		_, _ = io.WriteString(w, checkpointWireBox("native-1", "box-1", "running", "alpine:latest"))
	})
	live, cancel := context.WithCancel(t.Context())
	defer cancel()
	c.uploadCancels = map[string]*uploadCancel{"box-1": {ctx: live, cancel: cancel}}
	box, reused, err := c.PrepareFileUpload(t.Context(), "box-1")
	if err != nil || box == nil || reused != live || live.Err() != nil {
		t.Fatalf("expected to reuse live upload: box=%p, ctx=%v, err=%v", box, reused, err)
	}
	if got := c.uploadCancels["box-1"].nativeID; got != "native-1" {
		t.Fatalf("upload native ID = %q, want native-1", got)
	}
}
