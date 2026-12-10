// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package boxlite

import (
	"context"
	"encoding/json"
	"io"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"testing"

	sdk "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/containerd/errdefs"

	"github.com/boxlite-ai/runner/pkg/common"
)

// The control plane assigned this runner a box it no longer holds. That is the
// platform's failure: the lookup is answered as a missing resource, and the
// job is reported under the code that makes the next request a 503.
func TestStartReportsAMissingBoxAsThePlatformsFailure(t *testing.T) {
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		w.WriteHeader(http.StatusNotFound)
		_, _ = io.WriteString(w, `{"error":{"message":"no such box","code":"not_found"}}`)
	}))
	defer server.Close()
	runtime, err := sdk.NewRest(sdk.BoxliteRestOptions{URL: server.URL})
	if err != nil {
		t.Fatal(err)
	}
	client := &Client{
		runtime: runtime,
		homeDir: t.TempDir(),
		logger:  slog.New(slog.NewTextHandler(io.Discard, nil)),
		boxes:   make(map[string]*sdk.Box),
	}
	defer client.Close()

	_, startErr := client.Start(context.Background(), "missingbox123", nil, nil)
	if startErr == nil {
		t.Fatal("Start of a box the runner does not hold succeeded")
	}
	if !errdefs.IsNotFound(startErr) {
		t.Fatalf("the lookup is not answered as a missing resource: %v", startErr)
	}

	var report map[string]any
	if err := json.Unmarshal([]byte(common.FormatRecoverableError(startErr).Error()), &report); err != nil {
		t.Fatalf("the failed job is not reported in the control plane's envelope: %v (%v)", err, startErr)
	}
	if report["code"] != "engine_unavailable" || report["recoverable"] != false {
		t.Fatalf("report = %v, want code engine_unavailable and recoverable false", report)
	}
}
