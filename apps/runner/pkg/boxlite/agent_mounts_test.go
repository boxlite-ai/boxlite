//go:build boxlite_dev

// SPDX-License-Identifier: AGPL-3.0-only

package boxlite

import (
	"context"
	"os"
	"path/filepath"
	"strings"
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
	writeAgentFixture(t, dir, codexFiles...)
	return client, dir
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

func TestManagedIntentDoesNotAuthorizeStoppedOrUserMount(t *testing.T) {
	client, _ := provisionedClient(t)
	for _, managed := range []bool{false, true} {
		opt := sdk.WithBindMountReadOnly(t.TempDir(), agentTarget)
		if managed {
			opt = sdk.WithRunnerAgents()
		}
		box, err := client.runtime.Create(t.Context(), "alpine:latest", opt)
		if err != nil {
			t.Fatal(err)
		}
		defer box.Close()
		if intent, verified := box.RunnerAgentMount(); intent != managed || verified {
			t.Fatalf("managed=%t: intent=%t verified=%t", managed, intent, verified)
		}
		if err := PrepareCodex(t.Context(), box); !sdk.IsInvalidState(err) {
			t.Fatalf("stopped box authorized: %v", err)
		}
	}
}
