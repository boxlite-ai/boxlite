package healthcheck

import (
	"context"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"reflect"
	"testing"

	apiclient "github.com/boxlite-ai/boxlite/libs/api-client-go"
	blclient "github.com/boxlite-ai/runner/pkg/boxlite"
)

func TestHealthcheckCapabilitiesWireContract(t *testing.T) {
	if (&blclient.Client{}).MemoryCheckpointEnabled() {
		t.Fatal("uninitialized BoxLite client must not advertise memory_checkpoint")
	}
	for _, tc := range []struct {
		name     string
		boxlite  *blclient.Client
		build    func(*Service) *apiclient.RunnerHealthcheck
		wantCaps []string
	}{
		{
			name:     "nil boxlite client fails closed",
			build:    func(s *Service) *apiclient.RunnerHealthcheck { return s.newHealthcheck(false) },
			wantCaps: []string{"filestore", "direct-create-v1", "volume-mount-options", "sync-exec", "checkpoint-migration"},
		},
		{
			name:     "uninitialized boxlite client fails closed",
			boxlite:  &blclient.Client{},
			build:    func(s *Service) *apiclient.RunnerHealthcheck { return s.newHealthcheck(false) },
			wantCaps: []string{"filestore", "direct-create-v1", "volume-mount-options", "sync-exec", "checkpoint-migration"},
		},
		{
			name:     "memory checkpoint disabled",
			build:    func(s *Service) *apiclient.RunnerHealthcheck { return s.newHealthcheckWithCapabilities(false, false) },
			wantCaps: []string{"filestore", "direct-create-v1", "volume-mount-options", "sync-exec", "checkpoint-migration"},
		},
		{
			name:     "memory checkpoint enabled",
			build:    func(s *Service) *apiclient.RunnerHealthcheck { return s.newHealthcheckWithCapabilities(false, true) },
			wantCaps: []string{"filestore", "direct-create-v1", "volume-mount-options", "sync-exec", "checkpoint-migration", "memory_checkpoint"},
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			payloads := make(chan map[string]any, 1)
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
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
			service := &Service{client: client, domain: "runner.test", apiPort: 8080, proxyPort: 8081, boxlite: tc.boxlite}
			healthcheck := tc.build(service)

			if _, _, err := client.RunnersAPI.RunnerHealthcheck(context.Background()).RunnerHealthcheck(*healthcheck).Execute(); err != nil {
				t.Fatal(err)
			}
			payload := <-payloads
			rawCaps, present := payload["capabilities"].([]any)
			if !present || len(rawCaps) != len(tc.wantCaps) {
				t.Fatalf("capabilities = %v (present=%t), want %v; body = %v", rawCaps, present, tc.wantCaps, payload)
			}
			gotCaps := make([]string, len(rawCaps))
			for i, c := range rawCaps {
				s, ok := c.(string)
				if !ok {
					t.Fatalf("capabilities[%d] = %T (%v), want string; body = %v", i, c, c, payload)
				}
				gotCaps[i] = s
			}
			if !reflect.DeepEqual(gotCaps, tc.wantCaps) {
				t.Fatalf("capabilities = %v, want %v; body = %v", gotCaps, tc.wantCaps, payload)
			}
		})
	}
}

func TestCapabilitiesFor(t *testing.T) {
	tests := []struct {
		memoryCheckpointEnabled bool
		want                    []string
	}{
		{memoryCheckpointEnabled: true, want: []string{"filestore", "direct-create-v1", "volume-mount-options", "sync-exec", "checkpoint-migration", "memory_checkpoint"}},
		{memoryCheckpointEnabled: false, want: []string{"filestore", "direct-create-v1", "volume-mount-options", "sync-exec", "checkpoint-migration"}},
	}
	for _, tc := range tests {
		got := capabilitiesFor(tc.memoryCheckpointEnabled)
		if !reflect.DeepEqual(got, tc.want) {
			t.Fatalf("capabilitiesFor(%t) = %v, want %v", tc.memoryCheckpointEnabled, got, tc.want)
		}
	}
}

func TestHealthcheckCapabilityWireContract(t *testing.T) {
	for _, field := range []string{"supportsPrivileged", "nestedVirtualizationEnabled"} {
		disabled, enabled := false, true
		for _, tc := range []struct {
			name       string
			privileged *bool
		}{
			{"omitted", nil},
			{"explicit false", &disabled},
			{"explicit true", &enabled},
		} {
			t.Run(field+"/"+tc.name, func(t *testing.T) {
				payloads := make(chan map[string]any, 1)
				server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
					if r.Method != http.MethodPost || r.URL.Path != "/runners/healthcheck" {
						t.Errorf("unexpected request: %s %s", r.Method, r.URL.Path)
					}
					if got := r.Header.Get("Content-Type"); got != "application/json" {
						t.Errorf("Content-Type = %q, want application/json", got)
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
				healthcheck := apiclient.NewRunnerHealthcheck("wire-contract-test")
				if tc.privileged != nil {
					switch field {
					case "supportsPrivileged":
						healthcheck.SetSupportsPrivileged(*tc.privileged)
					case "nestedVirtualizationEnabled":
						healthcheck.SetNestedVirtualizationEnabled(*tc.privileged)
					}
				}
				if _, _, err := client.RunnersAPI.RunnerHealthcheck(context.Background()).RunnerHealthcheck(*healthcheck).Execute(); err != nil {
					t.Fatal(err)
				}
				payload := <-payloads
				if payload["appVersion"] != "wire-contract-test" {
					t.Fatalf("appVersion = %v", payload["appVersion"])
				}
				got, present := payload[field]
				if tc.privileged == nil {
					if present || len(payload) != 1 {
						t.Fatalf("unset option changed the request body: %v", payload)
					}
				} else if !present || got != *tc.privileged || len(payload) != 2 {
					t.Fatalf("supportsPrivileged = %v (present=%t), want %t; body = %v", got, present, *tc.privileged, payload)
				}
			})
		}
	}
}
