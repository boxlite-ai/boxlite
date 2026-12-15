//go:build boxlite_dev

// SPDX-License-Identifier: AGPL-3.0-only

package boxlite

import (
	"context"
	"errors"
	"os"
	"path/filepath"
	"strings"
	"syscall"
	"testing"

	sdk "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/pkg/api/dto"
	"github.com/containerd/errdefs"
)

func provisionedClient(t *testing.T) (*Client, string) {
	t.Helper()
	client, err := NewClient(t.Context(), ClientConfig{HomeDir: t.TempDir()})
	if err != nil {
		skipOrFailRuntimeStart(t, err)
	}
	t.Cleanup(func() { client.Close() })
	root := t.TempDir()
	client.testAgentRoot = root
	dir := filepath.Join(root, codexTarget)
	release := filepath.Join(dir, codexRelease+"-"+strings.Repeat("b", 64))
	if err := os.MkdirAll(release, 0o755); err != nil {
		t.Fatal(err)
	}
	for _, name := range []string{"codex", "NOTICE", "LICENSE", "common.sh", "setup.sh", "start.sh"} {
		if err := os.WriteFile(filepath.Join(release, name), []byte("fixture"), 0o755); err != nil {
			t.Fatal(err)
		}
	}
	if err := os.Symlink(release, filepath.Join(dir, "current")); err != nil {
		t.Fatal(err)
	}
	return client, release
}

func TestCodexRecoveryConflictKeepsOriginalBox(t *testing.T) {
	client, _ := provisionedClient(t)
	ctx := t.Context()
	const name = "before-provisioning"
	old, err := client.runtime.Create(ctx, "alpine:latest", sdk.WithName(name), sdk.WithAutoRemove(false),
		sdk.WithBindMountReadOnly(t.TempDir(), codexTarget))
	if err != nil {
		t.Fatal(err)
	}
	defer old.Close()
	base := t.TempDir()
	useVolumeMountBasePath(t, base)
	if err := os.MkdirAll(filepath.Join(base, volumeMountPrefix+"vol-1"), 0o755); err != nil {
		t.Fatal(err)
	}
	client.testProbeRunner = func(context.Context, string) (bool, error) { return true, nil }
	enabled := true
	err = client.RecoverBox(ctx, name, dto.RecoverBoxDTO{
		OutboundEnabled: &enabled, OsUser: "root",
		Volumes: []dto.VolumeDTO{{VolumeId: "vol-1", MountPath: codexTarget}},
	})
	if !errdefs.IsInvalidArgument(err) || !strings.Contains(err.Error(), "reserved agent") {
		t.Fatalf("expected Codex path conflict, got %v", err)
	}
	if info, err := client.runtime.GetInfo(ctx, name); err != nil || info == nil || info.ID != old.ID() {
		t.Fatalf("recovery discarded original Box: %v", err)
	}
}

func TestCodexReceiptFailureRollsBackBeforeReplay(t *testing.T) {
	client, release := provisionedClient(t)
	ctx := t.Context()
	enabled, skip := true, true
	req := dto.CreateBoxDTO{Id: "receipt-retry", Image: "alpine:latest", OutboundEnabled: &enabled, SkipStart: &skip}
	blocker := filepath.Dir(codexReceipt(client.testAgentRoot, "unused"))
	if err := os.WriteFile(blocker, nil, 0o600); err != nil {
		t.Fatal(err)
	}
	if _, _, err := client.Create(ctx, req); !errors.Is(err, syscall.ENOTDIR) {
		t.Fatalf("creation must reject an unwritable receipt directory, got %v", err)
	}
	if info, err := client.runtime.GetInfo(ctx, req.Id); !sdk.IsNotFound(err) || info != nil {
		t.Fatalf("unusable Box survived rollback: %v, %v", info, err)
	}
	if err := os.Remove(blocker); err != nil {
		t.Fatal(err)
	}
	id, _, err := client.Create(ctx, req)
	if err != nil {
		t.Fatal(err)
	}
	if data, err := os.ReadFile(codexReceipt(client.testAgentRoot, id)); err != nil || string(data) != release {
		t.Fatalf("retry missing trusted receipt: %q, %v", data, err)
	}
	if replay, _, err := client.Create(ctx, req); err != nil || replay != id {
		t.Fatalf("replay lost the receipted Box: %q, %v", replay, err)
	}
}

func TestCodexReceiptFailedRemovalBlocksReplay(t *testing.T) {
	client, _ := provisionedClient(t)
	ctx := t.Context()
	skip := true
	req := dto.CreateBoxDTO{Id: "receipt-orphan", Image: "alpine:latest", OutboundEnabled: &skip, SkipStart: &skip}
	blocker := filepath.Dir(codexReceipt(client.testAgentRoot, "unused"))
	if err := os.WriteFile(blocker, nil, 0o600); err != nil {
		t.Fatal(err)
	}
	removeFailure := errors.New("cannot remove Box")
	client.testRemoveNewBox = func(context.Context, string) error { return removeFailure }
	if _, _, err := client.Create(ctx, req); !errors.Is(err, removeFailure) {
		t.Fatalf("expected rollback failure, got %v", err)
	}
	client.testRemoveNewBox = nil
	if err := os.Remove(blocker); err != nil {
		t.Fatal(err)
	}
	info, err := client.runtime.GetInfo(ctx, req.Id)
	if err != nil {
		t.Fatal(err)
	}
	for _, existing := range []bool{false, true} {
		req.RequireExisting = existing
		if _, _, err := client.Create(ctx, req); !sdk.IsInvalidState(err) {
			t.Fatalf("replay adopted unreceipted Box (requireExisting=%t): %v", existing, err)
		}
		if _, err := os.Stat(codexReceipt(client.testAgentRoot, info.ID)); !os.IsNotExist(err) {
			t.Fatalf("replay must not issue a receipt: %v", err)
		}
	}
}

func TestCodexRecoveryPreservesBoxOnReceiptFailure(t *testing.T) {
	useVolumeMountBasePath(t, t.TempDir())
	client, _ := provisionedClient(t)
	ctx := t.Context()
	const name = "receipt-recovery"
	old, err := client.runtime.Create(ctx, "alpine:latest", sdk.WithName(name), sdk.WithAutoRemove(false))
	if err != nil {
		t.Fatal(err)
	}
	defer old.Close()
	blocker := filepath.Dir(codexReceipt(client.testAgentRoot, old.ID()))
	if err := os.WriteFile(blocker, nil, 0o600); err != nil {
		t.Fatal(err)
	}
	enabled := true
	err = client.RecoverBox(ctx, name, dto.RecoverBoxDTO{OutboundEnabled: &enabled, OsUser: "root"})
	if err == nil {
		t.Fatal("recovery accepted unusable receipt storage")
	}
	if info, err := client.runtime.GetInfo(ctx, name); err != nil || info == nil || info.ID != old.ID() {
		t.Fatalf("recovery lost original Box %s: %v, %v", old.ID(), info, err)
	}
}

func TestCodexDestroyRemovesNativeReceipt(t *testing.T) {
	useVolumeMountBasePath(t, t.TempDir())
	client, _ := provisionedClient(t)
	ctx := t.Context()
	enabled, skip := true, true
	const name = "receipt-destroy"
	id, _, err := client.Create(ctx, dto.CreateBoxDTO{Id: name, Image: "alpine:latest", OutboundEnabled: &enabled, SkipStart: &skip})
	if err != nil {
		t.Fatal(err)
	}
	path := codexReceipt(client.testAgentRoot, id)
	if _, err := os.Stat(path); err != nil || id == name {
		t.Fatalf("missing distinct native receipt: %s, %v", id, err)
	}
	if err := client.Destroy(ctx, name); err != nil {
		t.Fatal(err)
	}
	if _, err := os.Stat(path); !os.IsNotExist(err) {
		t.Fatalf("native receipt survived destroy: %v", err)
	}
	if err := client.Destroy(ctx, name); err != nil {
		t.Fatalf("repeat destroy: %v", err)
	}
}
