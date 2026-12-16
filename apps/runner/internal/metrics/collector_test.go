// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0-only

package metrics

import (
	"bytes"
	"container/ring"
	"context"
	"encoding/json"
	"errors"
	"io"
	"log/slog"
	"strings"
	"testing"
	"testing/synctest"
	"time"

	blclient "github.com/boxlite-ai/runner/pkg/boxlite"
	"github.com/shirou/gopsutil/v4/disk"
	"github.com/shirou/gopsutil/v4/mem"
)

const bytesPerGiB = 1 << 30

// newTestCollector builds a collector for home with one CPU sample already
// taken, since collect() refuses to report before the first one. Its disk usage
// comes from usage, which records the path it was asked about.
func newTestCollector(home string, usage disk.UsageStat, askedPath *string) *Collector {
	c := NewCollector(CollectorConfig{
		Logger:         slog.New(slog.NewTextHandler(io.Discard, nil)),
		BoxliteHomeDir: home,
		WindowSize:     1,
	})
	c.diskUsage = func(_ context.Context, path string) (*disk.UsageStat, error) {
		*askedPath = path
		return &usage, nil
	}
	c.cpuRing.Value = CPUSnapshot{timestamp: time.Now(), cpuPercent: 1}
	return c
}

func TestCPUWindowIncludesCutoffAndIgnoresStaleOrInvalidSamples(t *testing.T) {
	cutoff := time.Unix(1700000000, 0)
	c := &Collector{cpuRing: ring.New(5)}
	c.cpuRing.Value = CPUSnapshot{cutoff.Add(-time.Nanosecond), 99}
	c.cpuRing.Next().Value = "invalid"
	c.cpuRing.Move(2).Value = CPUSnapshot{cutoff, 60}
	c.cpuRing.Move(3).Value = CPUSnapshot{cutoff.Add(time.Second), 0}
	if avg, err := c.collectCPUUsageSince(cutoff); err != nil || avg != 30 {
		t.Fatalf("window mean = %v, %v", avg, err)
	}
	if peak, err := c.collectCPUUsageMaxSince(cutoff.Add(time.Second)); err != nil || peak != 0 {
		t.Fatalf("zero CPU must count as a sample: %v, %v", peak, err)
	}
	if _, err := c.collectCPUUsageSince(cutoff.Add(2 * time.Second)); err == nil {
		t.Fatal("reported a mean for an empty window")
	}
}

func TestCollectRetriesWithFreshReadingsUntilSuccess(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		c := NewCollector(CollectorConfig{Logger: quietLogger(), WindowSize: 1})
		c.cpuRing.Value = CPUSnapshot{time.Now(), 10}
		memoryReads, diskReads := 0, 0
		c.memoryUsage = func(context.Context) (*mem.VirtualMemoryStat, error) {
			memoryReads++
			if memoryReads == 1 {
				return nil, errors.New("memory unavailable")
			}
			return &mem.VirtualMemoryStat{Total: 8 * bytesPerGiB, UsedPercent: float64(memoryReads * 10)}, nil
		}
		c.diskUsage = func(context.Context, string) (*disk.UsageStat, error) {
			diskReads++
			if diskReads == 1 {
				return nil, errors.New("disk unavailable")
			}
			return &disk.UsageStat{Total: 2 * bytesPerGiB}, nil
		}
		start := time.Now()
		got, err := c.Collect(t.Context())
		if err != nil || time.Since(start) != 2*time.Second || memoryReads != 3 || diskReads != 2 {
			t.Fatalf("elapsed=%v memory=%d disk=%d err=%v", time.Since(start), memoryReads, diskReads, err)
		}
		if got.MemoryUsagePercentage != 30 || got.TotalRAMGiB != 8 || got.TotalDiskGiB != 2 {
			t.Fatalf("incorrect final readings: %+v", got)
		}
	})
}

func TestCollectStopsRetryingWhenParentExpires(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		c := NewCollector(CollectorConfig{Logger: quietLogger(), WindowSize: 1})
		ctx, cancel := context.WithTimeout(t.Context(), 1500*time.Millisecond)
		defer cancel()
		start := time.Now()
		got, err := c.Collect(ctx)
		if err == nil || got != nil || time.Since(start) != 2*time.Second {
			t.Fatalf("collect with no CPU readings: %v, %v after %v", got, err, time.Since(start))
		}
	})
}

func TestEmptyInventoryClearsPreviousAllocation(t *testing.T) {
	client, err := blclient.NewClient(t.Context(), blclient.ClientConfig{HomeDir: t.TempDir(), Logger: quietLogger()})
	if err != nil {
		t.Fatal(err)
	}
	defer client.Close()
	c := NewCollector(CollectorConfig{Logger: quietLogger(), Boxlite: client, AllocatedResourcesSnapshotInterval: time.Millisecond})
	c.allocatedCPU, c.allocatedMemoryGiB, c.startedBoxCount = 4, 1.5, 2
	// Native completions run outside synctest. Wait for publication, not a fixed delay.
	ctx, cancel := context.WithTimeout(t.Context(), 5*time.Second)
	done := make(chan struct{})
	go func() { defer close(done); c.snapshotAllocatedResources(ctx) }()
	defer func() { cancel(); <-done }()
	check := time.NewTicker(time.Millisecond)
	defer check.Stop()
	for {
		select {
		case <-ctx.Done():
			t.Fatal("empty inventory did not clear stale allocation")
		case <-check.C:
			c.resourcesMutex.RLock()
			cleared := c.allocatedCPU == 0 && c.allocatedMemoryGiB == 0 && c.startedBoxCount == 0
			c.resourcesMutex.RUnlock()
			if cleared {
				return
			}
		}
	}
}

func TestCollectorKeepsLastAllocationWhenRuntimeCloses(t *testing.T) {
	client, err := blclient.NewClient(t.Context(), blclient.ClientConfig{HomeDir: t.TempDir(), Logger: quietLogger()})
	if err != nil {
		t.Fatal(err)
	}
	if err := client.Close(); err != nil {
		t.Fatal(err)
	}
	reset(t)
	synctest.Test(t, func(t *testing.T) {
		ctx, cancel := context.WithCancel(t.Context())
		defer cancel()
		var logs bytes.Buffer
		var observed []float64
		c := NewCollector(CollectorConfig{
			Logger: slog.New(slog.NewTextHandler(&logs, nil)), Boxlite: client, WindowSize: 2,
			CPUUsageSnapshotInterval:           10 * time.Second,
			AllocatedResourcesSnapshotInterval: 10 * time.Second,
			ObserveCPU:                         func(_ time.Time, value float64) { observed = append(observed, value) },
		})
		c.allocatedCPU, c.allocatedMemoryGiB, c.startedBoxCount = 4, 1.5, 2
		c.Start(ctx)
		synctest.Wait()
		time.Sleep(runtimeMetricsSnapshotInterval)
		synctest.Wait()
		cancel()
		synctest.Wait()
		if !strings.Contains(logs.String(), "Error listing boxes") || runtimeSampleFailures.Load() != 1 {
			t.Fatalf("expected allocation and runtime read failures: %s", logs.String())
		}
		if c.allocatedCPU != 4 || c.allocatedMemoryGiB != 1.5 || c.startedBoxCount != 2 {
			t.Fatal("failed list discarded the last usable allocation")
		}
		if avg, err := c.collectCPUUsageAverage(); err != nil || len(observed) != 1 || avg != observed[0] {
			t.Fatalf("CPU sampler: mean=%v observations=%v err=%v", avg, observed, err)
		}
	})
}

func TestRunnerResourceLogUsesMinuteCPUMaximumAndHomeDisk(t *testing.T) {
	var askedPath string
	c := newTestCollector("/boxlite-home", disk.UsageStat{Total: 400 * bytesPerGiB, Used: 100 * bytesPerGiB, UsedPercent: 25}, &askedPath)
	var logs bytes.Buffer
	c.log = slog.New(slog.NewJSONHandler(&logs, nil))
	now := time.Now()
	c.cpuRing = ring.New(3)
	for _, sample := range []CPUSnapshot{{now.Add(-61 * time.Second), 100}, {now.Add(-30 * time.Second), 40}, {now.Add(-5 * time.Second), 80}} {
		c.cpuRing.Value = sample
		c.cpuRing = c.cpuRing.Next()
	}
	c.logResourceSnapshot(context.Background(), now)
	var entry map[string]any
	if err := json.Unmarshal(logs.Bytes(), &entry); err != nil {
		t.Fatal(err)
	}
	if entry["event"] != "runner.resource.usage" || entry["cpuPercent"] != float64(80) || entry["diskPercent"] != float64(25) || entry["diskUsedGiB"] != float64(100) || entry["diskTotalGiB"] != float64(400) || askedPath != "/boxlite-home" {
		t.Fatalf("incorrect resource log: %v, path=%s", entry, askedPath)
	}
	if percent, ok := entry["memoryPercent"].(float64); !ok || percent < 0 || percent > 100 {
		t.Fatalf("invalid memory percentage: %v", entry)
	}
	logs.Reset()
	c.logResourceSnapshot(context.Background(), now.Add(2*time.Minute))
	if strings.Contains(logs.String(), "runner.resource.usage") || !strings.Contains(logs.String(), "Failed to collect recent CPU") {
		t.Fatal("reported stale CPU as current resource usage")
	}
}

func TestRunnerResourceLogMinuteCadenceAndShutdown(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		var path string
		c := newTestCollector("/home", disk.UsageStat{Total: bytesPerGiB}, &path)
		var logs bytes.Buffer
		c.log = slog.New(slog.NewJSONHandler(&logs, nil))
		ctx, cancel := context.WithCancel(context.Background())
		done := make(chan struct{})
		go func() { defer close(done); c.logResourceUsage(ctx) }()
		synctest.Wait()
		time.Sleep(59 * time.Second)
		if logs.Len() != 0 {
			t.Fatal("resource log ran before a minute")
		}
		c.cpuMutex.Lock()
		c.cpuRing.Value = CPUSnapshot{time.Now(), 50}
		c.cpuMutex.Unlock()
		time.Sleep(time.Second)
		synctest.Wait()
		if strings.Count(logs.String(), "runner.resource.usage") != 1 {
			t.Fatalf("expected one minute log: %s", logs.String())
		}
		cancel()
		<-done
	})
}

func TestCollectReportsTheBoxliteHomeFilesystem(t *testing.T) {
	const home = "/var/lib/boxlite"
	usage := disk.UsageStat{Total: 400 * bytesPerGiB, Used: 100 * bytesPerGiB, UsedPercent: 25}
	var askedPath string

	got, err := newTestCollector(home, usage, &askedPath).collect(context.Background())
	if err != nil {
		t.Fatalf("collect() error = %v", err)
	}

	if got.TotalDiskGiB != 400 || got.AllocatedDiskGiB != 100 || got.DiskUsagePercentage != 25 {
		t.Fatalf("disk metrics = total %v GiB, used %v GiB, %v%%; want 400 GiB, 100 GiB, 25%% from the BoxLite home",
			got.TotalDiskGiB, got.AllocatedDiskGiB, got.DiskUsagePercentage)
	}
	if askedPath != home {
		t.Fatalf("disk usage was read for %q, want the BoxLite home %q", askedPath, home)
	}
}

func TestCollectRejectsAZeroCapacityHome(t *testing.T) {
	var askedPath string

	_, err := newTestCollector("/var/lib/boxlite", disk.UsageStat{}, &askedPath).collect(context.Background())
	if err == nil || !strings.Contains(err.Error(), "reports zero capacity") {
		t.Fatalf("collect() error = %v, want a zero-capacity rejection", err)
	}
}

func TestMemoryObservationUsesMinuteSampleDespiteOtherMetricFailures(t *testing.T) {
	var path string
	c := newTestCollector("/home", disk.UsageStat{}, &path)
	reads, observations := 0, 0
	c.memoryUsage = func(context.Context) (*mem.VirtualMemoryStat, error) {
		reads++
		return &mem.VirtualMemoryStat{Total: bytesPerGiB, UsedPercent: 80.000001}, nil
	}
	now := time.Now()
	c.observeMemory = func(_ context.Context, sampledAt time.Time, percent float64) {
		observations++
		if sampledAt != now || percent != 80.000001 {
			t.Fatal("changed host sample or rounded strict threshold")
		}
	}
	// A disk error must not suppress the memory observation.
	c.logResourceSnapshot(context.Background(), now)
	// Nor may a missing CPU history suppress the next minute's observation.
	c.cpuRing = ring.New(1)
	c.logResourceSnapshot(context.Background(), now)
	if observations != 2 || reads != 2 {
		t.Fatalf("observations=%d reads=%d", observations, reads)
	}
	c.memoryUsage = func(context.Context) (*mem.VirtualMemoryStat, error) { return nil, errors.New("unreadable") }
	c.logResourceSnapshot(context.Background(), now)
	if observations != 2 {
		t.Fatal("observed invalid memory")
	}
}

func TestMemoryObservationOnlyRunsOnMinuteTicker(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		var path string
		c := newTestCollector("/home", disk.UsageStat{Total: bytesPerGiB}, &path)
		c.memoryUsage = func(context.Context) (*mem.VirtualMemoryStat, error) {
			return &mem.VirtualMemoryStat{Total: bytesPerGiB, UsedPercent: 90}, nil
		}
		observations := 0
		c.observeMemory = func(context.Context, time.Time, float64) { observations++ }
		if _, err := c.collect(context.Background()); err != nil {
			t.Fatal(err)
		}
		if observations != 0 {
			t.Fatal("health collection triggered incident")
		}
		ctx, cancel := context.WithCancel(context.Background())
		done := make(chan struct{})
		go func() { defer close(done); c.logResourceUsage(ctx) }()
		synctest.Wait()
		time.Sleep(59 * time.Second)
		if observations != 0 {
			t.Fatal("early memory observation")
		}
		time.Sleep(time.Second)
		synctest.Wait()
		if observations != 1 {
			t.Fatal("missing minute observation")
		}
		time.Sleep(time.Minute)
		synctest.Wait()
		if observations != 2 {
			t.Fatal("missing next minute observation")
		}
		cancel()
		<-done
	})
}
