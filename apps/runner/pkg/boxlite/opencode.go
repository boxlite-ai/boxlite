// SPDX-License-Identifier: AGPL-3.0-only

package boxlite

import (
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"syscall"

	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/pkg/api/dto"
	"github.com/containerd/errdefs"
)

const openCodeTarget = "/opt/boxlite/agents/opencode"

// OS policy verifies the bytes. Only root may replace the release or its link.
// Save the stable path so a cold start can use a replacement Runner's release.
func openCodeMount(root string, owner uint32, volumes []dto.VolumeDTO) (boxlite.BoxOption, error) {
	dir := filepath.Join(root, openCodeTarget)
	if _, err := os.Lstat(dir); os.IsNotExist(err) {
		return nil, nil // Runner without OpenCode provisioning.
	}
	for parent := dir; parent != root; parent = filepath.Dir(parent) {
		if err := checkOpenCodePath(parent, owner, os.ModeDir); err != nil {
			return nil, err
		}
	}
	current := filepath.Join(dir, "current")
	if err := checkOpenCodePath(current, owner, os.ModeSymlink); err != nil {
		return nil, err
	}
	release, err := os.Readlink(current)
	if err != nil {
		return nil, err
	}
	version := filepath.Dir(release)
	if filepath.Clean(release) != release || filepath.Dir(version) != dir || filepath.Base(release) != "linux-amd64" {
		return nil, fmt.Errorf("invalid OpenCode release at %s", current)
	}
	for _, path := range []string{version, release} {
		if err := checkOpenCodePath(path, owner, os.ModeDir); err != nil {
			return nil, err
		}
	}
	for _, name := range []string{"opencode", "LICENSE", "common.sh", "setup.sh", "start.sh"} {
		if err := checkOpenCodePath(filepath.Join(release, name), owner, 0); err != nil {
			return nil, err
		}
	}
	for _, volume := range volumes {
		target := filepath.Join("/", volume.MountPath)
		if target == "/" || strings.HasPrefix(target+"/", openCodeTarget+"/") || strings.HasPrefix(openCodeTarget+"/", target+"/") {
			return nil, errdefs.ErrInvalidArgument.WithMessage("volume overlaps reserved OpenCode path " + openCodeTarget)
		}
	}
	return boxlite.WithBindMountReadOnly(current, openCodeTarget), nil
}

func checkOpenCodePath(path string, owner uint32, kind os.FileMode) error {
	info, err := os.Lstat(path)
	if err != nil {
		return fmt.Errorf("check OpenCode installation: %w", err)
	}
	stat, ok := info.Sys().(*syscall.Stat_t)
	if !ok || stat.Uid != owner || info.Mode().Type() != kind || (kind != os.ModeSymlink && info.Mode()&0o022 != 0) {
		return fmt.Errorf("unsafe OpenCode installation at %s", path)
	}
	return nil
}
