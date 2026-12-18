// SPDX-License-Identifier: AGPL-3.0-only

package boxlite

import (
	"crypto/sha256"
	_ "embed"
	"fmt"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"syscall"

	sdk "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/pkg/api/dto"
	"github.com/containerd/errdefs"
)

const agentTarget = "/opt/boxlite/agents"

var openCodeFiles = []string{"opencode", "LICENSE", "common.sh", "setup.sh", "start.sh"}

var openCodeRuntime = []string{"launch.sh", "opencode-musl", "libstdc++.so.6", "libgcc_s.so.1"}

// Only export files from the pinned upstream package, even if the host directory contains more.
//
//go:embed codex-package.txt
var codexPackage string

var codexFiles = append(strings.Fields(codexPackage), "LICENSE", "NOTICE", "common.sh", "setup.sh", "start.sh")

type agentMounts struct {
	root     string
	owner    uint32
	openCode string
	codex    string
	bundle   string
}

func (c *Client) agentRoot() (string, uint32) {
	if c.testAgentRoot != "" {
		return c.testAgentRoot, uint32(os.Getuid())
	}
	return "/", 0
}

func (c *Client) planAgentMounts(volumes []dto.VolumeDTO) (agentMounts, error) {
	root, owner := c.agentRoot()
	openCode, err := openCodeRelease(root, owner)
	if err != nil {
		return agentMounts{}, err
	}
	m := agentMounts{root: root, owner: owner, openCode: openCode, codex: currentCodexRelease(root, owner)}
	if m.openCode == "" && m.codex == "" {
		return m, nil
	}
	for _, volume := range volumes {
		target := filepath.Join("/", volume.MountPath)
		if target == "/" || strings.HasPrefix(target+"/", agentTarget+"/") || strings.HasPrefix(agentTarget+"/", target+"/") {
			return agentMounts{}, errdefs.ErrInvalidArgument.WithMessage("volume " + target + " overlaps reserved agent path " + agentTarget)
		}
	}
	m.bundle, err = m.publishBundle()
	return m, err
}

func (m agentMounts) bind() sdk.BoxOption {
	return sdk.WithBindMountReadOnly(m.bundle, agentTarget)
}

type agentFile struct {
	source string
	name   string
	info   os.FileInfo
}

// Hard links pin the installed files across atomic policy upgrades. Never
// export the installation tree itself: it also contains selectors and receipts.
func (m agentMounts) publishBundle() (string, error) {
	base := filepath.Join(m.root, agentTarget, ".bundles")
	if err := os.Mkdir(base, 0o755); err != nil && !os.IsExist(err) {
		return "", err
	}
	if err := checkAgentPath(base, m.owner, os.ModeDir); err != nil {
		return "", err
	}
	hash := sha256.New()
	var files []agentFile
	for _, release := range []struct {
		name, path string
		files      []string
	}{{"opencode", m.openCode, openCodeFiles}, {"codex", m.codex, codexFiles}} {
		if release.path == "" {
			continue
		}
		// A rolling upgrade can still encounter an earlier release. Publish
		// the launcher as opencode only with its complete private runtime.
		guestNames := map[string]string{}
		if release.name == "opencode" {
			if _, err := os.Lstat(filepath.Join(release.path, "launch.sh")); err == nil {
				release.files = slices.Concat(release.files, openCodeRuntime)
				guestNames["opencode"] = "opencode-glibc"
				guestNames["launch.sh"] = "opencode"
			} else if !os.IsNotExist(err) {
				return "", err
			}
		} else if _, err := os.Lstat(filepath.Join(release.path, "busybox")); err == nil {
			release.files = slices.Concat(release.files, []string{"busybox"})
		} else if !os.IsNotExist(err) {
			return "", err
		}
		for _, name := range release.files {
			src := filepath.Join(release.path, name)
			if err := checkAgentPath(src, m.owner, 0); err != nil {
				return "", err
			}
			info, err := os.Lstat(src)
			if err != nil {
				return "", err
			}
			stat := info.Sys().(*syscall.Stat_t)
			fmt.Fprintf(hash, "%s\x00%d:%d\n", src, stat.Dev, stat.Ino)
			if guestName, ok := guestNames[name]; ok {
				name = guestName
			}
			files = append(files, agentFile{src, filepath.Join(release.name, name), info})
		}
	}
	dest := filepath.Join(base, fmt.Sprintf("%x", hash.Sum(nil)))
	if _, err := os.Lstat(dest); os.IsNotExist(err) {
		tmp, err := os.MkdirTemp(base, ".stage-")
		if err != nil {
			return "", err
		}
		defer os.RemoveAll(tmp)
		for _, file := range files {
			dst := filepath.Join(tmp, file.name)
			if err := os.MkdirAll(filepath.Dir(dst), 0o755); err != nil {
				return "", err
			}
			if err := os.Link(file.source, dst); err != nil {
				return "", err
			}
		}
		if err := os.Chmod(tmp, 0o755); err != nil {
			return "", err
		}
		// A concurrent creator can publish first. Verify the winner below.
		if err := os.Rename(tmp, dest); err != nil && !os.IsExist(err) {
			return "", err
		}
	}
	return dest, m.verifyBundle(dest, files)
}

func (m agentMounts) verifyBundle(dir string, files []agentFile) error {
	counts := map[string]int{dir: 0}
	for _, file := range files {
		parent := filepath.Dir(filepath.Join(dir, file.name))
		// Count each intermediate directory once, even when many files share it.
		for {
			_, seen := counts[parent]
			counts[parent]++
			if seen {
				break
			}
			parent = filepath.Dir(parent)
		}
	}
	for path, count := range counts {
		if err := checkAgentPath(path, m.owner, os.ModeDir); err != nil {
			return err
		}
		entries, err := os.ReadDir(path)
		if err != nil || len(entries) != count {
			return fmt.Errorf("unexpected agent bundle contents at %s", path)
		}
	}
	for _, file := range files {
		path := filepath.Join(dir, file.name)
		info, err := os.Lstat(path)
		if err != nil || !info.Mode().IsRegular() || !os.SameFile(info, file.info) {
			return fmt.Errorf("unexpected agent bundle file at %s", path)
		}
	}
	return nil
}
