// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package config

import (
	"errors"
	"maps"
	"os"
	"os/exec"
	"reflect"
	"strings"
	"syscall"
	"testing"
	"time"
)

func cleanConfig(t *testing.T) {
	t.Helper()
	previous := config
	config = nil
	t.Cleanup(func() { config = previous })

	// An empty value is not the same as an absent variable for envconfig defaults.
	for _, field := range reflect.VisibleFields(reflect.TypeFor[Config]()) {
		key := field.Tag.Get("envconfig")
		if _, set := os.LookupEnv(key); set {
			t.Setenv(key, "")
			if err := os.Unsetenv(key); err != nil {
				t.Fatal(err)
			}
		}
	}
	t.Setenv("SERVER_URL", "")
	t.Setenv("API_TOKEN", "")
	t.Setenv("RUNNER_DOMAIN", "runner.example.test")
}

func TestGetConfigLegacyCredentialsAndDefaults(t *testing.T) {
	cleanConfig(t)
	t.Setenv("SERVER_URL", "https://legacy.example.test")
	t.Setenv("API_TOKEN", "legacy-token")
	t.Setenv("REGISTRY_PROXY_HOST", "registry.example.test")
	cfg, err := GetConfig()
	if err != nil {
		t.Fatal(err)
	}
	if cfg.BoxliteApiUrl != "https://legacy.example.test" || cfg.ApiToken != "legacy-token" || cfg.RegistryProxyPassword != cfg.ApiToken {
		t.Error("legacy credentials did not reach both the API and the registry proxy")
	}
	if cfg.ApiPort != 8080 || cfg.ApiVersion != 2 || cfg.Domain != "runner.example.test" {
		t.Errorf("API defaults: port=%d version=%d domain=%q", cfg.ApiPort, cfg.ApiVersion, cfg.Domain)
	}
	if cfg.PollTimeout != 30*time.Second || cfg.PollLimit != 10 || !cfg.VolumeCleanupDryRun {
		t.Errorf("poll timeout=%v limit=%d cleanup dry run=%t", cfg.PollTimeout, cfg.PollLimit, cfg.VolumeCleanupDryRun)
	}
}

func TestGetConfigAutoResizeIsOptIn(t *testing.T) {
	for _, tc := range []struct {
		name    string
		enabled string
		want    bool
	}{
		{name: "disabled by default", want: false},
		{name: "enabled explicitly", enabled: "1", want: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			cleanConfig(t)
			t.Setenv("BOXLITE_API_URL", "https://api.example.test")
			t.Setenv("BOXLITE_RUNNER_TOKEN", "runner-token")
			t.Setenv("RUNNER_DOMAIN", "127.0.0.1")
			if tc.enabled != "" {
				t.Setenv("BOXLITE_AUTO_RESIZE", tc.enabled)
			}

			cfg, err := GetConfig()
			if err != nil {
				t.Fatal(err)
			}
			if cfg.AutoResizeEnabled != tc.want {
				t.Fatalf("AutoResizeEnabled=%t, want %t", cfg.AutoResizeEnabled, tc.want)
			}
		})
	}
}

func TestGetConfigPrefersAndCachesRunnerSettings(t *testing.T) {
	cleanConfig(t)
	t.Setenv("SERVER_URL", "https://legacy.example.test")
	t.Setenv("API_TOKEN", "legacy-token")
	t.Setenv("BOXLITE_API_URL", "https://api.example.test")
	t.Setenv("BOXLITE_RUNNER_TOKEN", "runner-token")
	t.Setenv("API_PORT", "9090")
	t.Setenv("ENVIRONMENT", "staging")
	t.Setenv("POLL_LIMIT", "100")
	t.Setenv("VOLUME_CLEANUP_INTERVAL", "10s")
	cfg, err := GetConfig()
	if err != nil {
		t.Fatal(err)
	}
	if cfg.BoxliteApiUrl != "https://api.example.test" || cfg.ApiToken != "runner-token" || cfg.ApiPort != 9090 {
		t.Error("explicit runner settings did not override legacy settings and defaults")
	}
	if cfg.PollLimit != 100 || cfg.VolumeCleanupInterval != 10*time.Second {
		t.Errorf("poll limit=%d cleanup interval=%v", cfg.PollLimit, cfg.VolumeCleanupInterval)
	}
	t.Setenv("ENVIRONMENT", "changed")
	if again, err := GetConfig(); err != nil || again != cfg || GetEnvironment() != "staging" {
		t.Errorf("expected cached startup config, environment=%q err=%v", GetEnvironment(), err)
	}
}

func TestGetConfigRejectsInvalidSettings(t *testing.T) {
	for _, tc := range []struct{ key, value, want string }{
		{"BOXLITE_API_URL", "", "BOXLITE_API_URL or SERVER_URL is required"},
		{"BOXLITE_RUNNER_TOKEN", "", "BOXLITE_RUNNER_TOKEN or API_TOKEN is required"},
		{"API_PORT", "not-a-port", "API_PORT"},
		{"RUNNER_DOMAIN", "https://invalid.test", "Domain"},
		{"POLL_LIMIT", "0", "PollLimit"},
		{"POLL_LIMIT", "101", "PollLimit"},
		{"VOLUME_CLEANUP_INTERVAL", "9s", "VolumeCleanupInterval"},
		{"VOLUME_STORAGE_BACKEND", "unknown", "VolumeStorageBackend"},
		{"BOXLITE_VMM", "firecracker", "BOXLITE_VMM"},
		{"BOXLITE_VMM", "Native", "BOXLITE_VMM"},
	} {
		t.Run(tc.key+"="+tc.value, func(t *testing.T) {
			cleanConfig(t)
			t.Setenv("BOXLITE_API_URL", "https://api.example.test")
			t.Setenv("BOXLITE_RUNNER_TOKEN", "runner-token")
			t.Setenv(tc.key, tc.value)
			if got, err := GetConfig(); got != nil || err == nil || !strings.Contains(err.Error(), tc.want) {
				t.Fatalf("want nil config and error containing %q, got config present=%t err=%v", tc.want, got != nil, err)
			}
		})
	}
}

func TestGetOtelHeaders(t *testing.T) {
	cfg := Config{OtelHeaders: " tenant = first, ,malformed, auth = token== , tenant = last , empty=,"}
	want := map[string]string{"tenant": "last", "auth": "token==", "empty": ""}
	if got := cfg.GetOtelHeaders(); !maps.Equal(got, want) {
		t.Errorf("headers = %v, want %v", got, want)
	}
}

func TestGetConfigReportsDomainDiscoveryFailure(t *testing.T) {
	// Limit descriptors only in the child so discovery fails before opening
	// a socket, independently of the host's interfaces or default route.
	if os.Getenv("BOXLITE_TEST_NO_SOCKETS") != "1" {
		cmd := exec.CommandContext(t.Context(), os.Args[0], "-test.run=^TestGetConfigReportsDomainDiscoveryFailure$")
		cmd.Env = []string{"BOXLITE_TEST_NO_SOCKETS=1", "BOXLITE_API_URL=http://127.0.0.1", "BOXLITE_RUNNER_TOKEN=test-token"}
		if dir := os.Getenv("GOCOVERDIR"); dir != "" {
			cmd.Env = append(cmd.Env, "GOCOVERDIR="+dir)
			cmd.Args = append(cmd.Args, "-test.gocoverdir="+dir)
		}
		if output, err := cmd.CombinedOutput(); err != nil {
			t.Fatalf("domain discovery: %v\n%s", err, output)
		}
		return
	}

	var original syscall.Rlimit
	if err := syscall.Getrlimit(syscall.RLIMIT_NOFILE, &original); err != nil {
		t.Fatal(err)
	}
	if err := syscall.Setrlimit(syscall.RLIMIT_NOFILE, &syscall.Rlimit{Cur: 0, Max: original.Max}); err != nil {
		t.Fatal(err)
	}
	cfg, err := GetConfig()
	if restoreErr := syscall.Setrlimit(syscall.RLIMIT_NOFILE, &original); restoreErr != nil {
		t.Fatal(restoreErr)
	}
	if cfg != nil || !errors.Is(err, syscall.EMFILE) {
		t.Fatalf("want nil config and wrapped socket error, got config present=%t err=%v", cfg != nil, err)
	}
}

func TestDirectCreateJobCacheCapacityDefaultsTo2048(t *testing.T) {
	cleanConfig(t)
	t.Setenv("BOXLITE_API_URL", "https://api.example.test")
	t.Setenv("BOXLITE_RUNNER_TOKEN", "test-runner")
	t.Setenv("RUNNER_DOMAIN", "127.0.0.1")
	got, err := GetConfig()
	if err != nil {
		t.Fatal(err)
	}
	if got.DirectCreateJobCacheCapacity != 2048 {
		t.Fatalf("default capacity=%d, want 2048", got.DirectCreateJobCacheCapacity)
	}
}

func TestDirectCreateJobCacheCapacityEnvOverride(t *testing.T) {
	cleanConfig(t)
	t.Setenv("BOXLITE_API_URL", "https://api.example.test")
	t.Setenv("BOXLITE_RUNNER_TOKEN", "test-runner")
	t.Setenv("RUNNER_DOMAIN", "127.0.0.1")
	t.Setenv("DIRECT_CREATE_JOB_CACHE_CAPACITY", "1024")
	got, err := GetConfig()
	if err != nil {
		t.Fatal(err)
	}
	if got.DirectCreateJobCacheCapacity != 1024 {
		t.Fatalf("override capacity=%d, want 1024", got.DirectCreateJobCacheCapacity)
	}
}

func TestTheRegistryProxyLoginDefaultsToTheRunnersOwnKey(t *testing.T) {
	config := &Config{ApiToken: "runner-key", RegistryProxyHost: "registry-proxy.example"}

	defaultRegistryProxyLogin(config)

	if config.RegistryProxyPassword != "runner-key" || config.RegistryProxyUsername != "runner" {
		t.Errorf("login = %q/%q, want runner/runner-key", config.RegistryProxyUsername, config.RegistryProxyPassword)
	}
}

func TestAnExplicitRegistryProxyLoginIsKept(t *testing.T) {
	config := &Config{
		ApiToken:              "runner-key",
		RegistryProxyHost:     "registry-proxy.example",
		RegistryProxyUsername: "someone",
		RegistryProxyPassword: "set-on-purpose",
	}

	defaultRegistryProxyLogin(config)

	if config.RegistryProxyPassword != "set-on-purpose" || config.RegistryProxyUsername != "someone" {
		t.Errorf("login = %q/%q, want the configured one", config.RegistryProxyUsername, config.RegistryProxyPassword)
	}
}

func TestWithoutARegistryProxyNoLoginIsMadeUp(t *testing.T) {
	// The runner's key must not become a registry credential for no host: the
	// proxy's entry is the one exception to a runner holding none.
	config := &Config{ApiToken: "runner-key"}

	defaultRegistryProxyLogin(config)

	if config.RegistryProxyPassword != "" || config.RegistryProxyUsername != "" {
		t.Errorf("login = %q/%q with no proxy, want none", config.RegistryProxyUsername, config.RegistryProxyPassword)
	}
}

func TestGetConfigBoxliteVMM(t *testing.T) {
	for _, tc := range []struct {
		name string
		raw  string
		want string
	}{
		{name: "unset defaults to empty", raw: "", want: ""},
		{name: "whitespace defaults to empty", raw: "   ", want: ""},
		{name: "libkrun", raw: "libkrun", want: "libkrun"},
		{name: "native trimmed", raw: " native ", want: "native"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			cleanConfig(t)
			t.Setenv("BOXLITE_API_URL", "https://api.example.test")
			t.Setenv("BOXLITE_RUNNER_TOKEN", "runner-token")
			t.Setenv("BOXLITE_VMM", tc.raw)
			cfg, err := GetConfig()
			if err != nil {
				t.Fatalf("GetConfig() unexpected error: %v", err)
			}
			if cfg.BoxliteVMM != tc.want {
				t.Fatalf("cfg.BoxliteVMM = %q, want %q", cfg.BoxliteVMM, tc.want)
			}
		})
	}
}
