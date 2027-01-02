//go:build boxlite_dev

// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package backend

import (
	"context"
	"errors"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/boxlite-ai/runner/internal/testutil"
	"github.com/boxlite-ai/runner/pkg/api/dto"
	"github.com/boxlite-ai/runner/pkg/checkpoint"
	"github.com/boxlite-ai/runner/pkg/models/enums"
	"github.com/containerd/errdefs"
)

func TestRunnerClientAdapterLifecycle(t *testing.T) {
	ctx := t.Context()
	client := testutil.NewLocalClient(t)
	t.Cleanup(func() { _ = client.Close() })
	a := NewBoxliteAdapter(client)
	if a.BoxliteClient() != client {
		t.Fatal("adapter lost the runtime client")
	}
	if err := a.Ping(ctx); err != nil {
		t.Fatal(err)
	}
	const id = "adapter-import"
	if exists, err := a.BoxExists(ctx, id); exists || err != nil {
		t.Fatalf("before import: exists=%t, %v", exists, err)
	}
	image := "example.invalid/app@sha256:" + strings.Repeat("a", 64)
	if err := client.ImportBox(ctx, id, writeStoppedBoxArchive(t, image)); err != nil {
		t.Fatal(err)
	}
	if exists, err := a.BoxExists(ctx, id); !exists || err != nil {
		t.Fatalf("after import: exists=%t, %v", exists, err)
	}
	if err := a.RecoverBox(ctx, id, dto.RecoverBoxDTO{}); !errdefs.IsInvalidArgument(err) {
		t.Errorf("recovery without outbound policy = %v", err)
	}
	if err := a.UpdateNetworkSettings(ctx, id, dto.UpdateNetworkSettingsDTO{}); !errdefs.IsNotImplemented(err) {
		t.Errorf("legacy policy update = %v", err)
	}
	cancelled, cancel := context.WithCancel(ctx)
	cancel()
	if version, err := a.Start(cancelled, id, dto.StartBoxOptions{}); !errors.Is(err, context.Canceled) || version != "" {
		t.Fatalf("cancelled start = %q, %v", version, err)
	}
	if err := a.Stop(cancelled, id, true); !errors.Is(err, context.Canceled) {
		t.Errorf("cancelled stop = %v", err)
	}
	if err := a.Destroy(cancelled, id); !errors.Is(err, context.Canceled) {
		t.Errorf("cancelled destroy = %v", err)
	}
	if info, err := a.GetBoxInfo(ctx, id); err != nil || info.BoxState != enums.BoxStateStopped {
		t.Fatalf("rejected operations changed the imported box: %+v, %v", info, err)
	}
	dest := t.TempDir()
	capture, err := a.ExportCheckpoint(ctx, id, dest, checkpoint.KindDisk)
	if err != nil || filepath.Dir(capture.ArchivePath) != dest || capture.SourceNativeID == "" {
		t.Fatalf("ExportCheckpoint = %+v, %v", capture, err)
	}
	if stat, err := os.Stat(capture.ArchivePath); err != nil || stat.Size() == 0 {
		t.Fatalf("exported archive = %v, %v", stat, err)
	}
	if check, err := a.MigrationSource(ctx, id, nil); err == nil || check.PinnedImage != "" || check.AgentMounts != "" {
		t.Fatalf("running preflight accepted a stopped source: %+v %v", check, err)
	}
	migration, err := a.ExportMigration(ctx, id, t.TempDir(), nil)
	if err != nil || migration.SourceNativeID != capture.SourceNativeID || migration.PinnedImage != image || migration.RequiresAgents {
		t.Fatalf("migration did not capture the same stopped disk: %+v, %v", migration, err)
	}
	if err := a.RetireCheckpointTarget(ctx, id); err != nil {
		t.Fatal(err)
	}
	result, err := a.RestoreCheckpoint(ctx, checkpoint.RestoreRequest{Target: id}, "", checkpoint.Artifacts{}, nil)
	if err == nil || !strings.Contains(err.Error(), "invalid checkpoint operation identity") || result != (checkpoint.RestoreResult{}) {
		t.Fatalf("invalid restore = %+v, %v", result, err)
	}
	skip := true
	created, version, err := a.Create(ctx, dto.CreateBoxDTO{Id: "adapter-new", Image: "alpine", OutboundEnabled: new(bool), SkipStart: &skip})
	if err != nil || created == "" || version != "boxlite" {
		t.Fatalf("Create = %q, %q, %v", created, version, err)
	}
	if info, err := a.GetBoxInfo(ctx, "adapter-new"); err != nil || info.BoxState != enums.BoxStateCreating {
		t.Fatalf("unstarted box = %+v, %v", info, err)
	}
}
