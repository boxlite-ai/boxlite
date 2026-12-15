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
	"github.com/containerd/errdefs"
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
	mount, err := codexMount(t.TempDir(), uint32(os.Getuid()), []dto.VolumeDTO{{MountPath: "/opt"}})
	if err != nil || mount != "" {
		t.Fatalf("unprovisioned Runner reserved /opt: %v", err)
	}
}

func TestCodexReceiptProbeDoesNotAuthorizeBoxes(t *testing.T) {
	root := t.TempDir()
	mounts := agentMounts{root: root, owner: uint32(os.Getuid())}
	dir := codexReceiptDir(root)
	if err := mounts.preflightCodexReceipt(); err != nil {
		t.Fatal(err)
	}
	if _, err := os.Stat(dir); !os.IsNotExist(err) {
		t.Fatalf("unprovisioned recovery touched receipt storage: %v", err)
	}
	mounts.codex = "release"
	if err := mounts.preflightCodexReceipt(); err != nil {
		t.Fatal(err)
	}
	if files, err := os.ReadDir(dir); err != nil || len(files) != 0 {
		t.Fatalf("probe left files: %v, %v", files, err)
	}
	if err := os.Chmod(dir, 0o777); err != nil {
		t.Fatal(err)
	}
	if err := mounts.preflightCodexReceipt(); err == nil {
		t.Fatal("unsafe receipt directory passed recovery preflight")
	}
}

func TestCodexMountAndPreparation(t *testing.T) {
	must := func(err error) {
		t.Helper()
		if err != nil {
			t.Fatal(err)
		}
	}
	root := t.TempDir()
	owner := uint32(os.Getuid())
	dir := filepath.Join(root, codexTarget)
	release := filepath.Join(dir, codexRelease+"-"+strings.Repeat("a", 64))
	check := func(want bool) {
		t.Helper()
		mount, err := codexMount(root, owner, nil)
		must(err)
		if (mount != "") != want || (want && mount != release) {
			t.Fatalf("bind=%q, want present=%t", mount, want)
		}
	}
	check(false)
	must(os.MkdirAll(release, 0o755))
	must(os.Symlink(release, filepath.Join(dir, "current")))
	check(false)
	for _, name := range []string{"codex", "LICENSE", "common.sh", "setup.sh", "start.sh"} {
		must(os.WriteFile(filepath.Join(release, name), []byte("fixture"), 0o555))
	}
	check(false) // A release must include both distribution notices.
	must(os.WriteFile(filepath.Join(release, "NOTICE"), []byte("fixture"), 0o444))
	check(true)
	for _, path := range []string{"/", "/opt/boxlite", codexTarget, codexTarget + "/setup.sh", "/opt/x/../boxlite/agents"} {
		_, err := codexMount(root, owner, []dto.VolumeDTO{{MountPath: path}})
		if !errors.Is(err, errdefs.ErrInvalidArgument) {
			t.Fatalf("accepted volume at %s: %v", path, err)
		}
	}

	var calls []string
	box := serviceBox{id: "one", exec: func(_ context.Context, cmd string, args ...string) (*boxlite.ExecResult, error) {
		if cmd != "sh" || len(args) != 1 {
			t.Fatalf("unexpected launch: %s %v", cmd, args)
		}
		calls = append(calls, args[0])
		if len(calls) == 1 {
			return &boxlite.ExecResult{Stdout: "stopped\n"}, nil
		}
		return &boxlite.ExecResult{Stdout: "live\n"}, nil
	}}
	prepare := func() error { return prepareCodex(t.Context(), box, root, owner) }
	// The release appeared after this Box was created. Even valid scripts on
	// the host and another Box's receipt must not authorize guest execution.
	must(recordCodexMount(root, "other", release))
	if !boxlite.IsInvalidState(prepare()) || len(calls) != 0 {
		t.Fatal("ran a guest script without a Box-specific receipt")
	}
	must(recordCodexMount(root, box.id, release))
	must(prepare())
	// After a rollout the old Box must still resolve its original bind.
	must(os.Remove(filepath.Join(dir, "current")))
	check(false)
	must(prepare())
	must(os.Symlink(release, filepath.Join(dir, "current")))
	want := codexTarget + "/setup.sh," + codexTarget + "/start.sh," + codexTarget + "/setup.sh"
	if strings.Join(calls, ",") != want {
		t.Fatalf("unexpected launch sequence: %v", calls)
	}
	must(os.Chmod(filepath.Join(release, "setup.sh"), 0o777))
	check(false)
	if !boxlite.IsInvalidState(prepare()) || len(calls) != 3 {
		t.Fatal("unsafe release reached Exec")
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
