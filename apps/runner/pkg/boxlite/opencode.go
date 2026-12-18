// SPDX-License-Identifier: AGPL-3.0-only

package boxlite

import (
	"errors"
	"fmt"
	"maps"
	"os"
	"path/filepath"
	"strings"
	"syscall"

	"github.com/boxlite-ai/runner/pkg/api/dto"
)

const openCodeTarget = "/opt/boxlite/agents/opencode"

// The SDK opens a new shell after preparation. Both shells must resolve
// the same CLI and service registration. Only supply image defaults we know.
func openCodeEnv(box dto.CreateBoxDTO) map[string]string {
	env := make(map[string]string)
	maps.Copy(env, box.Env)
	image, _, _ := strings.Cut(box.Image, "@")
	image, _, _ = strings.Cut(image, ":")
	switch image {
	case "ghcr.io/boxlite-ai/boxlite-agent-base", "ghcr.io/boxlite-ai/boxlite-agent-python", "ghcr.io/boxlite-ai/boxlite-agent-node":
		if _, supplied := env["PATH"]; !supplied {
			env["PATH"] = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
		}
		if _, supplied := env["HOME"]; !supplied {
			switch box.RunAsUser {
			case "", "boxlite":
				env["HOME"] = "/home/boxlite"
			case "root", "0":
				env["HOME"] = "/root"
			}
		}
	}
	if path, supplied := env["PATH"]; supplied && !strings.HasPrefix(path+":", openCodeTarget+":") {
		env["PATH"] = openCodeTarget
		if path != "" {
			env["PATH"] += ":" + path
		}
	}
	return env
}

// OS policy verifies the bytes. Only root may replace the release or its link.
func openCodeRelease(root string, owner uint32) (string, error) {
	dir := filepath.Join(root, openCodeTarget)
	if _, err := os.Lstat(dir); os.IsNotExist(err) {
		return "", nil // Runner without OpenCode provisioning.
	}
	for parent := dir; parent != root; parent = filepath.Dir(parent) {
		if err := checkAgentPath(parent, owner, os.ModeDir); err != nil {
			return "", err
		}
	}
	current := filepath.Join(dir, "current")
	if err := checkAgentPath(current, owner, os.ModeSymlink); err != nil {
		if errors.Is(err, os.ErrNotExist) {
			return "", nil // Installation publishes current only after all files are ready.
		}
		return "", err
	}
	release, err := os.Readlink(current)
	if err != nil {
		return "", err
	}
	version := filepath.Dir(release)
	if filepath.Clean(release) != release || filepath.Dir(version) != dir || filepath.Base(release) != "linux-amd64" {
		return "", fmt.Errorf("invalid OpenCode release at %s", current)
	}
	for _, path := range []string{version, release} {
		if err := checkAgentPath(path, owner, os.ModeDir); err != nil {
			return "", err
		}
	}
	for _, name := range openCodeFiles {
		if err := checkAgentPath(filepath.Join(release, name), owner, 0); err != nil {
			return "", err
		}
	}
	return release, nil
}

func checkAgentPath(path string, owner uint32, kind os.FileMode) error {
	info, err := os.Lstat(path)
	if err != nil {
		return fmt.Errorf("check agent installation: %w", err)
	}
	stat, ok := info.Sys().(*syscall.Stat_t)
	if !ok || stat.Uid != owner || info.Mode().Type() != kind || (kind != os.ModeSymlink && info.Mode()&0o022 != 0) {
		return fmt.Errorf("unsafe agent installation at %s", path)
	}
	return nil
}
