// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

//go:build boxlite_dev && boxlite_integration && linux

package boxlite

import (
	"context"
	"encoding/json"
	"os"
	"path/filepath"
	"testing"

	sdk "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/pkg/api/dto"
	"github.com/boxlite-ai/runner/pkg/checkpoint"
	"github.com/google/uuid"
)

func TestIntegrationCompleteCreateManagedCheckpointRoundTrip(t *testing.T) {
	if os.Getenv("BOXLITE_CLOUD_SCOPE") == "" {
		t.Skip("requires a Linux Runtime with managed cloud scope")
	}
	const source = "complete-managed-checkpoint-source"
	const target = "complete-managed-checkpoint-restored"
	ctx := t.Context()
	home, err := os.MkdirTemp("", "blcp-")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = os.RemoveAll(home) })
	client := completeCreateFixture(t, home)
	defer client.Close()
	defer client.Destroy(ctx, source)
	defer client.Destroy(ctx, target)

	prepared, err := client.PrepareOutboundCreate(ctx, "create-policy",
		json.RawMessage(`{"mode":"enabled","allow_net":["example.com:443"],"deny_net":["example.com:80"]}`))
	if err != nil {
		t.Fatal(err)
	}
	request := completeCreateRequest(source, prepared)
	request.Attempt.JobID = "create-job"
	request.Attempt.ClaimID = "create-claim"
	result, err := client.CreateCompleteOutbound(ctx, source, request)
	if err != nil || result.Outcome != dto.CompleteCreateInstalled || result.Snapshot == nil {
		t.Fatalf("create did not settle: result=%+v err=%v", result, err)
	}
	if err := client.Stop(ctx, source, false); err != nil {
		t.Fatal(err)
	}
	capture, err := json.Marshal(result.Snapshot)
	if err != nil {
		t.Fatal(err)
	}
	artifacts := checkpoint.Artifacts{Root: filepath.Join(home, "work", "test-checkpoint-archives")}
	ref := checkpoint.Reference{
		CheckpointID: uuid.NewString(), ExportJobID: uuid.NewString(), SourceBoxID: source,
		ArcPath: "gs://archives/" + uuid.NewString() + ".boxlite",
	}
	store := &nativeArchiveStore{}
	archive, err := artifacts.Export(ctx, ref, func(ctx context.Context, dir string) (checkpoint.CaptureResult, error) {
		result, err := client.ExportManagedCheckpoint(ctx, source, dir, capture)
		if err == nil {
			store.data, err = os.ReadFile(result.ArchivePath)
		}
		return result, err
	})
	if err != nil {
		t.Fatalf("export after successful complete create: %v", err)
	}
	staleSnapshot := *result.Snapshot
	staleSnapshot.Revision = "stale-policy"
	staleCapture, err := json.Marshal(staleSnapshot)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := client.ExportManagedCheckpoint(ctx, source, t.TempDir(), staleCapture); !sdk.IsInvalidState(err) {
		t.Fatalf("Runtime accepted a checkpoint with a stale policy: %v", err)
	}
	if err := client.Destroy(ctx, source); err != nil {
		t.Fatal(err)
	}
	snapshot := *result.Snapshot
	snapshot.Revision = "restored-policy"
	targetPolicy, err := json.Marshal(snapshot)
	if err != nil {
		t.Fatal(err)
	}
	restore := checkpoint.RestoreRequest{
		OperationID: uuid.NewString(), Sequence: 1, Target: target, Mode: "create", Archive: archive,
		PlatformEnv: map[string]string{"BOXLITE_BOX_ID": target}, TargetOutbound: targetPolicy,
	}
	if _, err := client.RestoreManagedCheckpoint(ctx, restore, uuid.NewString(), artifacts, store, func(context.Context) error {
		return nil
	}); err != nil {
		t.Fatalf("restore after removing the source: %v", err)
	}
	if _, err := client.Start(ctx, target, nil, nil); err != nil {
		t.Fatal(err)
	}
	observed, err := client.CompleteOutboundStatus(ctx, target)
	if err != nil || observed.Observed == nil || observed.ApplicationState != sdk.OutboundConfirmed ||
		!sameCompleteCreateSnapshot(snapshot, observed.Persisted) ||
		!sameCompleteCreateSnapshot(snapshot, observed.Observed.Snapshot) {
		t.Fatalf("restored Runtime did not confirm the expected policy: status=%+v err=%v", observed, err)
	}
}
