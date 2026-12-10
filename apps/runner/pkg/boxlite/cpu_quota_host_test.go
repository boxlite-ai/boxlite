// SPDX-License-Identifier: AGPL-3.0-only

package boxlite

import (
	"bytes"
	"errors"
	"fmt"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"sync/atomic"
	"testing"

	sdk "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/pkg/api/dto"
	"github.com/containerd/errdefs"
)

func TestCPUQuotaHostDelegation(t *testing.T) {
	if runtime.GOOS != "linux" {
		t.Skip("requires the Linux quota preflight")
	}
	procRoot, cgroupRoot := t.TempDir(), t.TempDir()
	base := "/user.slice/user-1000.slice/user@1000.service"
	boxes := filepath.Join(cgroupRoot, base, "boxlite")
	write := func(path, value string) {
		t.Helper()
		if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(path, []byte(value), 0o644); err != nil {
			t.Fatal(err)
		}
	}
	write(filepath.Join(cgroupRoot, "cgroup.controllers"), "cpu memory pids")
	write(filepath.Join(boxes, "cgroup.controllers"), "memory pids")
	write(filepath.Join(procRoot, "self/cgroup"), "0::"+base+"-other/runner\n")
	if err := cpuQuotaHost(procRoot, cgroupRoot, 1000); err == nil || !strings.Contains(err.Error(), "cannot join") {
		t.Fatalf("Runner outside delegated cgroup: %v", err)
	}
	write(filepath.Join(procRoot, "self/cgroup"), "0::"+base+"/runner\n")
	if err := cpuQuotaHost(procRoot, cgroupRoot, 1000); err == nil || !strings.Contains(err.Error(), "not delegated") {
		t.Fatalf("missing CPU controller: %v", err)
	}
	write(filepath.Join(boxes, "cgroup.controllers"), "cpu memory pids")
	control := filepath.Join(boxes, "cgroup.subtree_control")
	write(control, "memory pids")
	if err := cpuQuotaHost(procRoot, cgroupRoot, 1000); err == nil || !strings.Contains(err.Error(), "cgroup.kill") {
		t.Fatalf("missing cgroup.kill: %v", err)
	}
	write(filepath.Join(boxes, "cgroup.kill"), "")
	if err := cpuQuotaHost(procRoot, cgroupRoot, 1000); err != nil {
		t.Fatal(err)
	}
	if got, err := os.ReadFile(control); err != nil || string(got) != "+cpu" {
		t.Fatalf("CPU delegation write = %q, %v", got, err)
	}
}

func TestCPUQuotaHostRejectsCreateAndRecoverBeforeSideEffects(t *testing.T) {
	if runtime.GOOS != "linux" {
		t.Skip("requires the Linux quota preflight")
	}
	var logs bytes.Buffer
	refusal := errors.New("the CPU controller is not delegated")
	client := &Client{
		logger:           slog.New(slog.NewJSONHandler(&logs, nil)),
		testCpuQuotaHost: func() error { return refusal },
	}
	whole, fraction, outbound := 2.0, 0.125, true
	for _, cpus := range []*float64{nil, &whole, &fraction} {
		_, _, err := client.Create(t.Context(), dto.CreateBoxDTO{Id: "existing", CpuQuota: cpus, OutboundEnabled: &outbound})
		if !errdefs.IsFailedPrecondition(err) {
			t.Fatalf("Create: %v", err)
		}
		err = client.RecoverBox(t.Context(), "existing", dto.RecoverBoxDTO{CpuQuota: cpus, OutboundEnabled: &outbound})
		if !errdefs.IsFailedPrecondition(err) {
			t.Fatalf("Recover: %v", err)
		}
	}
	for _, field := range []string{`"operation":"create"`, `"operation":"recover"`, `"box_id":"existing"`, `"cpus":1`, `"cpus":2`, `"cpus":0.125`, refusal.Error()} {
		if !strings.Contains(logs.String(), field) {
			t.Errorf("missing %q in %s", field, logs.String())
		}
	}
}

func TestCPUQuotaHostStartRejectsStoppedBoxAndAllowsRunningBox(t *testing.T) {
	if runtime.GOOS != "linux" {
		t.Skip("requires the Linux quota preflight")
	}
	var running atomic.Bool
	var starts atomic.Int32
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		status := "stopped"
		if r.Method == http.MethodPost {
			starts.Add(1)
		}
		if running.Load() {
			status = "running"
		}
		w.Header().Set("Content-Type", "application/json")
		fmt.Fprintf(w, `{"box_id":"box-1","name":"box-1","status":%q,"created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-01T00:00:00Z","image":"alpine:latest","cpus":2,"memory_mib":128}`, status)
	}))
	defer server.Close()
	rt, err := sdk.NewRest(sdk.BoxliteRestOptions{URL: server.URL})
	if err != nil {
		t.Fatal(err)
	}
	var logs bytes.Buffer
	client := &Client{
		runtime:          rt,
		homeDir:          t.TempDir(),
		logger:           slog.New(slog.NewJSONHandler(&logs, nil)),
		boxes:            make(map[string]*sdk.Box),
		testCpuQuotaHost: func() error { return errors.New("the CPU controller is not delegated") },
	}
	defer client.Close()
	if _, err := client.Start(t.Context(), "box-1", nil, nil); !errdefs.IsFailedPrecondition(err) || starts.Load() != 0 {
		t.Fatalf("stopped Box: Start returned %v and called the SDK %d times", err, starts.Load())
	}
	running.Store(true)
	if _, err := client.Start(t.Context(), "box-1", nil, nil); err != nil {
		t.Fatalf("already-running Box: %v", err)
	}
	for _, field := range []string{`"operation":"start"`, `"box_id":"box-1"`, `"cpus":2`, "Box startup operation rejected", "Box startup operation completed"} {
		if !strings.Contains(logs.String(), field) {
			t.Errorf("missing %q in %s", field, logs.String())
		}
	}
}
