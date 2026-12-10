//go:build boxlite_dev && boxlite_integration

// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package boxlite

import (
	"context"
	"os"
	"slices"
	"testing"
	"time"

	sdk "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/pkg/api/dto"
)

func TestIntegrationOutboundRecoveryAfterReturnMove(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), 3*time.Minute)
	defer cancel()
	originalMountBase := volumeMountBasePathOverride
	volumeMountBasePathOverride = t.TempDir()
	t.Cleanup(func() { volumeMountBasePathOverride = originalMountBase })
	openRunner := func() *Client {
		t.Helper()
		home, err := os.MkdirTemp("/tmp", "bx-move-")
		if err != nil {
			t.Fatal(err)
		}
		t.Cleanup(func() {
			if err := os.RemoveAll(home); err != nil {
				t.Errorf("remove test home: %v", err)
			}
		})
		client, err := NewClient(ctx, ClientConfig{HomeDir: home})
		if err != nil {
			t.Fatal(err)
		}
		t.Cleanup(func() { _ = client.Close() })
		return client
	}
	first, second := openRunner(), openRunner()
	const boxID = "outbound-return"
	importedRules := []string{"imported.example"}
	if _, _, err := first.Create(ctx, dto.CreateBoxDTO{
		Id: boxID, Image: "alpine:latest", OsUser: "root",
		CpuQuota: cpuQuota(1), MemoryQuota: 1, StorageQuota: 1,
		OutboundEnabled: boolPtr(true), OutboundAllowNet: importedRules,
		Entrypoint: []string{"sleep"}, Cmd: []string{"infinity"},
	}); err != nil {
		t.Fatal(err)
	}
	read := func(runner *Client) sdk.OutboundRecoveryStatus {
		t.Helper()
		status, err := runner.OutboundRecoveryStatus(ctx, boxID)
		if err != nil || status.BootID == "" || status.ApplicationState != sdk.OutboundConfirmed ||
			status.Observed == nil || status.Observed.ApplicationState != sdk.OutboundConfirmed ||
			status.Observed.Revision != status.Persisted.Revision ||
			status.Observed.Policy.Mode != status.Persisted.Policy.Mode ||
			!slices.Equal(status.Observed.Policy.AllowNet, status.Persisted.Policy.AllowNet) {
			t.Fatalf("unconfirmed outbound state: %+v, %v", status, err)
		}
		return status
	}
	move := func(source, target *Client) {
		t.Helper()
		if err := source.Stop(ctx, boxID, false); err != nil {
			t.Fatal(err)
		}
		archive, err := source.ExportBox(ctx, boxID, t.TempDir())
		if err != nil {
			t.Fatal(err)
		}
		if err = target.ImportBox(ctx, boxID, archive); err != nil {
			t.Fatal(err)
		}
		if err = source.Destroy(ctx, boxID); err != nil {
			t.Fatal(err)
		}
		if _, err = target.Start(ctx, boxID, nil, nil); err != nil {
			t.Fatal(err)
		}
	}

	original := read(first)
	move(first, second)
	away := read(second)
	move(second, first)
	returned := read(first)
	if returned.BootID == original.BootID || returned.BootID == away.BootID ||
		original.Persisted.Revision != "initial" || returned.Persisted.Revision != "initial" ||
		!slices.Equal(returned.Persisted.Policy.AllowNet, importedRules) {
		t.Fatalf("return move did not restore the policy on a new boot: original=%+v away=%+v returned=%+v", original, away, returned)
	}
	candidate := sdk.OutboundSnapshot{
		Revision: "fresh-after-return",
		Policy:   sdk.OutboundPolicy{Mode: sdk.NetworkModeEnabled, AllowNet: []string{"requested.example"}},
	}
	outcome, err := first.RecoverOutboundSnapshot(ctx, boxID, original.BootID, "initial", candidate)
	if err != nil || outcome != sdk.OutboundPreconditionFailed {
		t.Fatalf("prior boot recovery: %s, %v", outcome, err)
	}
	if preserved := read(first); preserved.Persisted.Revision != "initial" ||
		!slices.Equal(preserved.Persisted.Policy.AllowNet, importedRules) {
		t.Fatalf("prior boot recovery changed the imported policy: %+v", preserved)
	}
	outcome, err = first.RecoverOutboundSnapshot(ctx, boxID, returned.BootID, "initial", candidate)
	if err != nil || outcome != sdk.OutboundApplied {
		t.Fatalf("current boot recovery: %s, %v", outcome, err)
	}
	if updated := read(first); updated.Persisted.Revision != candidate.Revision ||
		!slices.Equal(updated.Persisted.Policy.AllowNet, candidate.Policy.AllowNet) {
		t.Fatalf("current boot recovery did not persist the replacement: %+v", updated)
	}
}
