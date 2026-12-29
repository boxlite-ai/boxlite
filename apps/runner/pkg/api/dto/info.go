// Copyright 2025 BoxLite AI (originally Daytona Platforms Inc.
// Modified by BoxLite AI, 2025-2026
// SPDX-License-Identifier: AGPL-3.0

package dto

const (
	VolumeMountOptionsCapability = "volume-mount-options"
	SyncExecCapability           = "sync-exec"
	BoxResizeCapability          = "box-resize"
	RuntimeMountsCapability      = "runtime-mounts"
)

const DirectCreateCapability = "direct-create-v1"

// CompiledCapabilities lists what this binary supports regardless of runtime
// state: filestore NFS mounting, the atomic readOnly/subpath contract,
// synchronous exec, direct create, and checkpoint migration. All are compiled
// in, so the first heartbeat after an upgrade already advertises them — and a
// rolled-back binary stops advertising on its first poll and heartbeat alike.
func CompiledCapabilities() []string {
	return []string{
		"filestore",
		DirectCreateCapability,
		VolumeMountOptionsCapability,
		SyncExecCapability,
		"checkpoint-migration",
		BoxResizeCapability,
		RuntimeMountsCapability,
	}
}

type RunnerMetrics struct {
	CurrentCpuLoadAverage        float64 `json:"currentCpuLoadAverage"`
	CurrentCpuUsagePercentage    float64 `json:"currentCpuUsagePercentage"`
	CurrentMemoryUsagePercentage float64 `json:"currentMemoryUsagePercentage"`
	CurrentDiskUsagePercentage   float64 `json:"currentDiskUsagePercentage"`
	CurrentAllocatedCpu          float64 `json:"currentAllocatedCpu"`
	CurrentAllocatedMemoryGiB    float64 `json:"currentAllocatedMemoryGiB"`
	CurrentAllocatedDiskGiB      float64 `json:"currentAllocatedDiskGiB"`
	CurrentStartedBoxes          int64   `json:"currentStartedBoxes"`
} //	@name	RunnerMetrics

type RunnerServiceInfo struct {
	ServiceName string  `json:"serviceName" validate:"required"`
	Healthy     bool    `json:"healthy" validate:"required"`
	ErrorReason *string `json:"errorReason,omitempty"`
} // @name RunnerServiceInfo

type RunnerInfoResponseDTO struct {
	NestedVirtualizationEnabled bool                 `json:"nestedVirtualizationEnabled"`
	ServiceHealth               []*RunnerServiceInfo `json:"serviceHealth,omitempty"`
	Metrics                     *RunnerMetrics       `json:"metrics,omitempty"`
	AppVersion                  string               `json:"appVersion"`
	SupportsPrivileged          bool                 `json:"supportsPrivileged"`
	// v0 runners had no capabilities field. volume-mount-options is the atomic
	// capability for readOnly/subpath and cannot be inferred from appVersion.
	Capabilities []string `json:"capabilities,omitempty"`
} //	@name	RunnerInfoResponseDTO
