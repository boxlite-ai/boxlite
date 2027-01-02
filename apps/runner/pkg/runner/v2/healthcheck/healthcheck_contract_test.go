package healthcheck

import (
	"context"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"os"
	"slices"
	"testing"

	apiclient "github.com/boxlite-ai/boxlite/libs/api-client-go"
)

func TestHealthcheckWithoutProxyChannel(t *testing.T) {
	for _, address := range []string{"http://runner.test/api", "https://runner.test/api"} {
		config := apiclient.NewConfiguration()
		config.Servers = apiclient.ServerConfigurations{{URL: address}}
		if address == "http://runner.test/api" {
			config.AddDefaultHeader("Authorization", "Bearer "+t.Name())
		}
		s := &Service{client: apiclient.NewAPIClient(config)}
		got := s.newHealthcheck(false).GetCapabilities()
		if slices.Contains(got, "outbound-proxy-v2") || !slices.Contains(got, "extended-outbound") {
			t.Fatalf("%s reported %v", address, got)
		}
	}
}

func TestHealthcheckCapabilitiesWireContract(t *testing.T) {
	t.Setenv("GCP_PROJECT_ID", "")
	t.Setenv("BOXLITE_GUEST_DUAL_STACK", "")
	t.Setenv("BOXLITE_GCP_NETWORK", "")
	if err := os.Unsetenv("BOXLITE_GCP_NETWORK"); err != nil {
		t.Fatal(err)
	}
	payloads := make(chan map[string]any, 1)
	server := httptest.NewTLSServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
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
	config.HTTPClient = server.Client()
	config.AddDefaultHeader("Authorization", "Bearer "+t.Name())
	client := apiclient.NewAPIClient(config)
	service := &Service{client: client, domain: "runner.test", apiPort: 8080, proxyPort: 8081}
	healthcheck := service.newHealthcheck(false)

	if _, _, err := client.RunnersAPI.RunnerHealthcheck(context.Background()).RunnerHealthcheck(*healthcheck).Execute(); err != nil {
		t.Fatal(err)
	}
	payload := <-payloads
	got, present := payload["capabilities"].([]any)
	want := []any{"filestore", "direct-create-v1", "volume-mount-options", "sync-exec", "checkpoint-migration-v2", "extended-outbound", "box-resize", "runtime-mounts", "outbound-proxy-v2"}
	if !present || !slices.Equal(got, want) {
		t.Fatalf("capabilities = %v (present=%t), want %v; body = %v", got, present, want, payload)
	}
	for _, enabled := range []string{"1", "0", "1"} {
		t.Setenv("BOXLITE_GUEST_DUAL_STACK", enabled)
		if _, _, err := client.RunnersAPI.RunnerHealthcheck(t.Context()).RunnerHealthcheck(*service.newHealthcheck(false)).Execute(); err != nil {
			t.Fatal(err)
		}
		got := (<-payloads)["capabilities"].([]any)
		if !slices.Contains(got, any("outbound-proxy-v2")) {
			t.Fatalf("proxy capability lost on dual-stack setting %s: %v", enabled, got)
		}
		if slices.Contains(got, any("extended_dual_stack")) != (enabled == "1") {
			t.Fatalf("live capability did not follow %s: %v", enabled, got)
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
