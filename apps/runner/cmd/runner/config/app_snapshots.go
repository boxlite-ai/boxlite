// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package config

import (
	"encoding/json"
	"os"
)

const (
	// AppSnapshotsEnvVar configures runtime application snapshot templates via JSON.
	AppSnapshotsEnvVar = "BOXLITE_APP_SNAPSHOTS"

	// DefaultAppSnapshotImage is the built-in default runtime image template.
	DefaultAppSnapshotImage = "ghcr.io/boxlite-ai/boxlite-agent-node:v0.1.0"
	// DefaultAppSnapshotCPUs is the default allocated vCPU count for the template.
	DefaultAppSnapshotCPUs = 1
	// DefaultAppSnapshotMemoryMiB is the default allocated memory in MiB for the template.
	DefaultAppSnapshotMemoryMiB = 256
	// DefaultAppSnapshotDiskSizeGB is the default virtual disk capacity in GiB for the template.
	DefaultAppSnapshotDiskSizeGB = 10
	// DefaultAppSnapshotMaxCPUs matches the API default per-box bootLimits.cpus (4).
	DefaultAppSnapshotMaxCPUs = 4
	// DefaultAppSnapshotBootMemoryLimitMiB matches the API default per-box bootLimits.memoryMib (8 GiB).
	DefaultAppSnapshotBootMemoryLimitMiB = 8192
	// DefaultAppSnapshotNetworkEnabled enables outbound networking for the default template.
	DefaultAppSnapshotNetworkEnabled = true
)

// AppSnapshotsConfig mirrors the Rust runtime's BOXLITE_APP_SNAPSHOTS JSON schema.
// Optional runtime-managed fields such as kernel and security_enabled are omitted
// so the runtime falls back to BOXLITE_NATIVE_KERNEL_PATH and defaults security on.
type AppSnapshotsConfig struct {
	Enabled  bool                 `json:"enabled"`
	Profiles []AppSnapshotProfile `json:"profiles"`
}

// AppSnapshotProfile matches an image and resource specification eligible for
// default app-snapshot prewarm and reuse.
type AppSnapshotProfile struct {
	Image              string  `json:"image"`
	CPUs               float64 `json:"cpus"`
	MemoryMiB          uint32  `json:"memory_mib"`
	DiskSizeGB         *uint64 `json:"disk_size_gb,omitempty"`
	MaxCPUs            *uint8  `json:"max_cpus,omitempty"`
	BootMemoryLimitMiB *uint32 `json:"boot_memory_limit_mib,omitempty"`
	NetworkEnabled     bool    `json:"network_enabled"`
}

func defaultAppSnapshotsConfig() AppSnapshotsConfig {
	diskSizeGB := uint64(DefaultAppSnapshotDiskSizeGB)
	maxCPUs := uint8(DefaultAppSnapshotMaxCPUs)
	bootMemoryLimitMiB := uint32(DefaultAppSnapshotBootMemoryLimitMiB)

	return AppSnapshotsConfig{
		Enabled: true,
		Profiles: []AppSnapshotProfile{
			{
				Image:              DefaultAppSnapshotImage,
				CPUs:               DefaultAppSnapshotCPUs,
				MemoryMiB:          DefaultAppSnapshotMemoryMiB,
				DiskSizeGB:         &diskSizeGB,
				MaxCPUs:            &maxCPUs,
				BootMemoryLimitMiB: &bootMemoryLimitMiB,
				NetworkEnabled:     DefaultAppSnapshotNetworkEnabled,
			},
		},
	}
}

// DefaultAppSnapshotsJSON serializes the built-in default app-snapshot prewarm configuration.
func DefaultAppSnapshotsJSON() string {
	raw, err := json.Marshal(defaultAppSnapshotsConfig())
	if err != nil {
		panic("marshal default app snapshots config: " + err.Error())
	}
	return string(raw)
}

// ApplyDefaultAppSnapshotsEnv sets BOXLITE_APP_SNAPSHOTS to DefaultAppSnapshotsJSON()
// when the variable is unset in the process environment. Any explicit operator value
// (including "", "off", "false", or "0") is preserved untouched.
func ApplyDefaultAppSnapshotsEnv() (bool, error) {
	return applyDefaultAppSnapshotsEnv(os.LookupEnv, os.Setenv)
}

func applyDefaultAppSnapshotsEnv(
	lookupEnv func(string) (string, bool),
	setEnv func(string, string) error,
) (bool, error) {
	if _, set := lookupEnv(AppSnapshotsEnvVar); set {
		return false, nil
	}
	if err := setEnv(AppSnapshotsEnvVar, DefaultAppSnapshotsJSON()); err != nil {
		return false, err
	}
	return true, nil
}
