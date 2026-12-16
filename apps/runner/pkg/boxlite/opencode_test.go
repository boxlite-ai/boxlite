// SPDX-License-Identifier: AGPL-3.0-only

package boxlite

import (
	"errors"
	"os"
	"path/filepath"
	"testing"

	"github.com/boxlite-ai/runner/pkg/api/dto"
	"github.com/containerd/errdefs"
)

func TestOpenCodeMount(t *testing.T) {
	must := func(err error) {
		t.Helper()
		if err != nil {
			t.Fatal(err)
		}
	}
	root := t.TempDir()
	owner := uint32(os.Getuid())
	mount, err := openCodeRelease(root, owner)
	must(err)
	if mount != "" {
		t.Fatal("unexpected bind on unprovisioned Runner")
	}

	dir := filepath.Join(root, openCodeTarget)
	release := filepath.Join(dir, "2.2.2", "linux-amd64")
	must(os.MkdirAll(release, 0o755))
	current := filepath.Join(dir, "current")
	if mount, err := openCodeRelease(root, owner); mount != "" || !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("release without current link: mount present=%t, err=%v", mount != "", err)
	}
	must(os.Symlink(release, current))
	_, err = openCodeRelease(root, owner)
	if err == nil {
		t.Fatal("accepted unsafe or incomplete installation")
	}
	for _, name := range []string{"opencode", "LICENSE", "common.sh", "setup.sh", "start.sh"} {
		must(os.WriteFile(filepath.Join(release, name), []byte(name), 0o555))
	}
	client := &Client{testAgentRoot: root}
	plan, err := client.planAgentMounts([]dto.VolumeDTO{{MountPath: agentTarget + "-data"}})
	must(err)
	if plan.bundle == "" || plan.openCode != release {
		t.Fatal("missing bind for verified release")
	}
	for _, path := range []string{"/", "/opt", "/opt/boxlite/tmp/../agents", openCodeTarget, openCodeTarget + "/setup.sh", agentTarget + "/other"} {
		_, err = client.planAgentMounts([]dto.VolumeDTO{{MountPath: path}})
		if !errors.Is(err, errdefs.ErrInvalidArgument) {
			t.Fatalf("overlap %s: got %v", path, err)
		}
	}
	_, err = openCodeRelease(root, owner+1)
	if err == nil {
		t.Fatal("accepted unsafe or incomplete installation")
	}
	must(os.Chmod(release, 0o777))
	_, err = openCodeRelease(root, owner)
	if err == nil {
		t.Fatal("accepted unsafe or incomplete installation")
	}
	must(os.Chmod(release, 0o755))
	must(os.Remove(current))
	must(os.Symlink(root, current))
	_, err = openCodeRelease(root, owner)
	if err == nil {
		t.Fatal("accepted unsafe or incomplete installation")
	}
}

func TestAgentBundlePublication(t *testing.T) {
	root := t.TempDir()
	client := &Client{testAgentRoot: root}
	dir := filepath.Join(root, openCodeTarget)
	release := filepath.Join(dir, "2.2.2", "linux-amd64")
	writeAgentFixture(t, release, "opencode", "LICENSE", "common.sh", "setup.sh", "start.sh", "private")
	if err := os.Symlink(release, filepath.Join(dir, "current")); err != nil {
		t.Fatal(err)
	}

	type result struct {
		plan agentMounts
		err  error
	}
	results := make(chan result, 8)
	for range cap(results) {
		go func() {
			plan, err := client.planAgentMounts(nil)
			results <- result{plan, err}
		}()
	}
	var original string
	for range cap(results) {
		r := <-results
		if r.err != nil || r.plan.bundle == "" || (original != "" && r.plan.bundle != original) {
			t.Errorf("inconsistent publication: %q, %v", r.plan.bundle, r.err)
		}
		original = r.plan.bundle
	}
	if t.Failed() {
		return
	}
	for _, name := range []string{"codex", "opencode/private", "opencode/current", ".boxes"} {
		if _, err := os.Lstat(filepath.Join(original, name)); !os.IsNotExist(err) {
			t.Fatalf("unexpected export %s: %v", name, err)
		}
	}

	// OS policy replaces scripts atomically, even at the same CLI version.
	pending := filepath.Join(release, "pending")
	if err := os.WriteFile(pending, []byte("new"), 0o555); err != nil {
		t.Fatal(err)
	}
	if err := os.Rename(pending, filepath.Join(release, "setup.sh")); err != nil {
		t.Fatal(err)
	}
	next, err := client.planAgentMounts(nil)
	if err != nil || next.bundle == original {
		t.Fatalf("script upgrade did not publish a new snapshot: %v", err)
	}
	for bundle, want := range map[string]string{original: "", next.bundle: "new"} {
		data, err := os.ReadFile(filepath.Join(bundle, "opencode/setup.sh"))
		if err != nil || string(data) != want {
			t.Fatalf("setup script = %q, want %q: %v", data, want, err)
		}
	}
	extra := filepath.Join(next.bundle, "extra")
	if err := os.WriteFile(extra, nil, 0o600); err != nil {
		t.Fatal(err)
	}
	if _, err := client.planAgentMounts(nil); err == nil {
		t.Fatal("accepted unexpected file in cached bundle")
	}
	if err := os.Remove(extra); err != nil {
		t.Fatal(err)
	}
	script := filepath.Join(next.bundle, "opencode/setup.sh")
	if err := os.Remove(script); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink(filepath.Join(release, "setup.sh"), script); err != nil {
		t.Fatal(err)
	}
	if _, err := client.planAgentMounts(nil); err == nil {
		t.Fatal("accepted symlink in cached bundle")
	}
}
