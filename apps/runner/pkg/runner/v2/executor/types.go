/*
 * Copyright 2025 BoxLite AI (originally Daytona Platforms Inc.
 * SPDX-License-Identifier: AGPL-3.0
 */

package executor

type ResizeBoxPayload struct {
	CPUs       *float64 `json:"cpus,omitempty"`
	MemoryMiB  *uint32  `json:"memoryMib,omitempty"`
	DiskSizeGB *uint64  `json:"diskSizeGb,omitempty"`
}

type UnmountVolumePayload struct {
	MountPath string `json:"mountPath"`
	VolumeID  string `json:"volumeId,omitempty"`
}
