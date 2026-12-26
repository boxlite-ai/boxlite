/*
 * Copyright 2025 BoxLite AI (originally Daytona Platforms Inc.
 * SPDX-License-Identifier: AGPL-3.0
 */

package executor

import boxlite "github.com/boxlite-ai/boxlite/sdks/go"

type StartBoxPayload struct {
	BootLimits boxlite.RunnerBootLimits `json:"bootLimits"`
	AuthToken  *string                  `json:"authToken,omitempty"`
	Metadata   map[string]string        `json:"metadata,omitempty"`
}

type ResizeBoxPayload struct {
	CPUs       *float64 `json:"cpus,omitempty"`
	MemoryMiB  *uint32  `json:"memoryMib,omitempty"`
	DiskSizeGB *uint64  `json:"diskSizeGb,omitempty"`
}

type UnmountVolumePayload struct {
	MountPath string `json:"mountPath"`
	VolumeID  string `json:"volumeId,omitempty"`
}
