// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2024 BoxLite AI (originally Daytona Platforms Inc.
// Modified and rebranded for BoxLite

package boxlite

import (
	"context"
	"errors"
	"fmt"
	"io/fs"
	"os"
	"path/filepath"
	"runtime"
	"slices"
	"strconv"
	"strings"

	"github.com/containerd/errdefs"
	"golang.org/x/sys/unix"
)

func (c *Client) requireCpuQuotaHost() error {
	if runtime.GOOS != "linux" {
		return nil
	}
	check := c.testCpuQuotaHost
	if check == nil {
		check = func() error { return cpuQuotaHost("/proc", "/sys/fs/cgroup", os.Geteuid()) }
	}
	if err := check(); err != nil {
		return errdefs.ErrFailedPrecondition.WithMessage(err.Error())
	}
	return nil
}

// The runtime verifies each Box after spawning. This earlier check also
// protects a Recover request from destroying the old Box on an unsuitable host.
func cpuQuotaHost(procRoot, cgroupRoot string, uid int) error {
	if _, err := os.ReadFile(filepath.Join(cgroupRoot, "cgroup.controllers")); err != nil {
		return fmt.Errorf("cannot read cgroup v2 controllers at %s: %w", cgroupRoot, err)
	}
	base := ""
	if uid != 0 {
		id := strconv.Itoa(uid)
		base = "/user.slice/user-" + id + ".slice/user@" + id + ".service"
		if _, err := os.Stat(filepath.Join(cgroupRoot, base)); err != nil {
			base = ""
		}
		data, err := os.ReadFile(filepath.Join(procRoot, "self/cgroup"))
		if err != nil {
			return fmt.Errorf("cannot read Runner cgroup: %w", err)
		}
		own := ""
		for line := range strings.SplitSeq(string(data), "\n") {
			if path, ok := strings.CutPrefix(line, "0::"); ok {
				own = path
				break
			}
		}
		// Migration needs write access to cgroup.procs at the common ancestor.
		if own == "" || (own != base && !strings.HasPrefix(own, base+"/")) {
			return fmt.Errorf("Runner cgroup %q cannot join Box cgroups under %q", own, base)
		}
	}

	boxes := filepath.Join(cgroupRoot, base, "boxlite")
	if err := os.Mkdir(boxes, 0o755); err != nil && !errors.Is(err, fs.ErrExist) {
		return fmt.Errorf("cannot create the Boxes' cgroup %s: %w", boxes, err)
	}
	if err := unix.Access(boxes, unix.W_OK); err != nil {
		return fmt.Errorf("the Boxes' cgroup %s is not writable: %w", boxes, err)
	}
	available, err := os.ReadFile(filepath.Join(boxes, "cgroup.controllers"))
	if err != nil {
		return fmt.Errorf("cannot read the controllers delegated to %s: %w", boxes, err)
	}
	if !slices.Contains(strings.Fields(string(available)), "cpu") {
		return fmt.Errorf("the CPU controller is not delegated to %s", boxes)
	}
	if _, err := os.Stat(filepath.Join(boxes, "cgroup.kill")); err != nil {
		return fmt.Errorf("cgroup.kill is unavailable under %s: %w", boxes, err)
	}
	control := filepath.Join(boxes, "cgroup.subtree_control")
	enabled, err := os.ReadFile(control)
	if err != nil {
		return fmt.Errorf("cannot read %s: %w", control, err)
	}
	if !slices.Contains(strings.Fields(string(enabled)), "cpu") {
		if err := os.WriteFile(control, []byte("+cpu"), 0o644); err != nil {
			return fmt.Errorf("cannot enable the CPU controller under %s: %w", boxes, err)
		}
	}
	return nil
}

func (c *Client) logBoxStart(ctx context.Context, operation, boxID string, cpus float64, err error) {
	if err != nil {
		c.logger.WarnContext(ctx, "Box startup operation rejected", "operation", operation, "box_id", boxID, "cpus", cpus, "error", err)
		return
	}
	c.logger.InfoContext(ctx, "Box startup operation completed", "operation", operation, "box_id", boxID, "cpus", cpus)
}
