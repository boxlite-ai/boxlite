// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package boxlite

import (
	"context"
	"encoding/json"
	"io"
	"net/http"
	"sync/atomic"
	"testing"

	"github.com/containerd/errdefs"

	"github.com/boxlite-ai/runner/pkg/common"
)

func TestCachedBoxMissing(t *testing.T) {
	var missing atomic.Bool
	client := checkpointRESTClient(t, func(w http.ResponseWriter, _ *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		if missing.Load() {
			w.WriteHeader(http.StatusNotFound)
			_, _ = io.WriteString(w, `{"error":{"message":"no such box","code":"not_found"}}`)
			return
		}
		_, _ = io.WriteString(w, checkpointWireBox("box123", "box123", "running", "alpine"))
	})
	if _, err := client.getOrFetchBox(t.Context(), "box123"); err != nil {
		t.Fatal(err)
	}
	missing.Store(true)
	_, err := client.getOrFetchBox(t.Context(), "box123")
	if !errdefs.IsNotFound(err) || common.FailureCode(err) != common.CodeEngineUnavailable {
		t.Fatalf("cached Box disappeared without a platform failure: %v", err)
	}
	client.mu.RLock()
	_, stillCached := client.boxes["box123"]
	client.mu.RUnlock()
	if !stillCached {
		t.Fatal("failed Info evicted the cached handle")
	}
	var report map[string]any
	if err := json.Unmarshal([]byte(common.FormatRecoverableError(err).Error()), &report); err != nil {
		t.Fatalf("missing cached Box report is not valid JSON: %v", err)
	}
	if report["code"] != "engine_unavailable" || report["recoverable"] != nil {
		t.Fatalf("report = %v, want code engine_unavailable without a recovery marker", report)
	}
}

// The control plane assigned this runner a box it no longer holds. That is the
// platform's failure: the lookup is answered as a missing resource, and the
// job is reported under the code that makes the next request a 503.
func TestStartReportsAMissingBoxAsThePlatformsFailure(t *testing.T) {
	client := checkpointRESTClient(t, func(w http.ResponseWriter, _ *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		w.WriteHeader(http.StatusNotFound)
		_, _ = io.WriteString(w, `{"error":{"message":"no such box","code":"not_found"}}`)
	})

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
	if report["code"] != "engine_unavailable" || report["recoverable"] != nil {
		t.Fatalf("report = %v, want code engine_unavailable without a recovery marker", report)
	}
}
