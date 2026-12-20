// SPDX-License-Identifier: AGPL-3.0-only

package boxlite

import (
	"errors"
	"os"
	"path/filepath"
	"syscall"
	"testing"
)

func installOpenCodeFixture(t *testing.T, root string) string {
	t.Helper()
	dir := filepath.Join(root, openCodeTarget)
	writeAgentFixture(t, dir, "opencode")
	return dir
}

func TestDirectInstallationAllowsPackageChanges(t *testing.T) {
	c := &Client{testAgentRoot: t.TempDir()}
	root := filepath.Join(c.testAgentRoot, agentTarget)
	writeAgentFixture(t, filepath.Join(root, "codex"), "bin/codex", "resources/new-helper")
	writeAgentFixture(t, filepath.Join(root, "another-agent"), "bin/cli")
	plan, err := c.planAgentMounts(nil)
	if err != nil || plan.source != root || plan.openCode {
		t.Fatalf("unexpected directory bind: %+v, %v", plan, err)
	}
}

func TestDirectInstallationPreservesBundles(t *testing.T) {
	c := &Client{testAgentRoot: t.TempDir()}
	root := filepath.Dir(installOpenCodeFixture(t, c.testAgentRoot))
	snapshot := filepath.Join(root, ".bundles", "abc123", "opencode")
	writeAgentFixture(t, snapshot, "opencode")
	cli := filepath.Join(snapshot, "opencode")
	before, err := os.Stat(cli)
	if err != nil {
		t.Fatal(err)
	}
	plan, err := c.planAgentMounts(nil)
	if err != nil || plan.source != root || !plan.openCode {
		t.Fatalf("cannot bind installation alongside bundles: %+v, %v", plan, err)
	}
	after, err := os.Stat(cli)
	if err != nil || !os.SameFile(before, after) {
		t.Fatalf("existing Box lost its snapshot: %v", err)
	}
}

func TestDirectInstallationRejectsUnsafeDirectories(t *testing.T) {
	for name, damage := range map[string]func(string) error{
		"other hidden directory": func(root string) error { return os.Mkdir(filepath.Join(root, ".bundles-old"), 0755) },
		"bundle symlink":         func(root string) error { return os.Symlink(root, filepath.Join(root, ".bundles")) },
		"writable bundles": func(root string) error {
			dir := filepath.Join(root, ".bundles")
			if err := os.Mkdir(dir, 0755); err != nil {
				return err
			}
			return os.Chmod(dir, 0777)
		},
		"loose file":       func(root string) error { return os.WriteFile(filepath.Join(root, "auth.json"), nil, 0600) },
		"link":             func(root string) error { return os.Symlink(root, filepath.Join(root, "alias")) },
		"writable package": func(root string) error { return os.Chmod(filepath.Join(root, "opencode"), 0777) },
		"writable root":    func(root string) error { return os.Chmod(root, 0777) },
		"writable parent":  func(root string) error { return os.Chmod(filepath.Dir(root), 0777) },
	} {
		t.Run(name, func(t *testing.T) {
			c := &Client{testAgentRoot: t.TempDir()}
			root := filepath.Dir(installOpenCodeFixture(t, c.testAgentRoot))
			if err := damage(root); err != nil {
				t.Fatal(err)
			}
			if _, err := c.planAgentMounts(nil); err == nil {
				t.Fatal("unsafe installation accepted")
			}
		})
	}
}

func TestDirectInstallationRejectsUnresolvableParent(t *testing.T) {
	client := &Client{testAgentRoot: t.TempDir()}
	parent := filepath.Join(client.testAgentRoot, "opt")
	if err := os.Symlink(parent, parent); err != nil {
		t.Fatal(err)
	}
	if _, err := client.planAgentMounts(nil); !errors.Is(err, syscall.ELOOP) {
		t.Fatalf("expected a symlink loop error, got %v", err)
	}
}

func TestDirectInstallationRejectsUnreadableRoot(t *testing.T) {
	if os.Geteuid() == 0 {
		t.Skip("root can read directories without read permission")
	}
	client := &Client{testAgentRoot: t.TempDir()}
	root := filepath.Dir(installOpenCodeFixture(t, client.testAgentRoot))
	if err := os.Chmod(root, 0100); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() {
		if err := os.Chmod(root, 0755); err != nil {
			t.Error(err)
		}
	})
	if _, err := client.planAgentMounts(nil); !errors.Is(err, os.ErrPermission) {
		t.Fatalf("expected a directory read error, got %v", err)
	}
}
