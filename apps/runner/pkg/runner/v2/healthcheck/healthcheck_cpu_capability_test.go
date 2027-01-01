// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package healthcheck

import (
	"context"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"slices"
	"testing"

	apiclient "github.com/boxlite-ai/boxlite/libs/api-client-go"
	"github.com/boxlite-ai/runner/pkg/api/dto"
	blclient "github.com/boxlite-ai/runner/pkg/boxlite"
)

func TestHealthcheckCPUMetadataAndMemoryCheckpointCapabilityWireContract(t *testing.T) {
	baseCaps := dto.CompiledCapabilities()
	toAny := func(items []string) []any {
		out := make([]any, len(items))
		for i, item := range items {
			out[i] = item
		}
		return out
	}

	fullCPU := blclient.HostCPUIdentity{
		Model:       "Intel(R) Xeon(R) Platinum 8375C CPU @ 2.90GHz",
		Fingerprint: "v1:x86_64:GenuineIntel:f6m106s6:3ab310024e7909bf",
	}

	cases := []struct {
		name                    string
		cpu                     blclient.HostCPUIdentity
		memoryCheckpointEnabled bool
		wantCaps                []string
		wantModel               string
		wantFingerprint         string
	}{
		{
			name:                    "enabled with valid cpu",
			cpu:                     fullCPU,
			memoryCheckpointEnabled: true,
			wantCaps:                append(slices.Clone(baseCaps), "memory_checkpoint"),
			wantModel:               fullCPU.Model,
			wantFingerprint:         fullCPU.Fingerprint,
		},
		{
			name:                    "disabled with valid cpu",
			cpu:                     fullCPU,
			memoryCheckpointEnabled: false,
			wantCaps:                baseCaps,
			wantModel:               fullCPU.Model,
			wantFingerprint:         fullCPU.Fingerprint,
		},
		{
			name:                    "enabled without model omits model and capability",
			cpu:                     blclient.HostCPUIdentity{Fingerprint: fullCPU.Fingerprint},
			memoryCheckpointEnabled: true,
			wantCaps:                baseCaps,
			wantFingerprint:         fullCPU.Fingerprint,
		},
		{
			name:                    "enabled without fingerprint omits fingerprint and capability",
			cpu:                     blclient.HostCPUIdentity{Model: fullCPU.Model},
			memoryCheckpointEnabled: true,
			wantCaps:                baseCaps,
			wantModel:               fullCPU.Model,
		},
		{
			name:                    "enabled with empty cpu omits both and capability",
			cpu:                     blclient.HostCPUIdentity{},
			memoryCheckpointEnabled: true,
			wantCaps:                baseCaps,
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			payloads := make(chan map[string]any, 1)
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				if r.Method != http.MethodPost || r.URL.Path != "/runners/healthcheck" || r.URL.RawQuery != "" {
					t.Errorf("unexpected healthcheck request: %s %s", r.Method, r.RequestURI)
				}
				for _, name := range []string{"Content-Type", "Accept"} {
					if got := r.Header.Get(name); got != "application/json" {
						t.Errorf("%s = %q, want application/json", name, got)
					}
				}
				var payload map[string]any
				if err := json.NewDecoder(r.Body).Decode(&payload); err != nil {
					t.Error(err)
					w.WriteHeader(http.StatusBadRequest)
					return
				}
				payloads <- payload
				w.WriteHeader(http.StatusNoContent)
			}))
			t.Cleanup(server.Close)

			config := apiclient.NewConfiguration()
			config.Servers = apiclient.ServerConfigurations{{URL: server.URL}}
			client := apiclient.NewAPIClient(config)
			service := &Service{client: client, domain: "runner.test", apiPort: 8080, proxyPort: 8081}
			report := service.newHealthcheckForHost(false, tc.cpu, tc.memoryCheckpointEnabled)

			if _, _, err := client.RunnersAPI.RunnerHealthcheck(context.Background()).RunnerHealthcheck(*report).Execute(); err != nil {
				t.Fatal(err)
			}

			payload := <-payloads
			gotCaps, present := payload["capabilities"].([]any)
			wantCaps := toAny(tc.wantCaps)
			if !present || !slices.Equal(gotCaps, wantCaps) {
				t.Fatalf("capabilities = %v (present=%t), want %v", gotCaps, present, wantCaps)
			}

			gotModel, modelPresent := payload["cpuModel"]
			if tc.wantModel == "" {
				if modelPresent {
					t.Fatalf("expected cpuModel omitted, got %v", gotModel)
				}
			} else if !modelPresent || gotModel != tc.wantModel {
				t.Fatalf("cpuModel = %v (present=%t), want %q", gotModel, modelPresent, tc.wantModel)
			}

			gotFP, fpPresent := payload["cpuFingerprint"]
			if tc.wantFingerprint == "" {
				if fpPresent {
					t.Fatalf("expected cpuFingerprint omitted, got %v", gotFP)
				}
			} else if !fpPresent || gotFP != tc.wantFingerprint {
				t.Fatalf("cpuFingerprint = %v (present=%t), want %q", gotFP, fpPresent, tc.wantFingerprint)
			}
		})
	}
}
