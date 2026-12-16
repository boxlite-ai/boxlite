//go:build boxlite_dev

package boxlite

import (
	"crypto/sha256"
	"errors"
	"fmt"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"testing"

	sdk "github.com/boxlite-ai/boxlite/sdks/go"

	"github.com/boxlite-ai/runner/pkg/api/dto"
)

func TestNestedVirtualizationRunnerCombinesKernelAndNesting(t *testing.T) {
	for _, test := range []struct {
		name       string
		privileged bool
	}{{"ordinary", false}, {"privileged", true}} {
		var probeHome string
		t.Run(test.name, func(t *testing.T) {
			t.Chdir(t.TempDir())
			kernel := filepath.Join(t.TempDir(), "kernel.bin")
			if err := os.WriteFile(kernel, []byte("raw-kernel-fixture"), 0600); err != nil {
				t.Fatal(err)
			}
			cfg := ClientConfig{HomeDir: t.TempDir(), KernelPath: kernel, ExperimentalFeatures: "nested-virtualization"}
			request := dto.CreateBoxDTO{
				Id: "combined", Image: "alpine:latest", CpuQuota: cpuQuota(2),
				SkipStart: boolPtr(true), OutboundEnabled: boolPtr(false),
				NestedVirtualization: true, Privileged: test.privileged,
			}
			// Native REST validation checks the actual advanced options before I/O.
			// Losing the kernel while adding nesting would report nesting instead.
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				http.NotFound(w, r)
			}))
			defer server.Close()
			rest, err := sdk.NewRest(sdk.BoxliteRestOptions{URL: server.URL})
			if err != nil {
				t.Fatal(err)
			}
			probe := &Client{
				runtime:                     rest,
				homeDir:                     t.TempDir(),
				kernelPath:                  kernel,
				nestedVirtualizationAllowed: true,
			}
			probeHome = probe.homeDir
			_, _, forwardedErr := probe.Create(t.Context(), request)
			rest.Close()
			var nativeErr *sdk.Error
			if !errors.As(forwardedErr, &nativeErr) || nativeErr.Code != sdk.ErrUnsupported || !strings.Contains(forwardedErr.Error(), "custom kernels") {
				t.Fatalf("combined options lost the custom kernel: %v", forwardedErr)
			}
			if _, err := os.Stat(filepath.Join("work", "checkpoint-operations")); !errors.Is(err, os.ErrNotExist) {
				t.Fatalf("checkpoint storage escaped test home: %v", err)
			}
			lockPath := filepath.Join(probe.homeDir, "work", "checkpoint-operations", fmt.Sprintf("%x.lock", sha256.Sum256([]byte(request.Id))))
			if _, err := os.Stat(lockPath); err != nil {
				t.Fatalf("checkpoint lock missing from probe home: %v", err)
			}

			// Reopening and replaying retains saved kernel and privilege options.
			var firstID string
			for attempt := 0; attempt < 2; attempt++ {
				client, err := NewClient(t.Context(), cfg)
				if err != nil {
					if os.Getenv("BOXLITE_REQUIRE_NESTED_RUNTIME_TESTS") == "1" {
						t.Fatalf("combined feature qualification requires a local runtime: %v", err)
					}
					skipOrFailRuntimeStart(t, err)
				}
				t.Logf("host nesting enabled: %t", client.NestedVirtualizationEnabled())
				id, _, createErr := client.Create(t.Context(), request)
				closeErr := client.Close()
				if createErr != nil {
					t.Fatalf("combined create/replay %d: %v", attempt, createErr)
				}
				if closeErr != nil {
					t.Fatal(closeErr)
				}
				if id == "" || (attempt > 0 && id != firstID) {
					t.Fatalf("combined replay changed native ID: first=%q current=%q", firstID, id)
				}
				firstID = id
			}
		})
		if probeHome != "" {
			if _, err := os.Stat(probeHome); !errors.Is(err, os.ErrNotExist) {
				t.Errorf("probe home survived child cleanup: %v", err)
			}
		}
	}
}

func TestNestedVirtualizationRunnerKernelPreservesFeatureValidation(t *testing.T) {
	kernel := filepath.Join(t.TempDir(), "kernel.bin")
	if err := os.WriteFile(kernel, []byte("raw-kernel-fixture"), 0600); err != nil {
		t.Fatal(err)
	}
	client, err := NewClient(t.Context(), ClientConfig{
		HomeDir: t.TempDir(), KernelPath: kernel,
		ExperimentalFeatures: "nested-virtualization,unknown-startup-feature",
	})
	if client != nil {
		client.Close()
	}
	if err == nil || !strings.Contains(err.Error(), "unknown-startup-feature") {
		t.Fatalf("custom kernel must preserve startup feature validation: %v", err)
	}
}
