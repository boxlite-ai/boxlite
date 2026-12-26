//go:build boxlite_dev

// SPDX-License-Identifier: AGPL-3.0-only

package boxlite

import (
	"encoding/json"
	"net/http"
	"os"
	"path/filepath"
	"strings"
	"testing"

	sdk "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/pkg/api/dto"
)

func TestCreateKeepsVmmAcrossPolicyChanges(t *testing.T) {
	for _, tc := range []struct {
		name      string
		runnerVmm string
		request   bool
		want      sdk.Vmm
	}{
		{"libkrun", "", false, sdk.VmmLibkrun},
		{"native", "", true, sdk.VmmNative},
		{"runner default", "native", false, sdk.VmmNative},
	} {
		t.Run(tc.name, func(t *testing.T) {
			ctx := t.Context()
			cfg := ClientConfig{HomeDir: t.TempDir(), ExperimentalFeatures: "nested-virtualization"}
			if tc.runnerVmm != "" {
				cfg.VMM = tc.runnerVmm
				cfg.KernelPath = filepath.Join(t.TempDir(), "kernel.bin")
				if err := os.WriteFile(cfg.KernelPath, []byte("raw-kernel-fixture"), 0600); err != nil {
					t.Fatal(err)
				}
			}
			request := dto.CreateBoxDTO{
				Id: "policy-replay", Image: "alpine:latest", OutboundEnabled: boolPtr(false),
				SkipStart: boolPtr(true), NestedVirtualization: true,
			}
			if tc.request {
				if err := json.Unmarshal([]byte(`{"nativeVmm":true}`), &request); err != nil {
					t.Fatal(err)
				}
			}
			var firstID string
			for attempt := range 2 {
				client, err := NewClient(ctx, cfg)
				if err != nil {
					skipOrFailRuntimeStart(t, err)
				}
				id, _, err := client.Create(ctx, request)
				if err != nil {
					client.Close()
					t.Fatal(err)
				}
				info, err := client.runtime.GetInfo(ctx, id)
				if attempt == 1 {
					// Adopting the saved engine must retain GetOrCreate's privilege check.
					request.Privileged = true
					if _, _, replayErr := client.Create(ctx, request); replayErr == nil || !strings.Contains(replayErr.Error(), "privileged") {
						t.Errorf("expected privilege mismatch on replay, got %v", replayErr)
					}
				}
				if closeErr := client.Close(); closeErr != nil {
					t.Fatal(closeErr)
				}
				if err != nil || info.Vmm != tc.want || (attempt != 0 && id != firstID) {
					t.Fatalf("attempt %d: saved box %+v, first id %q, want %s: %v", attempt, info, firstID, tc.want, err)
				}
				firstID = id
				cfg.VMM = ""
				request.NativeVmm = tc.want == sdk.VmmLibkrun
			}
		})
	}
}

func TestCreateRejectsAmbiguousRuntimeID(t *testing.T) {
	ctx := t.Context()
	client, err := NewClient(ctx, ClientConfig{HomeDir: t.TempDir()})
	if err != nil {
		skipOrFailRuntimeStart(t, err)
	}
	defer client.Close()
	request := dto.CreateBoxDTO{
		Id: "saved", Image: "alpine:latest", OutboundEnabled: boolPtr(false), SkipStart: boolPtr(true),
	}
	id, _, err := client.Create(ctx, request)
	if err != nil {
		t.Fatal(err)
	}
	// GetInfo can match the first Box by ID while GetOrCreate would allocate by name.
	request.Id = id
	if _, _, err := client.Create(ctx, request); err == nil || !strings.Contains(err.Error(), "different Box") {
		t.Fatalf("expected ambiguous VMM lookup to fail, got %v", err)
	}
}

func TestCreateVmmLookupFailureStopsAllocation(t *testing.T) {
	for _, want := range []string{"lookup saved VMM", "unknown saved VMM"} {
		t.Run(want, func(t *testing.T) {
			client := checkpointRESTClient(t, func(w http.ResponseWriter, r *http.Request) {
				if r.Method != http.MethodGet || r.URL.Path != "/v1/boxes/public" {
					t.Errorf("unexpected request %s %s", r.Method, r.URL)
				}
				if want == "unknown saved VMM" {
					writeClientBox(w, "configured")
					return
				}
				http.Error(w, "lookup unavailable", http.StatusServiceUnavailable)
			})
			_, _, err := client.Create(t.Context(), dto.CreateBoxDTO{
				Id: "public", Image: "alpine:latest", NativeVmm: true,
				OutboundEnabled: boolPtr(false), SkipStart: boolPtr(true),
			})
			if err == nil || !strings.Contains(err.Error(), want) {
				t.Fatalf("expected %s, got %v", want, err)
			}
		})
	}
}
