// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2024 BoxLite AI (originally Daytona Platforms Inc.
// Modified and rebranded for BoxLite

package boxlite

import (
	"errors"
	"fmt"
	"io"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"sync/atomic"
	"testing"

	sdk "github.com/boxlite-ai/boxlite/sdks/go"

	"github.com/boxlite-ai/runner/pkg/api/dto"
	"github.com/containerd/errdefs"
)

const (
	// What a cgroup v2 host makes available at its root.
	hostCpuQuotaRootControllers = "cpuset cpu io memory hugetlb pids rdma misc\n"
	// The session systemd sets up for uid 1000.
	hostCpuQuotaSession = "/user.slice/user-1000.slice/user@1000.service"
	// This Runner's place inside that session.
	hostCpuQuotaOwnCgroup = "0::" + hostCpuQuotaSession + "/app.slice/work.scope\n"
)

// writeHostFile creates path, and the directories on the way, with contents.
func writeHostFile(t *testing.T, path, contents string) {
	t.Helper()
	if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(path, []byte(contents), 0o644); err != nil {
		t.Fatal(err)
	}
}

// hostCgroupRoots builds the files cpuQuotaHost reads: a cgroup v2 root whose
// Boxes' cgroup holds boxesControllers, and a /proc putting the Runner in own.
func hostCgroupRoots(t *testing.T, boxesControllers, own string) (procRoot, cgroupRoot string) {
	t.Helper()
	procRoot, cgroupRoot = t.TempDir(), t.TempDir()
	writeHostFile(t, filepath.Join(cgroupRoot, "cgroup.controllers"), hostCpuQuotaRootControllers)
	writeHostFile(t, filepath.Join(cgroupRoot, "boxlite/cgroup.controllers"), boxesControllers)
	writeHostFile(t, filepath.Join(cgroupRoot, "boxlite/cgroup.subtree_control"), "cpu memory pids\n")
	writeHostFile(t, filepath.Join(procRoot, "self/cgroup"), own)
	return procRoot, cgroupRoot
}

func TestCpuQuotaHostRoot(t *testing.T) {
	t.Run("delegated", func(t *testing.T) {
		procRoot, cgroupRoot := hostCgroupRoots(t, "cpuset cpu io memory pids\n", "0::/system.slice/runner.service\n")
		if err := cpuQuotaHost(procRoot, cgroupRoot, 0); err != nil {
			t.Fatalf("root on a cgroup v2 host: %v", err)
		}
	})
	t.Run("creates the Boxes' cgroup", func(t *testing.T) {
		procRoot, cgroupRoot := t.TempDir(), t.TempDir()
		writeHostFile(t, filepath.Join(cgroupRoot, "cgroup.controllers"), hostCpuQuotaRootControllers)
		writeHostFile(t, filepath.Join(procRoot, "self/cgroup"), "0::/init.scope\n")
		if err := cpuQuotaHost(procRoot, cgroupRoot, 0); err == nil {
			// No kernel populates cgroup.controllers under a temporary directory.
			t.Fatal("a Boxes' cgroup without controllers was accepted")
		}
		if _, err := os.Stat(filepath.Join(cgroupRoot, "boxlite")); err != nil {
			t.Fatalf("the Boxes' cgroup was not created: %v", err)
		}
	})
	t.Run("enables the CPU controller", func(t *testing.T) {
		procRoot, cgroupRoot := hostCgroupRoots(t, "cpuset cpu io memory pids\n", "0::/init.scope\n")
		control := filepath.Join(cgroupRoot, "boxlite/cgroup.subtree_control")
		writeHostFile(t, control, "memory pids\n")
		if err := cpuQuotaHost(procRoot, cgroupRoot, 0); err != nil {
			t.Fatalf("root with the CPU controller not yet enabled: %v", err)
		}
		if enabled, err := os.ReadFile(control); err != nil || string(enabled) != "+cpu" {
			t.Fatalf("cgroup.subtree_control=%q, %v; want the runtime's +cpu write", enabled, err)
		}
	})
	t.Run("cgroup v1", func(t *testing.T) {
		procRoot, cgroupRoot := t.TempDir(), t.TempDir()
		writeHostFile(t, filepath.Join(procRoot, "self/cgroup"), "12:pids:/docker\n11:cpu:/docker\n")
		err := cpuQuotaHost(procRoot, cgroupRoot, 0)
		if err == nil || !strings.Contains(err.Error(), "cgroup v2 is not mounted") {
			t.Fatalf("cgroup v1 host: %v", err)
		}
		if _, err := os.Stat(filepath.Join(cgroupRoot, "boxlite")); !os.IsNotExist(err) {
			t.Fatalf("a cgroup v1 host got a Boxes' cgroup: %v", err)
		}
	})
	t.Run("CPU controller not delegated", func(t *testing.T) {
		procRoot, cgroupRoot := hostCgroupRoots(t, "cpuset io memory pids\n", "0::/init.scope\n")
		err := cpuQuotaHost(procRoot, cgroupRoot, 0)
		if err == nil || !strings.Contains(err.Error(), "CPU controller is not delegated to "+filepath.Join(cgroupRoot, "boxlite")) {
			t.Fatalf("host without the CPU controller: %v", err)
		}
	})
}

func TestCpuQuotaHostRootless(t *testing.T) {
	// session builds a host where systemd delegates sessionControllers to the
	// Boxes' cgroup of uid 1000's session.
	session := func(t *testing.T, sessionControllers string) (procRoot, cgroupRoot, sessionRoot string) {
		t.Helper()
		procRoot, cgroupRoot = t.TempDir(), t.TempDir()
		writeHostFile(t, filepath.Join(cgroupRoot, "cgroup.controllers"), hostCpuQuotaRootControllers)
		sessionRoot = filepath.Join(cgroupRoot, hostCpuQuotaSession)
		if sessionControllers != "" {
			writeHostFile(t, filepath.Join(sessionRoot, "boxlite/cgroup.controllers"), sessionControllers)
			writeHostFile(t, filepath.Join(sessionRoot, "boxlite/cgroup.subtree_control"), "cpu memory pids\n")
		}
		return procRoot, cgroupRoot, sessionRoot
	}

	t.Run("session delegates the CPU controller", func(t *testing.T) {
		procRoot, cgroupRoot, _ := session(t, "cpu memory pids\n")
		writeHostFile(t, filepath.Join(procRoot, "self/cgroup"), hostCpuQuotaOwnCgroup)
		if err := cpuQuotaHost(procRoot, cgroupRoot, 1000); err != nil {
			t.Fatalf("delegated session: %v", err)
		}
	})
	t.Run("session without the CPU controller", func(t *testing.T) {
		procRoot, cgroupRoot, sessionRoot := session(t, "memory pids\n")
		writeHostFile(t, filepath.Join(procRoot, "self/cgroup"), hostCpuQuotaOwnCgroup)
		err := cpuQuotaHost(procRoot, cgroupRoot, 1000)
		if err == nil || !strings.Contains(err.Error(), "CPU controller is not delegated to "+filepath.Join(sessionRoot, "boxlite")) {
			t.Fatalf("session without cpu: %v", err)
		}
	})
	t.Run("Runner outside its session", func(t *testing.T) {
		procRoot, cgroupRoot, sessionRoot := session(t, "cpu memory pids\n")
		// The CPU controller is delegated but not enabled: a Runner that stays
		// would enable it here.
		control := filepath.Join(sessionRoot, "boxlite/cgroup.subtree_control")
		writeHostFile(t, control, "memory pids\n")
		writeHostFile(t, filepath.Join(procRoot, "self/cgroup"), "0::/system.slice/runner.service\n")
		err := cpuQuotaHost(procRoot, cgroupRoot, 1000)
		if err == nil || !strings.Contains(err.Error(), "outside the session "+hostCpuQuotaSession) {
			t.Fatalf("Runner in the system slice: %v", err)
		}
		if enabled, err := os.ReadFile(control); err != nil || string(enabled) != "memory pids\n" {
			t.Fatalf("cgroup.subtree_control=%q, %v; a Runner that cannot host Boxes changed it", enabled, err)
		}
	})
	t.Run("no session", func(t *testing.T) {
		// Without a delegated session the runtime falls back to the hierarchy
		// root, where the Boxes' cgroup belongs to root.
		procRoot, cgroupRoot := t.TempDir(), t.TempDir()
		writeHostFile(t, filepath.Join(cgroupRoot, "cgroup.controllers"), hostCpuQuotaRootControllers)
		writeHostFile(t, filepath.Join(cgroupRoot, "boxlite/cgroup.controllers"), "cpuset cpu io memory pids\n")
		writeHostFile(t, filepath.Join(procRoot, "self/cgroup"), "0::/system.slice/runner.service\n")
		if os.Geteuid() == 0 {
			t.Skip("root owns every cgroup")
		}
		if err := os.Chmod(filepath.Join(cgroupRoot, "boxlite"), 0o555); err != nil {
			t.Fatal(err)
		}
		t.Cleanup(func() { _ = os.Chmod(filepath.Join(cgroupRoot, "boxlite"), 0o755) })
		err := cpuQuotaHost(procRoot, cgroupRoot, 1000)
		if err == nil || !strings.Contains(err.Error(), "is not writable by this Runner") {
			t.Fatalf("sessionless rootless Runner: %v", err)
		}
	})
}

func TestFractionalCPURefusedOnHostWithoutQuota(t *testing.T) {
	// A request this host cannot enforce must stop at the check: the runtime
	// is unset, so reaching mounts, destruction or creation panics.
	var checks atomic.Int32
	refusal := errors.New("the CPU controller is not delegated")
	client := &Client{
		logger:           slog.Default(),
		testCpuQuotaHost: func() error { checks.Add(1); return refusal },
	}
	outbound := true
	_, _, err := client.Create(t.Context(), dto.CreateBoxDTO{CpuQuota: cpuQuota(0.5)})
	if !errdefs.IsFailedPrecondition(err) || !strings.Contains(err.Error(), refusal.Error()) {
		t.Fatalf("Create(0.5): %v", err)
	}
	// Recovery would reach the refusal in Create only after Destroy.
	err = client.RecoverBox(t.Context(), "existing", dto.RecoverBoxDTO{CpuQuota: cpuQuota(0.5), OutboundEnabled: &outbound})
	if !errdefs.IsFailedPrecondition(err) || !strings.Contains(err.Error(), refusal.Error()) {
		t.Fatalf("Recover(0.5): %v", err)
	}
	// An integral allocation needs no quota, so the host is not asked.
	_, _, err = client.Create(t.Context(), dto.CreateBoxDTO{CpuQuota: cpuQuota(1)})
	if !errdefs.IsInvalidArgument(err) {
		t.Fatalf("Create(1) did not pass the host check to the next validation: %v", err)
	}
	if checks.Load() != 2 {
		t.Fatalf("host checked %d times, want 2", checks.Load())
	}
}

func TestFractionalCPUStartRefusedBeforeStart(t *testing.T) {
	var starts atomic.Int32
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		if r.Method == http.MethodPost {
			starts.Add(1)
			fmt.Fprint(w, `{"box_id":"box-1","name":"box-1","status":"running","created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-01T00:00:00Z","image":"alpine:latest","cpus":0.5,"memory_mib":128}`)
			return
		}
		fmt.Fprint(w, `{"box_id":"box-1","name":"box-1","status":"stopped","created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-01T00:00:00Z","image":"alpine:latest","cpus":0.5,"memory_mib":128}`)
	}))
	defer server.Close()
	runtime, err := sdk.NewRest(sdk.BoxliteRestOptions{URL: server.URL})
	if err != nil {
		t.Fatal(err)
	}
	refusal := errors.New("the CPU controller is not delegated")
	client := &Client{
		runtime:          runtime,
		homeDir:          t.TempDir(),
		logger:           slog.New(slog.NewTextHandler(io.Discard, nil)),
		boxes:            make(map[string]*sdk.Box),
		testCpuQuotaHost: func() error { return refusal },
	}
	defer client.Close()
	if _, err := client.Start(t.Context(), "box-1", nil, nil); !errdefs.IsFailedPrecondition(err) {
		t.Fatalf("Start of a 0.5-CPU Box on a host that cannot enforce it: %v", err)
	}
	if starts.Load() != 0 {
		t.Fatalf("the Box was started %d times without its quota", starts.Load())
	}
}

func TestInsideCgroup(t *testing.T) {
	session := "/user.slice/user-1000.slice/user@1000.service"
	for _, test := range []struct {
		dir, path string
		want      bool
	}{
		{"", "/system.slice/runner.service", true},
		{session, session, true},
		{session, session + "/app.slice/work.scope", true},
		{session, "/user.slice/user-1000.slice/user@1000.service-other", false},
		{session, "/system.slice/runner.service", false},
	} {
		if got := insideCgroup(test.dir, test.path); got != test.want {
			t.Errorf("insideCgroup(%q, %q) = %v, want %v", test.dir, test.path, got, test.want)
		}
	}
}
