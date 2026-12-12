// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2024 BoxLite AI (originally Daytona Platforms Inc.
// Modified and rebranded for BoxLite

package boxlite

import (
	"errors"
	"fmt"
	"io/fs"
	"math"
	"os"
	"path/filepath"
	"runtime"
	"slices"
	"strconv"
	"strings"

	"github.com/containerd/errdefs"
	"golang.org/x/sys/unix"
)

// requireCpuQuotaHost refuses a fractional CPU allocation on a host that
// cannot enforce it.
//
// A fractional allocation is a cgroup v2 bandwidth limit on the Box's whole
// process tree, and the runtime writes it best-effort: an integral allocation
// needs no cgroup, so where the CPU controller is missing or the Box's
// processes cannot join their cgroup, the Box still starts and runs at the
// host's full speed. Callers run this check before any side effect, so such a
// request leaves no Box behind.
func (c *Client) requireCpuQuotaHost(cpus float64) error {
	if runtime.GOOS != "linux" || cpus == math.Trunc(cpus) {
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

// cpuQuotaHost runs, ahead of any Box, the steps the runtime takes to enforce
// a fractional CPU allocation: `setup_cgroup` and `set_cpu_max` in
// jailer/cgroup.rs, and the Box's cgroup join in jailer/sandbox/bwrap.rs. Each
// step depends on a different host property, and the runtime logs a failed
// step and starts the Box unlimited, so only performing them tells whether
// this host enforces the allocation.
func cpuQuotaHost(procRoot, cgroupRoot string, uid int) error {
	if _, err := os.ReadFile(filepath.Join(cgroupRoot, "cgroup.controllers")); err != nil {
		return fmt.Errorf("cgroup v2 is not mounted at %s", cgroupRoot)
	}
	// Where Boxes live, relative to the hierarchy like /proc/self/cgroup: root
	// uses the hierarchy root, anyone else the subtree systemd delegates to
	// their session.
	base := ""
	if uid != 0 {
		base = "/user.slice/user-" + strconv.Itoa(uid) + ".slice/user@" + strconv.Itoa(uid) + ".service"
		if _, err := os.Stat(filepath.Join(cgroupRoot, base)); err != nil {
			base = ""
		}
		// The kernel lets a process join a cgroup only with write access to
		// the cgroup.procs of the source's and destination's common ancestor,
		// and an unprivileged Runner owns that file only inside its session.
		own, err := ownCgroup(procRoot)
		if err != nil {
			return err
		}
		if !insideCgroup(base, own) {
			return fmt.Errorf("this Runner runs in cgroup %s, outside the session %s that owns the Boxes' cgroup, so a Box's processes cannot join it", own, base)
		}
	}

	boxes := filepath.Join(cgroupRoot, base, "boxlite")
	if err := os.Mkdir(boxes, 0o755); err != nil && !errors.Is(err, fs.ErrExist) {
		return fmt.Errorf("cannot create the Boxes' cgroup %s: %w", boxes, err)
	}
	if uid != 0 {
		if err := unix.Access(boxes, unix.W_OK); err != nil {
			return fmt.Errorf("the Boxes' cgroup %s is not writable by this Runner", boxes)
		}
	}

	available, err := os.ReadFile(filepath.Join(boxes, "cgroup.controllers"))
	if err != nil {
		return fmt.Errorf("cannot read the controllers delegated to %s: %w", boxes, err)
	}
	if !hasController(string(available), "cpu") {
		return fmt.Errorf("the CPU controller is not delegated to %s (delegated: %s)", boxes, strings.TrimSpace(string(available)))
	}
	control := filepath.Join(boxes, "cgroup.subtree_control")
	enabled, err := os.ReadFile(control)
	if err != nil {
		return fmt.Errorf("cannot read %s: %w", control, err)
	}
	if !hasController(string(enabled), "cpu") {
		// The runtime's own write. It fails where the kernel cannot enable
		// the controller, for example with processes directly inside the
		// Boxes' cgroup.
		if err := os.WriteFile(control, []byte("+cpu"), 0o644); err != nil {
			return fmt.Errorf("cannot enable the CPU controller for the cgroups under %s: %w", boxes, err)
		}
	}
	return nil
}

// ownCgroup returns this process's cgroup in the unified hierarchy.
func ownCgroup(procRoot string) (string, error) {
	contents, err := os.ReadFile(filepath.Join(procRoot, "self/cgroup"))
	if err != nil {
		return "", fmt.Errorf("cannot read this Runner's cgroup: %w", err)
	}
	for _, line := range strings.Split(string(contents), "\n") {
		if path, ok := strings.CutPrefix(line, "0::"); ok {
			return strings.TrimSpace(path), nil
		}
	}
	return "", errors.New("this Runner's cgroup is not on the cgroup v2 unified hierarchy")
}

// insideCgroup reports whether path is the cgroup dir or lies below it. An
// empty dir is the hierarchy root, which holds every cgroup.
func insideCgroup(dir, path string) bool {
	return path == dir || strings.HasPrefix(path, dir+"/")
}

func hasController(list, controller string) bool {
	return slices.Contains(strings.Fields(list), controller)
}
