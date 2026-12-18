// SPDX-License-Identifier: AGPL-3.0-only

package boxlite

import (
	"os"
	"path/filepath"
	"testing"
)

func installOpenCodeFixture(t *testing.T, root string) string {
	t.Helper()
	dir := filepath.Join(root, openCodeTarget)
	writeAgentFixture(t, dir, openCodeFiles...)
	return dir
}

func TestDirectInstallationRejectsUnsafeTrees(t *testing.T) {
	for name, damage := range map[string]func(string) error{
		"missing":       func(dir string) error { return os.Remove(filepath.Join(dir, "bin/codex")) },
		"extra":         func(dir string) error { return os.WriteFile(filepath.Join(dir, "auth.json"), nil, 0600) },
		"link":          func(dir string) error { return os.Symlink(dir, filepath.Join(dir, "current")) },
		"writable":      func(dir string) error { return os.Chmod(filepath.Join(dir, "bin"), 0777) },
		"nonexecutable": func(dir string) error { return os.Chmod(filepath.Join(dir, "bin/codex"), 0444) },
	} {
		t.Run(name, func(t *testing.T) {
			c := &Client{testAgentRoot: t.TempDir()}
			dir := filepath.Join(c.testAgentRoot, codexTarget)
			writeAgentFixture(t, dir, codexFiles...)
			if m, err := c.planAgentMounts(nil); err != nil || m.source != filepath.Join(c.testAgentRoot, agentTarget) {
				t.Fatalf("valid installation: %v", err)
			}
			if err := damage(dir); err != nil {
				t.Fatal(err)
			}
			if _, err := c.planAgentMounts(nil); err == nil {
				t.Fatal("unsafe installation accepted")
			}
		})
	}
}
