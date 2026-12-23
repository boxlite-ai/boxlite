/*
 * Copyright 2025 BoxLite AI (originally Daytona Platforms Inc.
 * SPDX-License-Identifier: AGPL-3.0
 */

package metrics

import (
	"container/ring"
	"context"
	"errors"
	"fmt"
	"log/slog"
	"math"
	"sync"
	"time"

	blclient "github.com/boxlite-ai/runner/pkg/boxlite"
	"github.com/shirou/gopsutil/v4/cpu"
	"github.com/shirou/gopsutil/v4/disk"
	"github.com/shirou/gopsutil/v4/load"
	"github.com/shirou/gopsutil/v4/mem"
)

type CollectorConfig struct {
	Logger  *slog.Logger
	Boxlite *blclient.Client
	// BoxliteHomeDir is the runtime's home. The disk metrics describe the
	// filesystem that holds it, where boxes, images and bases live.
	BoxliteHomeDir                     string
	WindowSize                         int
	CPUUsageSnapshotInterval           time.Duration
	AllocatedResourcesSnapshotInterval time.Duration
	ObserveCPU                         func(time.Time, float64)
	ObserveMemory                      func(context.Context, time.Time, float64)
}

type Collector struct {
	boxlite        *blclient.Client
	log            *slog.Logger
	boxliteHomeDir string
	// diskUsage reads a filesystem's capacity and use; tests replace it so the
	// path and field mapping are checked without a live, shared filesystem.
	diskUsage     func(ctx context.Context, path string) (*disk.UsageStat, error)
	memoryUsage   func(context.Context) (*mem.VirtualMemoryStat, error)
	observeMemory func(context.Context, time.Time, float64)

	cpuRing  *ring.Ring
	cpuMutex sync.RWMutex

	resourcesMutex     sync.RWMutex
	allocatedCPU       float32
	allocatedMemoryGiB float32
	startedBoxCount    float32

	cpuUsageSnapshotInterval           time.Duration
	allocatedResourcesSnapshotInterval time.Duration
	observeCPU                         func(time.Time, float64)
}

type CPUSnapshot struct {
	timestamp  time.Time
	cpuPercent float64
}

type Metrics struct {
	CPULoadAverage        float32
	CPUUsagePercentage    float32
	MemoryUsagePercentage float32
	DiskUsagePercentage   float32
	AllocatedCPU          float32
	AllocatedMemoryGiB    float32
	AllocatedDiskGiB      float32
	TotalCPU              float32
	TotalRAMGiB           float32
	TotalDiskGiB          float32
	StartedBoxCount       float32
}

func NewCollector(cfg CollectorConfig) *Collector {
	return &Collector{
		log:                                cfg.Logger.With(slog.String("component", "metrics")),
		boxlite:                            cfg.Boxlite,
		boxliteHomeDir:                     cfg.BoxliteHomeDir,
		diskUsage:                          disk.UsageWithContext,
		memoryUsage:                        mem.VirtualMemoryWithContext,
		observeMemory:                      cfg.ObserveMemory,
		cpuRing:                            ring.New(cfg.WindowSize),
		cpuUsageSnapshotInterval:           cfg.CPUUsageSnapshotInterval,
		allocatedResourcesSnapshotInterval: cfg.AllocatedResourcesSnapshotInterval,
		observeCPU:                         cfg.ObserveCPU,
	}
}

func (c *Collector) Start(ctx context.Context) func() {
	var workers sync.WaitGroup
	workers.Go(func() { c.snapshotCPUUsage(ctx) })
	workers.Go(func() { c.snapshotAllocatedResources(ctx) })
	workers.Go(func() { c.snapshotRuntimeMetrics(ctx) })
	workers.Go(func() { c.logResourceUsage(ctx) })
	return workers.Wait
}

func (c *Collector) Collect(ctx context.Context) (*Metrics, error) {
	timeout := 30 * time.Second
	timeoutCtx, cancel := context.WithTimeout(ctx, timeout)
	defer cancel()

	for {
		select {
		case <-timeoutCtx.Done():
			return nil, errors.New("timeout collecting metrics")
		default:
			metrics, err := c.collect(timeoutCtx)
			if err != nil {
				c.log.DebugContext(ctx, "Failed to collect metrics", "error", err)
				time.Sleep(1 * time.Second)
				continue
			}

			return metrics, nil
		}
	}
}

func (c *Collector) collect(ctx context.Context) (*Metrics, error) {
	return c.collectWithMemory(ctx, nil)
}

func (c *Collector) collectWithMemory(ctx context.Context, memStats *mem.VirtualMemoryStat) (*Metrics, error) {
	metrics := &Metrics{}

	cpuCount, err := cpu.CountsWithContext(ctx, true)
	if err != nil {
		return nil, fmt.Errorf("failed to collect CPU count: %v", err)
	}
	metrics.TotalCPU = float32(cpuCount)

	loadAvg, err := load.Avg()
	if err != nil {
		return nil, fmt.Errorf("failed to collect CPU load averages: %v", err)
	}
	if cpuCount <= 0 {
		return nil, errors.New("CPU count must be greater than zero")
	}
	metrics.CPULoadAverage = float32(loadAvg.Load15) / float32(cpuCount)

	cpuUsage, err := c.collectCPUUsageAverage()
	if err != nil {
		return nil, fmt.Errorf("failed to collect CPU usage: %v", err)
	}
	metrics.CPUUsagePercentage = float32(cpuUsage)

	if memStats == nil {
		memStats, err = c.memoryUsage(ctx)
		if err != nil {
			return nil, fmt.Errorf("failed to collect memory usage: %v", err)
		}
	}
	metrics.MemoryUsagePercentage = float32(memStats.UsedPercent)
	metrics.TotalRAMGiB = float32(memStats.Total) / (1024 * 1024 * 1024)

	diskStats, err := c.diskUsage(ctx, c.boxliteHomeDir)
	if err != nil {
		return nil, fmt.Errorf("failed to collect disk usage of %s: %v", c.boxliteHomeDir, err)
	}
	// A zero capacity would reach the API as diskGiB 0, a divisor in its score.
	if diskStats.Total == 0 {
		return nil, fmt.Errorf("filesystem holding %s reports zero capacity", c.boxliteHomeDir)
	}
	metrics.DiskUsagePercentage = float32(diskStats.UsedPercent)
	metrics.TotalDiskGiB = float32(diskStats.Total) / (1024 * 1024 * 1024)
	// Used space on that filesystem (df's Used), not a sum of the boxes' sizes.
	metrics.AllocatedDiskGiB = float32(diskStats.Used) / (1024 * 1024 * 1024)

	c.resourcesMutex.RLock()
	metrics.AllocatedCPU = c.allocatedCPU
	metrics.AllocatedMemoryGiB = c.allocatedMemoryGiB
	metrics.StartedBoxCount = c.startedBoxCount
	c.resourcesMutex.RUnlock()

	return metrics, nil
}

func (c *Collector) snapshotCPUUsage(ctx context.Context) {
	ticker := time.NewTicker(c.cpuUsageSnapshotInterval)
	defer ticker.Stop()

	for {
		select {
		case <-ctx.Done():
			c.log.InfoContext(ctx, "CPU usage snapshotting stopped")
			return
		case <-ticker.C:
			cpuPercent, err := cpu.PercentWithContext(ctx, 0, false)
			if err != nil || len(cpuPercent) != 1 {
				c.log.WarnContext(ctx, "Failed to collect next CPU usage ring", "error", err)
				if c.observeCPU != nil {
					c.observeCPU(time.Now(), math.NaN())
				}
				continue
			}
			if c.observeCPU != nil {
				c.observeCPU(time.Now(), cpuPercent[0])
			}

			c.cpuMutex.Lock()
			c.cpuRing.Value = CPUSnapshot{
				timestamp:  time.Now(),
				cpuPercent: cpuPercent[0],
			}
			c.cpuRing = c.cpuRing.Next()
			c.cpuMutex.Unlock()
		}
	}
}

func (c *Collector) collectCPUUsageAverage() (float64, error) {
	return c.collectCPUUsageSince(time.Time{})
}

func (c *Collector) collectCPUUsageSince(since time.Time) (float64, error) {
	var total float64
	var count int

	c.cpuMutex.RLock()
	defer c.cpuMutex.RUnlock()

	c.cpuRing.Do(func(x interface{}) {
		if x != nil {
			snapshot, ok := x.(CPUSnapshot)
			if !ok || snapshot.timestamp.Before(since) {
				return
			}

			total += snapshot.cpuPercent
			count++
		}
	})

	if count == 0 {
		return -1.0, errors.New("CPU metrics not yet available")
	}

	return total / float64(count), nil
}

// collectCPUUsageMaxSince retains the minute log's peak independently of the
// full-ring mean used by /info and healthchecks. Zero is a valid CPU reading.
func (c *Collector) collectCPUUsageMaxSince(since time.Time) (float64, error) {
	c.cpuMutex.RLock()
	defer c.cpuMutex.RUnlock()
	maximum := -1.0
	c.cpuRing.Do(func(value interface{}) {
		sample, ok := value.(CPUSnapshot)
		if ok && !sample.timestamp.Before(since) && sample.cpuPercent > maximum {
			maximum = sample.cpuPercent
		}
	})
	if maximum < 0 {
		return 0, errors.New("CPU metrics not yet available")
	}
	return maximum, nil
}

func (c *Collector) logResourceUsage(ctx context.Context) {
	ticker := time.NewTicker(time.Minute)
	defer ticker.Stop()
	for {
		select {
		case <-ctx.Done():
			return
		case <-ticker.C:
			c.logResourceSnapshot(ctx, time.Now())
		}
	}
}

func (c *Collector) logResourceSnapshot(ctx context.Context, now time.Time) {
	bounded, cancel := context.WithTimeout(ctx, 10*time.Second)
	// Deliver the same raw minute reading before CPU/disk collection can fail.
	// Healthcheck and /info reads do not trigger attribution.
	memStats, err := c.memoryUsage(bounded)
	cancel()
	if err != nil {
		c.log.WarnContext(ctx, "Failed to collect memory for resource log", "error", err)
		return
	}
	if c.observeMemory != nil {
		c.observeMemory(ctx, now, memStats.UsedPercent)
	}
	bounded, cancel = context.WithTimeout(ctx, 10*time.Second)
	defer cancel()
	m, err := c.collectWithMemory(bounded, memStats)
	if err != nil {
		c.log.WarnContext(ctx, "Failed to collect runner resource log", "error", err)
		return
	}
	cpuPercent, err := c.collectCPUUsageMaxSince(now.Add(-time.Minute))
	if err != nil {
		c.log.WarnContext(ctx, "Failed to collect recent CPU usage for resource log", "error", err)
		return
	}
	c.log.InfoContext(ctx, "Runner resource usage", "event", "runner.resource.usage",
		"cpuPercent", cpuPercent, "memoryPercent", m.MemoryUsagePercentage,
		"diskPercent", m.DiskUsagePercentage, "diskUsedGiB", m.AllocatedDiskGiB,
		"diskTotalGiB", m.TotalDiskGiB)
}

func (c *Collector) snapshotAllocatedResources(ctx context.Context) {
	ticker := time.NewTicker(c.allocatedResourcesSnapshotInterval)
	defer ticker.Stop()

	for {
		select {
		case <-ctx.Done():
			c.log.InfoContext(ctx, "Allocated resources snapshotting stopped")
			return
		case <-ticker.C:
			boxes, err := c.boxlite.ListInfo(ctx)
			if err != nil {
				c.log.ErrorContext(ctx, "Error listing boxes when getting allocated resources", "error", err)
				continue
			}

			var totalCPU float32
			var totalMemoryMiB float32
			var startedCount float32

			for _, box := range boxes {
				if box.Running {
					totalCPU += float32(box.CPUs)
					totalMemoryMiB += float32(box.MemoryMiB)
					startedCount++
				}
			}

			c.resourcesMutex.Lock()
			c.allocatedCPU = totalCPU
			c.allocatedMemoryGiB = totalMemoryMiB / 1024
			c.startedBoxCount = startedCount
			c.resourcesMutex.Unlock()
		}
	}
}
