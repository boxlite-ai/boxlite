// SPDX-License-Identifier: AGPL-3.0-only

package boxlite

import (
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"syscall"

	sdk "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/pkg/api/dto"
	"github.com/containerd/errdefs"
)

const agentTarget = "/opt/boxlite/agents"

type agentMounts struct {
	source   string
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
		if err := checkAgentDirectory(path, owner); err != nil {
			return agentMounts{}, err
		}
	}
	entries, err := os.ReadDir(dir)
	if err != nil {
		return agentMounts{}, err
	}
	if len(entries) == 0 {
		return agentMounts{}, fmt.Errorf("empty managed Agent directory %s", dir)
	}
	// Older Boxes still bind individual snapshots under .bundles.
	// New Boxes can read those snapshots through the shared directory.
	m := agentMounts{source: dir}
	for _, entry := range entries {
		if entry.Name() != ".bundles" && strings.HasPrefix(entry.Name(), ".") {
			return agentMounts{}, fmt.Errorf("private entry in Agent export: %s", entry.Name())
		}
		if err := checkAgentDirectory(filepath.Join(dir, entry.Name()), owner); err != nil {
			return agentMounts{}, err
		}
		if entry.Name() == "opencode" {
			m.openCode = true
		}
	}
	for _, volume := range volumes {
		target := filepath.Join("/", volume.MountPath)
		if target == "/" || strings.HasPrefix(target+"/", agentTarget+"/") || strings.HasPrefix(agentTarget+"/", target+"/") {
			return agentMounts{}, errdefs.ErrInvalidArgument.WithMessage("volume " + target + " overlaps reserved agent path " + agentTarget)
		}
	}
	return m, nil
}

func checkAgentDirectory(path string, owner uint32) error {
	info, err := os.Lstat(path)
	if err != nil {
		return fmt.Errorf("check agent installation: %w", err)
	}
	stat, ok := info.Sys().(*syscall.Stat_t)
	if !ok || stat.Uid != owner || !info.IsDir() || info.Mode().Perm()&0022 != 0 {
		return fmt.Errorf("unsafe agent directory at %s", path)
	}
	return nil
}

func (m agentMounts) bind() sdk.BoxOption {
	return sdk.WithBindMountReadOnly(m.source, agentTarget)
}
