// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package boxlite

import (
	"encoding/json"
	"errors"
	"io"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"

	sdk "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/pkg/checkpoint"
)

func TestManagedCapturePassesCompleteCreateJournalToRuntime(t *testing.T) {
	const source = "managed-source"
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		_, _ = io.WriteString(w, `{"box_id":"managed-source","name":"managed-source","status":"stopped","image":"alpine@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","cpus":1,"memory_mib":128,"created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-01T00:00:00Z"}`)
	}))
	defer server.Close()
	runtime, err := sdk.NewRest(sdk.BoxliteRestOptions{URL: server.URL})
	if err != nil {
		t.Fatal(err)
	}
	client := &Client{runtime: runtime, homeDir: t.TempDir(), logger: slog.Default(), boxes: make(map[string]*sdk.Box)}
	defer client.Close()
	ctx := t.Context()
	capture := json.RawMessage(`{"revision":"capture","admission":"extended_ipv4","policy":{"mode":"enabled","allow_net":[],"deny_net":[]}}`)
	lease, err := client.checkpointOperations().Lock(ctx, source)
	if err != nil {
		t.Fatal(err)
	}
	owner := checkpoint.CompleteCreateOwner{Incarnation: source, AttemptID: "attempt", Generation: 1, Fingerprint: strings.Repeat("a", 64)}
	if err := lease.ReserveCompleteCreate(owner); err != nil {
		lease.Close()
		t.Fatal(err)
	}
	if err := lease.Close(); err != nil {
		t.Fatal(err)
	}
	if _, err := client.ExportManagedCheckpoint(ctx, source, t.TempDir(), capture); !errors.Is(err, checkpoint.ErrCompleteCreateConflict) {
		t.Fatalf("managed export must reject a reserved create: %v", err)
	}
	lease, err = client.checkpointOperations().Lock(ctx, source)
	if err != nil {
		t.Fatal(err)
	}
	if err := lease.BeginCompleteProvisioning(owner); err != nil {
		lease.Close()
		t.Fatal(err)
	}
	if err := lease.Close(); err != nil {
		t.Fatal(err)
	}

	_, err = client.ExportCheckpoint(ctx, source, t.TempDir(), checkpoint.KindDisk)
	if !errors.Is(err, checkpoint.ErrCompleteCreateConflict) {
		t.Fatalf("legacy export must retain the creator exclusion: %v", err)
	}
	_, err = client.ExportManagedCheckpoint(ctx, source, t.TempDir(), capture)
	if err == nil || !strings.Contains(err.Error(), "managed checkpoint export requires a local Runtime") {
		t.Fatalf("managed capture must let the Runtime validate the source: got %v", err)
	}
}
