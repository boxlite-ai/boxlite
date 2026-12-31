//go:build boxlite_dev && boxlite_integration && linux && amd64

// SPDX-License-Identifier: AGPL-3.0-only

package boxlite

import (
	"context"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	sdk "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/pkg/api/dto"
)

func TestIntegrationRunnerNativeVmm(t *testing.T) {
	useVolumeMountBasePath(t, t.TempDir())
	ctx, cancel := context.WithTimeout(t.Context(), 3*time.Minute)
	defer cancel()
	// A readable but unbootable Cloud kernel makes any override observable.
	cfg := ClientConfig{HomeDir: t.TempDir(), KernelPath: filepath.Join(t.TempDir(), "kernel.bin")}
	if err := os.WriteFile(cfg.KernelPath, []byte("invalid kernel"), 0600); err != nil {
		t.Fatal(err)
	}
	image := "alpine:latest"
	if registry := os.Getenv("BOXLITE_TEST_REGISTRY"); registry != "" {
		cfg.InsecureRegistries = []string{registry}
		image = registry + "/library/" + image
	}
	client, err := NewClient(ctx, cfg)
	if err != nil {
		t.Fatal(err)
	}
	defer client.Close()
	destroy := func(t *testing.T, name string) {
		t.Helper()
		cleanup, cancel := context.WithTimeout(context.Background(), 30*time.Second)
		defer cancel()
		if err := client.Destroy(cleanup, name); err != nil {
			t.Errorf("destroy %s: %v", name, err)
		}
	}
	client.testAgentRoot = t.TempDir()
	installOpenCodeFixture(t, client.testAgentRoot)
	const name = "native-boot"
	request := dto.CreateBoxDTO{
		Id: name, Image: image, NativeVmm: true, OutboundEnabled: boolPtr(true),
		CpuQuota: cpuQuota(1), MemoryQuota: 1, StorageQuota: 2,
		Entrypoint: []string{"sleep"}, Cmd: []string{"infinity"},
	}
	id, _, err := client.Create(ctx, request)
	if id != "" {
		defer destroy(t, name)
	}
	if err != nil {
		t.Fatal(err)
	}
	for boot, command := range []string{"echo ready > /root/probe", `test "$(cat /root/probe)" = ready`} {
		if boot == 1 {
			if err := client.Stop(ctx, name, false); err != nil {
				t.Fatal(err)
			}
			if _, err := client.Start(ctx, name, dto.StartBoxOptions{}); err != nil {
				t.Fatal(err)
			}
		}
		info, err := client.runtime.GetInfo(ctx, name)
		if err != nil || info.Vmm != sdk.VmmNative || info.ID != id {
			t.Fatalf("boot %d: expected Native box %s, got %+v: %v", boot, id, info, err)
		}
		result, err := client.Exec(ctx, name, "sh", "-ec", `
test -x /opt/boxlite/agents/opencode/opencode
if touch /opt/boxlite/agents/write-test; then exit 1; fi
grep -q '^[^[:space:]]*[[:space:]]*00000000[[:space:]]' /proc/net/route
`+command)
		if err != nil || result.ExitCode != 0 {
			t.Fatalf("boot %d: guest command failed: %+v, %v", boot, result, err)
		}
	}
	t.Run("failed start keeps Native allocation", func(t *testing.T) {
		request.Id = "failed-native"
		request.Entrypoint = []string{"/missing-entrypoint"}
		request.Cmd = nil
		id, _, err := client.Create(ctx, request)
		defer destroy(t, request.Id)
		if id == "" || err == nil || !strings.Contains(err.Error(), "/missing-entrypoint") {
			t.Fatalf("expected a missing entrypoint after allocation, got %q, %v", id, err)
		}
		info, err := client.runtime.GetInfo(ctx, request.Id)
		if err != nil || info.ID != id || info.Vmm != sdk.VmmNative {
			t.Fatalf("expected the original Native box %s, got %+v: %v", id, info, err)
		}
	})
}
