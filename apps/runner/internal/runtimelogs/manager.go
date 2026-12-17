// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package runtimelogs

import (
	"context"
	"errors"
	"io"
	"log/slog"
	"sync"
	"time"

	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
)

// Policy is delivered by the control plane on CREATE_BOX / START_BOX.
type Policy struct {
	MainEnabled bool
	ExecEnabled bool
	Epoch       uint32
}

func (p Policy) Enabled() bool {
	return (p.MainEnabled || p.ExecEnabled) && p.Epoch > 0
}

// BatchReader abstracts *boxlite.RunnerLogsReader for unit testing.
type BatchReader interface {
	NextBatch(ctx context.Context) (*boxlite.RunnerLogBatch, error)
	Close() error
}

// ManagerConfig configures the per-host runtime logs manager.
type ManagerConfig struct {
	CollectorEndpoint string
	RunnerToken       string
	Queue             QueueConfig
	RateLimit         boxlite.RunnerRuntimeLogConfig
	Workers           int
	Logger            *slog.Logger
}

type activeRun struct {
	epoch  uint32
	cancel context.CancelFunc
	done   chan struct{}
}

// Manager owns all active per-box Rust log readers, the shared FairQueue, and the Uploader.
// Log errors never fail or block Box creation, start, exec, attach, or shutdown.
type Manager struct {
	cfg      ManagerConfig
	queue    *FairQueue
	uploader *Uploader
	logger   *slog.Logger

	rootCtx context.Context
	mu      sync.Mutex
	active  map[string]*activeRun
	closed  bool
}

func NewManager(parent context.Context, cfg ManagerConfig) *Manager {
	logger := cfg.Logger
	if logger == nil {
		logger = slog.Default()
	}
	q := NewFairQueue(cfg.Queue)
	u := NewUploader(q, UploaderConfig{
		Endpoint:    cfg.CollectorEndpoint,
		RunnerToken: cfg.RunnerToken,
		Workers:     cfg.Workers,
		Logger:      logger,
	})
	m := &Manager{
		cfg:      cfg,
		queue:    q,
		uploader: u,
		logger:   logger,
		rootCtx:  parent,
		active:   make(map[string]*activeRun),
	}
	if cfg.CollectorEndpoint != "" {
		u.Start(parent)
	}
	return m
}

// Enabled reports whether a central runtime-logs collector endpoint is configured.
func (m *Manager) Enabled() bool {
	return m != nil && m.cfg.CollectorEndpoint != ""
}

// BuildRustConfig produces the Rust processor config for one Box run.
func (m *Manager) BuildRustConfig(policy Policy) boxlite.RunnerRuntimeLogConfig {
	cfg := m.cfg.RateLimit
	cfg.MainEnabled = policy.MainEnabled
	cfg.ExecEnabled = policy.ExecEnabled
	return cfg
}

// AttachReader starts consuming batches from an already-configured BatchReader
// for (boxID, orgID, policy.Epoch). Any earlier reader for the same boxID is
// detached cleanly so duplicate subscriptions cannot accumulate.
func (m *Manager) AttachReader(boxID, orgID string, epoch uint32, reader BatchReader) {
	if m == nil || reader == nil || !m.Enabled() || epoch == 0 {
		if reader != nil {
			_ = reader.Close()
		}
		return
	}

	m.mu.Lock()
	if m.closed {
		m.mu.Unlock()
		_ = reader.Close()
		return
	}
	if prev, ok := m.active[boxID]; ok {
		prev.cancel()
		delete(m.active, boxID)
	}
	runCtx, cancel := context.WithCancel(m.rootCtx)
	run := &activeRun{
		epoch:  epoch,
		cancel: cancel,
		done:   make(chan struct{}),
	}
	m.active[boxID] = run
	m.mu.Unlock()

	go func() {
		defer close(run.done)
		defer func() {
			_ = reader.Close()
			m.queue.MarkClosed(boxID, epoch)
			m.mu.Lock()
			if m.active[boxID] == run {
				delete(m.active, boxID)
			}
			m.mu.Unlock()
		}()

		for {
			batch, err := reader.NextBatch(runCtx)
			if err != nil {
				if !errors.Is(err, io.EOF) && !errors.Is(err, context.Canceled) {
					m.logger.Warn("runtime logs reader stopped with error",
						"box_id", boxID, "epoch", epoch, "error", err)
				}
				return
			}
			if batch == nil || len(batch.Entries) == 0 {
				continue
			}
			entries := make([]Entry, len(batch.Entries))
			for i, e := range batch.Entries {
				entries[i] = Entry{
					TimestampMS:    e.TimestampMS,
					Source:         e.Source,
					Stream:         e.Stream,
					ExecutionID:    e.ExecutionID,
					Body:           e.Body,
					IsPartial:      e.IsPartial,
					IsTruncated:    e.IsTruncated,
					GapReason:      e.GapReason,
					DroppedRecords: e.DroppedRecords,
					DroppedBytes:   e.DroppedBytes,
				}
			}
			m.queue.Enqueue(orgID, boxID, epoch, entries)
		}
	}()
}

// DetachBox cancels and detaches any active log reader for boxID (e.g. on boot failure or destroy).
// Note: on graceful Stop, letting the guest drain EOF naturally preserves tail output;
// DetachBox is used on boot failure or explicit cancel.
func (m *Manager) DetachBox(boxID string) {
	if m == nil {
		return
	}
	m.mu.Lock()
	run, ok := m.active[boxID]
	if ok {
		delete(m.active, boxID)
	}
	m.mu.Unlock()
	if ok {
		run.cancel()
	}
}

// Shutdown waits briefly for readers to finish draining (after VMs stopped),
// cancels any lingering readers, and flushes queued batches within drainTimeout.
func (m *Manager) Shutdown(drainTimeout time.Duration) {
	if m == nil {
		return
	}
	if drainTimeout <= 0 {
		drainTimeout = 5 * time.Second
	}
	deadline := time.Now().Add(drainTimeout)

	m.mu.Lock()
	m.closed = true
	runs := make([]*activeRun, 0, len(m.active))
	for _, r := range m.active {
		runs = append(runs, r)
	}
	m.mu.Unlock()

	// Give readers a short slice to receive final guest EOF batches after boxliteClient.Shutdown().
	readerWait := time.NewTimer(min(2*time.Second, time.Until(deadline)))
	for _, r := range runs {
		select {
		case <-r.done:
		case <-readerWait.C:
			r.cancel()
		}
	}
	readerWait.Stop()
	for _, r := range runs {
		r.cancel()
		<-r.done
	}

	remaining := time.Until(deadline)
	if remaining < 0 {
		remaining = 0
	}
	drainCtx, cancel := context.WithTimeout(context.Background(), remaining)
	defer cancel()
	if m.cfg.CollectorEndpoint != "" {
		m.uploader.Shutdown(drainCtx)
	}
}
