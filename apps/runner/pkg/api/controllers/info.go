// Copyright 2025 BoxLite AI (originally Daytona Platforms Inc.
// Modified by BoxLite AI, 2025-2026
// SPDX-License-Identifier: AGPL-3.0

package controllers

import (
	"net/http"
	"os"

	"github.com/boxlite-ai/runner/internal"
	"github.com/boxlite-ai/runner/internal/metrics"
	"github.com/boxlite-ai/runner/pkg/api/dto"
	"github.com/boxlite-ai/runner/pkg/boxlite"
	"github.com/boxlite-ai/runner/pkg/models"
	"github.com/boxlite-ai/runner/pkg/runner"
	"github.com/gin-gonic/gin"
)

func HostedOutboundReadiness(ctx *gin.Context) {
	instance, err := runner.GetInstance(nil)
	if err != nil {
		ctx.Status(http.StatusServiceUnavailable)
		return
	}
	proof, err := instance.Boxlite.MeasureHostedOutbound(ctx.Request.Context())
	if err != nil {
		ctx.Status(http.StatusServiceUnavailable)
		return
	}
	ctx.JSON(http.StatusOK, proof)
}

// RunnerInfo 			godoc
//
//	@Summary		Runner info
//	@Description	Runner info with system metrics
//	@Produce		json
//	@Success		200	{object}	dto.RunnerInfoResponseDTO
//	@Router			/info [get]
//
//	@id				RunnerInfo
func RunnerInfo(ctx *gin.Context) {
	runnerInstance, err := runner.GetInstance(nil)
	if err != nil {
		ctx.Error(err)
		return
	}

	metrics, err := runnerInstance.MetricsCollector.Collect(ctx.Request.Context())
	if err != nil {
		ctx.Error(err)
		return
	}

	servicesInfo := runnerInstance.InspectRunnerServices(ctx.Request.Context())

	response := runnerInfoResponse(metrics, servicesInfo)
	response.NestedVirtualizationEnabled = runnerInstance.Boxlite.NestedVirtualizationEnabled()
	result := struct {
		dto.RunnerInfoResponseDTO
		Readiness *boxlite.HostedOutboundReadiness `json:"completeOutboundReadiness,omitempty"`
	}{RunnerInfoResponseDTO: response}
	if os.Getenv("BOXLITE_CLOUD_STAGE") != "" {
		if proof, err := runnerInstance.Boxlite.MeasureHostedOutbound(ctx.Request.Context()); err == nil {
			result.Readiness = &proof
		}
	}
	ctx.JSON(http.StatusOK, result)
}

func runnerInfoResponse(collected *metrics.Metrics, servicesInfo []models.RunnerServiceInfo) dto.RunnerInfoResponseDTO {
	return dto.RunnerInfoResponseDTO{
		ServiceHealth: mapRunnerServiceInfoToDTO(servicesInfo),
		Metrics: &dto.RunnerMetrics{
			CurrentCpuLoadAverage:        float64(collected.CPULoadAverage),
			CurrentCpuUsagePercentage:    float64(collected.CPUUsagePercentage),
			CurrentMemoryUsagePercentage: float64(collected.MemoryUsagePercentage),
			CurrentDiskUsagePercentage:   float64(collected.DiskUsagePercentage),
			CurrentAllocatedCpu:          float64(collected.AllocatedCPU),
			CurrentAllocatedMemoryGiB:    float64(collected.AllocatedMemoryGiB),
			CurrentAllocatedDiskGiB:      float64(collected.AllocatedDiskGiB),
			CurrentStartedBoxes:          int64(collected.StartedBoxCount),
		},
		AppVersion:         internal.Version,
		SupportsPrivileged: true,
		Capabilities:       []string{dto.VolumeMountOptionsCapability, dto.SyncExecCapability},
	}
}

func mapRunnerServiceInfoToDTO(servicesInfo []models.RunnerServiceInfo) []*dto.RunnerServiceInfo {
	runnerServicesInfoDTO := make([]*dto.RunnerServiceInfo, 0)

	for _, serviceInfo := range servicesInfo {
		serviceInfoDto := &dto.RunnerServiceInfo{
			ServiceName: serviceInfo.ServiceName,
			Healthy:     serviceInfo.Healthy,
		}

		if serviceInfo.Err != nil {
			errReason := serviceInfo.Err.Error()
			serviceInfoDto.ErrorReason = &errReason
		}

		runnerServicesInfoDTO = append(runnerServicesInfoDTO, serviceInfoDto)
	}

	return runnerServicesInfoDTO
}
