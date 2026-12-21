// SPDX-License-Identifier: AGPL-3.0-only

package boxlite

import (
	"context"
	"errors"
	"os"
	"path/filepath"
	"strings"
	"testing"

	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/pkg/api/dto"
)

func TestCodexRouting(t *testing.T) {
	const id = "codex_01950123-4567-7890-aaaa-0123456789ab"
	if !IsCodexAgent(id) {
		t.Fatal("canonical Codex ID rejected")
	}
	for _, bad := range []string{"codex_", "ses_demo", id[6:], "codex_" + id, id + "/other", strings.ReplaceAll(id, "-", ""), strings.ToUpper(id)} {
		if IsCodexAgent(bad) {
			t.Errorf("routed %q to Codex", bad)
		}
	}
}

func TestUnprovisionedCodexAllowsOptVolume(t *testing.T) {
	client := &Client{testAgentRoot: t.TempDir()}
	mount, err := client.planAgentMounts([]dto.VolumeDTO{{MountPath: "/opt"}})
	if err != nil || mount.source != "" {
		t.Fatalf("unprovisioned Runner reserved /opt: %v", err)
	}
}

func TestCodexLaunchErrorsAreSanitized(t *testing.T) {
	for _, stage := range []string{"setup", "start"} {
		box := serviceBox{id: "box", exec: func(_ context.Context, _ string, args ...string) (*boxlite.ExecResult, error) {
			if strings.HasSuffix(args[0], stage+".sh") {
				return &boxlite.ExecResult{ExitCode: 1, Stdout: "secret", Stderr: "secret"}, nil
			}
			return &boxlite.ExecResult{Stdout: "stopped"}, nil
		}}
		err := ensureCodexService(t.Context(), box)
		if !boxlite.IsInvalidState(err) || !strings.Contains(err.Error(), stage) || strings.Contains(err.Error(), "secret") {
			t.Fatalf("stage %s: %v", stage, err)
		}
	}
}

func writeAgentFixture(t *testing.T, release string, files ...string) {
	t.Helper()
	if err := os.MkdirAll(release, 0o755); err != nil {
		t.Fatal(err)
	}
	for _, name := range files {
		if err := os.MkdirAll(filepath.Dir(filepath.Join(release, name)), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(release, name), nil, 0o555); err != nil {
			t.Fatal(err)
		}
	}
}

func TestCodexSetupExecFailureStopsStartup(t *testing.T) {
	failure := errors.New("guest unavailable")
	box := serviceBox{id: "offline", exec: func(_ context.Context, _ string, args ...string) (*boxlite.ExecResult, error) {
		if args[0] != codexTarget+"/setup.sh" {
			t.Fatal("start ran after setup failed")
		}
		return nil, failure
	}}
	if err := ensureCodexService(t.Context(), box); !errors.Is(err, failure) || !strings.Contains(err.Error(), "setup") {
		t.Fatalf("lost setup error: %v", err)
	}
}
