// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package config

import (
	"bytes"
	"encoding/json"
	"errors"
	"maps"
	"os"
	"slices"
	"testing"
)

func TestDefaultAppSnapshotsJSONSchemaAndValues(t *testing.T) {
	raw := DefaultAppSnapshotsJSON()

	var root map[string]any
	if err := json.Unmarshal([]byte(raw), &root); err != nil {
		t.Fatalf("DefaultAppSnapshotsJSON produced invalid JSON: %v", err)
	}

	gotRootKeys := slices.Sorted(maps.Keys(root))
	wantRootKeys := []string{"enabled", "profiles"}
	if !slices.Equal(gotRootKeys, wantRootKeys) {
		t.Fatalf("root keys = %v, want %v", gotRootKeys, wantRootKeys)
	}

	if enabled, ok := root["enabled"].(bool); !ok || !enabled {
		t.Fatalf("enabled = %#v, want true", root["enabled"])
	}

	profiles, ok := root["profiles"].([]any)
	if !ok || len(profiles) != 1 {
		t.Fatalf("profiles = %#v, want slice of length 1", root["profiles"])
	}

	profile, ok := profiles[0].(map[string]any)
	if !ok {
		t.Fatalf("profiles[0] = %#v, want object", profiles[0])
	}

	gotProfileKeys := slices.Sorted(maps.Keys(profile))
	wantProfileKeys := []string{
		"boot_memory_limit_mib",
		"cpus",
		"disk_size_gb",
		"image",
		"max_cpus",
		"memory_mib",
		"network_enabled",
	}
	if !slices.Equal(gotProfileKeys, wantProfileKeys) {
		t.Fatalf("profile keys = %v, want %v", gotProfileKeys, wantProfileKeys)
	}

	for _, omitted := range []string{"kernel", "security_enabled", "dir", "nested_virtualization", "warmup_cmd", "warmup_timeout_secs"} {
		if _, exists := root[omitted]; exists {
			t.Errorf("root must omit %q so runtime defaults apply", omitted)
		}
		if _, exists := profile[omitted]; exists {
			t.Errorf("profile must omit %q so runtime defaults apply", omitted)
		}
	}

	var decoded AppSnapshotsConfig
	dec := json.NewDecoder(bytes.NewBufferString(raw))
	dec.DisallowUnknownFields()
	if err := dec.Decode(&decoded); err != nil {
		t.Fatalf("strict decode failed: %v", err)
	}

	if !decoded.Enabled {
		t.Fatalf("decoded.Enabled = false, want true")
	}
	if len(decoded.Profiles) != 1 {
		t.Fatalf("len(decoded.Profiles) = %d, want 1", len(decoded.Profiles))
	}
	p := decoded.Profiles[0]
	if p.Image != "ghcr.io/boxlite-ai/boxlite-agent-node:v0.1.0" {
		t.Errorf("Image = %q, want ghcr.io/boxlite-ai/boxlite-agent-node:v0.1.0", p.Image)
	}
	if p.CPUs != 1 {
		t.Errorf("CPUs = %v, want 1", p.CPUs)
	}
	if p.MemoryMiB != 256 {
		t.Errorf("MemoryMiB = %d, want 256", p.MemoryMiB)
	}
	if p.DiskSizeGB == nil || *p.DiskSizeGB != 10 {
		t.Errorf("DiskSizeGB = %v, want 10", p.DiskSizeGB)
	}
	if p.MaxCPUs == nil || *p.MaxCPUs != 4 {
		t.Errorf("MaxCPUs = %v, want 4", p.MaxCPUs)
	}
	if p.BootMemoryLimitMiB == nil || *p.BootMemoryLimitMiB != 8192 {
		t.Errorf("BootMemoryLimitMiB = %v, want 8192", p.BootMemoryLimitMiB)
	}
	if !p.NetworkEnabled {
		t.Errorf("NetworkEnabled = false, want true")
	}
}

func TestApplyDefaultAppSnapshotsEnvInjectsWhenUnset(t *testing.T) {
	prev, hadPrev := os.LookupEnv(AppSnapshotsEnvVar)
	if err := os.Unsetenv(AppSnapshotsEnvVar); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() {
		if hadPrev {
			_ = os.Setenv(AppSnapshotsEnvVar, prev)
			return
		}
		_ = os.Unsetenv(AppSnapshotsEnvVar)
	})

	applied, err := ApplyDefaultAppSnapshotsEnv()
	if err != nil {
		t.Fatalf("first ApplyDefaultAppSnapshotsEnv returned error: %v", err)
	}
	if !applied {
		t.Fatalf("first ApplyDefaultAppSnapshotsEnv applied = false, want true")
	}

	got, set := os.LookupEnv(AppSnapshotsEnvVar)
	if !set {
		t.Fatalf("%s was not set", AppSnapshotsEnvVar)
	}
	if want := DefaultAppSnapshotsJSON(); got != want {
		t.Fatalf("%s = %q, want %q", AppSnapshotsEnvVar, got, want)
	}

	appliedAgain, err := ApplyDefaultAppSnapshotsEnv()
	if err != nil {
		t.Fatalf("second ApplyDefaultAppSnapshotsEnv returned error: %v", err)
	}
	if appliedAgain {
		t.Fatalf("second ApplyDefaultAppSnapshotsEnv applied = true, want false (idempotent)")
	}
}

func TestApplyDefaultAppSnapshotsEnvPreservesExplicitValue(t *testing.T) {
	cases := []struct {
		name  string
		value string
	}{
		{
			name:  "custom json",
			value: `{"enabled":true,"profiles":[{"image":"example.com/custom:v1","cpus":2,"memory_mib":512}]}`,
		},
		{name: "empty", value: ""},
		{name: "off", value: "off"},
		{name: "false", value: "false"},
		{name: "zero", value: "0"},
		{name: "whitespace only", value: "  \t "},
		{name: "whitespace off", value: " off\t"},
		{name: "whitespace false uppercase", value: "\nFALSE "},
		{name: "whitespace zero", value: " 0 "},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			t.Setenv(AppSnapshotsEnvVar, tc.value)

			applied, err := ApplyDefaultAppSnapshotsEnv()
			if err != nil {
				t.Fatalf("ApplyDefaultAppSnapshotsEnv returned error: %v", err)
			}
			if applied {
				t.Fatalf("applied = true, want false when %s is explicitly set", AppSnapshotsEnvVar)
			}

			got, set := os.LookupEnv(AppSnapshotsEnvVar)
			if !set {
				t.Fatalf("%s was unexpectedly unset", AppSnapshotsEnvVar)
			}
			if got != tc.value {
				t.Fatalf("%s = %q, want preserved value %q", AppSnapshotsEnvVar, got, tc.value)
			}
		})
	}
}

func TestApplyDefaultAppSnapshotsEnvPropagatesSetEnvError(t *testing.T) {
	wantErr := errors.New("setenv failed")
	applied, err := applyDefaultAppSnapshotsEnv(
		func(string) (string, bool) { return "", false },
		func(string, string) error { return wantErr },
	)
	if applied {
		t.Fatalf("applied = true, want false on setEnv error")
	}
	if !errors.Is(err, wantErr) {
		t.Fatalf("err = %v, want %v", err, wantErr)
	}
}
