/*
 * Copyright 2025 BoxLite AI (originally Daytona Platforms Inc.
 * SPDX-License-Identifier: AGPL-3.0
 */

package healthcheck

import (
	"context"
	"encoding/json"
	"fmt"
	"log/slog"
	"sync"
	"time"

	apiclient "github.com/boxlite-ai/boxlite/libs/api-client-go"
	"github.com/boxlite-ai/runner/internal"
	"github.com/boxlite-ai/runner/internal/metrics"
	"github.com/boxlite-ai/runner/pkg/api/dto"
	runnerapiclient "github.com/boxlite-ai/runner/pkg/apiclient"
	blclient "github.com/boxlite-ai/runner/pkg/boxlite"
)

type HealthcheckServiceConfig struct {
	Interval   time.Duration
	Timeout    time.Duration
	Collector  *metrics.Collector
	Logger     *slog.Logger
	Domain     string
	ApiPort    int
	ProxyPort  int
	TlsEnabled bool
	Boxlite    *blclient.Client
	// Data disk identity from the infra-injected env keys (hyperdisk LLD §4.2).
	// Any part missing leaves the healthcheck without a dataDiskRef: only a
	// complete ref is useful to the API's disk-expansion controller.
	GCPProjectID       string
	GCPZone            string
	RunnerDataDiskName string
	// RunnerDataDiskType names the backend behind the identity (optional; the
	// API assumes hyperdisk_balanced when absent). Empty on hosts whose infra
	// predates the field.
	RunnerDataDiskType string
}

type Service struct {
	log        *slog.Logger
	interval   time.Duration
	timeout    time.Duration
	collector  *metrics.Collector
	client     *apiclient.APIClient
	domain     string
	apiPort    int
	proxyPort  int
	tlsEnabled bool
	boxlite    *blclient.Client
	// dataDiskRef is nil unless project, zone and disk name are all set, so a
	// runner without the infra-injected env never sends a partial identity.
	dataDiskRef *apiclient.RunnerDataDiskRef
	// curatedRefs is the effective curated image list the API hands back with
	// each healthcheck answer. Guarded by curatedMu; readers (startup prewarm)
	// take the latest snapshot, and an empty slice means nothing learned yet.
	curatedMu   sync.Mutex
	curatedRefs []string
}

func NewService(cfg *HealthcheckServiceConfig) (*Service, error) {
	apiClient, err := runnerapiclient.GetApiClient()
	if err != nil {
		return nil, fmt.Errorf("failed to create API client: %w", err)
	}

	if cfg.Boxlite == nil {
		return nil, fmt.Errorf("boxlite client is required for healthcheck service")
	}

	logger := slog.Default()
	if cfg.Logger != nil {
		logger = cfg.Logger
	}

	var dataDiskRef *apiclient.RunnerDataDiskRef
	if cfg.GCPProjectID != "" && cfg.GCPZone != "" && cfg.RunnerDataDiskName != "" {
		dataDiskRef = apiclient.NewRunnerDataDiskRef("gcp", cfg.GCPProjectID, cfg.GCPZone, cfg.RunnerDataDiskName)
		dataDiskRef.SetDiskType(cfg.RunnerDataDiskType)
	}

	return &Service{
		log:         logger.With(slog.String("component", "healthcheck")),
		client:      apiClient,
		interval:    cfg.Interval,
		timeout:     cfg.Timeout,
		collector:   cfg.Collector,
		domain:      cfg.Domain,
		apiPort:     cfg.ApiPort,
		proxyPort:   cfg.ProxyPort,
		tlsEnabled:  cfg.TlsEnabled,
		boxlite:     cfg.Boxlite,
		dataDiskRef: dataDiskRef,
	}, nil
}

func (s *Service) Start(ctx context.Context) {
	ticker := time.NewTicker(s.interval)
	defer ticker.Stop()

	if err := s.sendHealthcheck(ctx); err != nil {
		s.log.WarnContext(ctx, "Failed to send initial healthcheck", "error", err)
	}

	for {
		select {
		case <-ctx.Done():
			s.log.InfoContext(ctx, "Healthcheck loop stopped")
			return
		case <-ticker.C:
			if err := s.sendHealthcheck(ctx); err != nil {
				s.log.WarnContext(ctx, "Failed to send healthcheck", "error", err)
			}
		}
	}
}

func (s *Service) newHealthcheck(nestedVirtualizationEnabled bool) *apiclient.RunnerHealthcheck {
	healthcheck := apiclient.NewRunnerHealthcheck(internal.Version)
	healthcheck.SetDomain(s.domain)
	healthcheck.SetSupportsPrivileged(true)
	// The binary's filestore mount support is compiled in, so it is declared
	// unconditionally: an API sees it from the first heartbeat after the upgrade.
	// Mount options include both readOnly and subpath; a runner must not
	// advertise only one half because guest/VMM/core support is one atomic
	// implementation contract.
	healthcheck.SetCapabilities(dto.CompiledCapabilities())
	healthcheck.SetNestedVirtualizationEnabled(nestedVirtualizationEnabled)

	proxyUrl := fmt.Sprintf("http://%s:%d", s.domain, s.proxyPort)
	apiUrl := fmt.Sprintf("http://%s:%d", s.domain, s.apiPort)

	if s.tlsEnabled {
		apiUrl = fmt.Sprintf("https://%s:%d", s.domain, s.apiPort)
		proxyUrl = fmt.Sprintf("https://%s:%d", s.domain, s.proxyPort)
	}

	healthcheck.SetProxyUrl(proxyUrl)
	healthcheck.SetApiUrl(apiUrl)

	if s.dataDiskRef != nil {
		healthcheck.SetDataDiskRef(*s.dataDiskRef)
	}

	return healthcheck
}

func (s *Service) sendHealthcheck(ctx context.Context) error {
	reqCtx, cancel := context.WithTimeout(ctx, s.timeout)
	defer cancel()

	healthcheck := s.newHealthcheck(s.boxlite.NestedVirtualizationEnabled())

	runtimeHealth := apiclient.RunnerServiceHealth{
		ServiceName: "boxlite",
		Healthy:     true,
	}

	err := s.boxlite.Ping(reqCtx)
	if err != nil {
		s.log.WarnContext(reqCtx, "Failed to ping BoxLite runtime", "error", err)

		errStr := err.Error()
		runtimeHealth.Healthy = false
		runtimeHealth.ErrorReason = &errStr
	}

	healthcheck.SetServiceHealth([]apiclient.RunnerServiceHealth{runtimeHealth})

	m, err := s.collector.Collect(reqCtx)
	if err != nil {
		s.log.WarnContext(reqCtx, "Failed to collect metrics for healthcheck", "error", err)
	} else {
		healthcheck.SetMetrics(apiclient.RunnerHealthMetrics{
			CurrentCpuLoadAverage:        m.CPULoadAverage,
			CurrentCpuUsagePercentage:    m.CPUUsagePercentage,
			CurrentMemoryUsagePercentage: m.MemoryUsagePercentage,
			CurrentDiskUsagePercentage:   m.DiskUsagePercentage,
			CurrentAllocatedCpu:          m.AllocatedCPU,
			CurrentAllocatedMemoryGiB:    m.AllocatedMemoryGiB,
			CurrentAllocatedDiskGiB:      m.AllocatedDiskGiB,
			CurrentStartedBoxes:          m.StartedBoxCount,
			Cpu:                          m.TotalCPU,
			MemoryGiB:                    m.TotalRAMGiB,
			DiskGiB:                      m.TotalDiskGiB,
		})
	}

	req := s.client.RunnersAPI.RunnerHealthcheck(reqCtx).RunnerHealthcheck(*healthcheck)
	resp, err := req.Execute()
	if err != nil {
		return err
	}

	// The answer may carry the deployment's curated image list. The generated
	// client buffers the body behind a NopCloser, so it decodes here until a
	// client regeneration materializes a typed response model. A body without
	// the field (older control plane) simply leaves the previous list — an
	// empty list is also "nothing learned yet" for startup prewarm.
	if resp != nil && resp.Body != nil {
		var payload struct {
			CuratedImageRefs []string `json:"curatedImageRefs"`
		}
		if decodeErr := json.NewDecoder(resp.Body).Decode(&payload); decodeErr == nil && len(payload.CuratedImageRefs) > 0 {
			s.curatedMu.Lock()
			s.curatedRefs = payload.CuratedImageRefs
			s.curatedMu.Unlock()
		}
	}

	s.log.DebugContext(reqCtx, "Healthcheck sent successfully")
	return nil
}

// CuratedImageRefs returns the latest curated image list the API handed back,
// or nil before the first healthcheck answer. Startup prewarm treats nil and
// empty the same way: nothing to pull yet.
func (s *Service) CuratedImageRefs() []string {
	s.curatedMu.Lock()
	defer s.curatedMu.Unlock()
	if len(s.curatedRefs) == 0 {
		return nil
	}
	return append([]string(nil), s.curatedRefs...)
}
