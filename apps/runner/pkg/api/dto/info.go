// Copyright 2025 BoxLite AI (originally Daytona Platforms Inc.
// Modified by BoxLite AI, 2025-2026
// SPDX-License-Identifier: AGPL-3.0

package dto

const (
	MigrationCapability          = "checkpoint-migration-v2"
	ExtendedOutboundCapability   = "extended-outbound"
	VolumeMountOptionsCapability = "volume-mount-options"
	SyncExecCapability           = "sync-exec"
	BoxResizeCapability          = "box-resize"
	RuntimeMountsCapability      = "runtime-mounts"
)

const OutboundProxyCapability = "outbound-proxy-v2"

const DirectCreateCapability = "direct-create-v1"

// CompiledCapabilities lists the features this binary can advertise independently
// of its current network configuration. LiveCapabilities adds runtime checks.
func CompiledCapabilities() []string {
	return []string{
		"filestore",
		DirectCreateCapability,
		VolumeMountOptionsCapability,
		SyncExecCapability,
		MigrationCapability,
		ExtendedOutboundCapability,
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
