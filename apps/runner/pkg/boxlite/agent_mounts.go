// SPDX-License-Identifier: AGPL-3.0-only

package boxlite

import (
	_ "embed"
	"fmt"
	"os"
	"path/filepath"
	"strings"

	sdk "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/pkg/api/dto"
	"github.com/containerd/errdefs"
)

const agentTarget = "/opt/boxlite/agents"

var openCodeFiles = []string{"opencode", "opencode-glibc", "opencode-musl", "libstdc++.so.6", "libgcc_s.so.1", "LICENSE", "common.sh", "setup.sh", "start.sh"}

//go:embed codex-package.txt
var codexPackage string

var codexFiles = append(strings.Fields(codexPackage), "busybox", "LICENSE", "NOTICE", "common.sh", "setup.sh", "start.sh")

type agentMounts struct {
	managed  bool
	openCode bool
}

func (c *Client) agentRoot() (string, uint32) {
	if c.testAgentRoot != "" {
		return c.testAgentRoot, uint32(os.Getuid())
	}
	return "/", 0
}

func (c *Client) planAgentMounts(volumes []dto.VolumeDTO) (agentMounts, error) {
	root, owner := c.agentRoot()
	dir := filepath.Join(root, agentTarget)
	if _, err := os.Lstat(dir); os.IsNotExist(err) {
		return agentMounts{}, nil
	}
	for path := dir; path != root; path = filepath.Dir(path) {
		if err := checkAgentPath(path, owner, os.ModeDir); err != nil {
			return agentMounts{}, err
		}
	}
	entries, err := os.ReadDir(dir)
	if err != nil {
		return agentMounts{}, err
	}
	m := agentMounts{}
	for _, entry := range entries {
		var files []string
		switch entry.Name() {
		case "opencode":
			m.openCode = true
			files = openCodeFiles
		case "codex":
			files = codexFiles
		default:
			return agentMounts{}, fmt.Errorf("unexpected entry in managed Agent directory: %s", entry.Name())
		}
		if err := verifyAgentTree(filepath.Join(dir, entry.Name()), owner, files); err != nil {
			return agentMounts{}, err
		}
		m.managed = true
	}
	if !m.managed {
		return m, fmt.Errorf("empty managed Agent directory %s", dir)
	}
	for _, volume := range volumes {
		target := filepath.Join("/", volume.MountPath)
		if target == "/" || strings.HasPrefix(target+"/", agentTarget+"/") || strings.HasPrefix(agentTarget+"/", target+"/") {
			return agentMounts{}, errdefs.ErrInvalidArgument.WithMessage("volume " + target + " overlaps reserved agent path " + agentTarget)
		}
	}
	return m, nil
}

// The entire directory is exported. Reject extra entries as well as missing files.
func verifyAgentTree(dir string, owner uint32, names []string) error {
	expected := map[string]os.FileMode{dir: os.ModeDir}
	for _, name := range names {
		path := filepath.Join(dir, name)
		expected[path] = 0
		for parent := filepath.Dir(path); parent != dir; parent = filepath.Dir(parent) {
			expected[parent] = os.ModeDir
		}
	}
	err := filepath.WalkDir(dir, func(path string, entry os.DirEntry, err error) error {
		if err != nil {
			return err
		}
		kind, ok := expected[path]
		if !ok {
			return fmt.Errorf("unexpected managed Agent file %s", path)
		}
		if err := checkAgentPath(path, owner, kind); err != nil {
			return err
		}
		delete(expected, path)
		name := entry.Name()
		if kind == 0 && (strings.HasPrefix(name, "opencode") || strings.HasPrefix(name, "codex-") && !strings.HasSuffix(name, ".json") || name == "codex" || name == "busybox" || name == "rg" || name == "bwrap") {
			info, err := entry.Info()
			if err != nil {
				return err
			}
			if info.Mode().Perm()&0111 == 0 {
				return fmt.Errorf("Agent executable %s lacks execute permission", path)
			}
		}
		return nil
	})
	if err != nil {
		return err
	}
	for path := range expected {
		return fmt.Errorf("missing managed Agent file %s: %w", path, os.ErrNotExist)
	}
	return nil
}

func (c *Client) validateAgentMount(box *sdk.Box) error {
	managed, _ := box.RunnerAgentMount()
	if !managed {
		return nil
	}
	plan, err := c.planAgentMounts(nil)
	if err != nil {
		return err
	}
	if !plan.managed {
		return fmt.Errorf("required managed Agent directory %s is missing", agentTarget)
	}
	return nil
}
