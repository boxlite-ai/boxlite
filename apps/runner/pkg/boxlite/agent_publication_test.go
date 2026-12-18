// SPDX-License-Identifier: AGPL-3.0-only

package boxlite

import (
	"errors"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func installOpenCodeFixture(t *testing.T, root string) string {
	t.Helper()
	dir := filepath.Join(root, openCodeTarget)
	release := filepath.Join(dir, "2.2.2", "linux-amd64")
	writeAgentFixture(t, release, openCodeFiles...)
	if err := os.Symlink(release, filepath.Join(dir, "current")); err != nil {
		t.Fatal(err)
	}
	return release
}

func TestAgentPublicationGuestRuntime(t *testing.T) {
	c := &Client{testAgentRoot: t.TempDir()}
	release := installOpenCodeFixture(t, c.testAgentRoot)
	writeAgentFixture(t, release, "launch.sh")
	if _, err := c.planAgentMounts(nil); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("incomplete runtime was accepted: %v", err)
	}
	writeAgentFixture(t, release, "opencode-musl", "libstdc++.so.6", "libgcc_s.so.1")
	plan, err := c.planAgentMounts(nil)
	if err != nil {
		t.Fatal(err)
	}
	for guest, source := range map[string]string{
		"opencode": "launch.sh", "opencode-glibc": "opencode",
		"opencode-musl": "opencode-musl", "libstdc++.so.6": "libstdc++.so.6", "libgcc_s.so.1": "libgcc_s.so.1",
	} {
		from, err := os.Stat(filepath.Join(release, source))
		if err != nil {
			t.Fatal(err)
		}
		to, err := os.Stat(filepath.Join(plan.bundle, "opencode", guest))
		if err != nil || !os.SameFile(from, to) {
			t.Fatalf("guest %s does not pin %s: %v", guest, source, err)
		}
	}
}

func TestAgentPublicationRejectsUnsafeDirectories(t *testing.T) {
	c := &Client{testAgentRoot: t.TempDir()}
	installOpenCodeFixture(t, c.testAgentRoot)
	base := filepath.Join(c.testAgentRoot, agentTarget, ".bundles")
	if err := os.Symlink(t.TempDir(), base); err != nil {
		t.Fatal(err)
	}
	if _, err := c.planAgentMounts(nil); err == nil || !strings.Contains(err.Error(), "unsafe agent installation at "+base) {
		t.Fatalf("redirected bundle store: %v", err)
	}
	if err := os.Remove(base); err != nil {
		t.Fatal(err)
	}
	plan, err := c.planAgentMounts(nil)
	if err != nil {
		t.Fatal(err)
	}
	// The same hard links are no longer trusted if their parent becomes writable.
	parent := filepath.Join(plan.bundle, "opencode")
	if err := os.Chmod(parent, 0o777); err != nil {
		t.Fatal(err)
	}
	if _, err := c.planAgentMounts(nil); err == nil || !strings.Contains(err.Error(), "unsafe agent installation at "+parent) {
		t.Fatalf("writable cached bundle: %v", err)
	}
}

func TestAgentPublicationInterruptedRelease(t *testing.T) {
	m := agentMounts{root: t.TempDir(), owner: uint32(os.Getuid())}
	m.openCode = installOpenCodeFixture(t, m.root)
	// Model a release changing between validation and publication.
	script := filepath.Join(m.openCode, "start.sh")
	if err := os.Remove(script); err != nil {
		t.Fatal(err)
	}
	if path, err := m.publishBundle(); path != "" || !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("missing script: bundle=%q, err=%v", path, err)
	}
	if err := os.Mkdir(script, 0o755); err != nil {
		t.Fatal(err)
	}
	if path, err := m.publishBundle(); path != "" || err == nil || err.Error() != "unsafe agent installation at "+script {
		t.Fatalf("directory replacing script: bundle=%q, err=%v", path, err)
	}
	entries, err := os.ReadDir(filepath.Join(m.root, agentTarget, ".bundles"))
	if err != nil || len(entries) != 0 {
		t.Fatalf("failed publication left staged files: %v, %v", entries, err)
	}
}

func TestAgentPublicationMissingInstallation(t *testing.T) {
	m := agentMounts{root: t.TempDir(), owner: uint32(os.Getuid()), openCode: t.TempDir()}
	if path, err := m.publishBundle(); path != "" || !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("missing installation: bundle=%q, err=%v", path, err)
	}
	if _, err := os.Stat(filepath.Join(m.root, agentTarget)); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("publication must not provision the installation tree: %v", err)
	}
}

func TestAgentPublicationReadOnlyStorage(t *testing.T) {
	if os.Geteuid() == 0 {
		t.Skip("root can write to read-only directories")
	}
	m := agentMounts{root: t.TempDir(), owner: uint32(os.Getuid())}
	m.openCode = installOpenCodeFixture(t, m.root)
	base := filepath.Join(m.root, agentTarget, ".bundles")
	if err := os.Mkdir(base, 0o555); err != nil {
		t.Fatal(err)
	}
	if path, err := m.publishBundle(); path != "" || !errors.Is(err, os.ErrPermission) {
		t.Fatalf("read-only staging directory: bundle=%q, err=%v", path, err)
	}

	m.codex = filepath.Join(m.root, codexTarget, "release")
	dir := codexReceiptDir(m.root)
	if err := os.Mkdir(filepath.Dir(dir), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.Mkdir(dir, 0o555); err != nil {
		t.Fatal(err)
	}
	if err := m.preflightCodexReceipt(); !errors.Is(err, os.ErrPermission) {
		t.Fatalf("read-only receipt directory passed preflight: %v", err)
	}
}
