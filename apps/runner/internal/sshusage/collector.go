// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

// Package sshusage subscribes to accepted SSH authentications on running Cloud boxes.
package sshusage

import (
	"context"
	"errors"
	"log/slog"
	"math"
	"sync"
	"time"

	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/common-go/pkg/featureusage"
)

type Source interface {
	WatchSSHUsage(context.Context, string, func(*boxlite.SSHUsageBatch)) error
}

type guestRun struct {
	nativeID  string
	cloudID   string
	pid       int
	startedAt time.Time
}

type subscription struct {
	run    guestRun
	cancel context.CancelFunc
	done   chan struct{}
}

type Collector struct {
	ctx     context.Context
	source  Source
	record  func(featureusage.Event) bool
	logger  *slog.Logger
	mu      sync.Mutex
	active  map[string]*subscription
	wanted  map[string]guestRun
	workers sync.WaitGroup
}

func New(ctx context.Context, source Source, record func(featureusage.Event) bool, logger *slog.Logger) *Collector {
	return &Collector{ctx: ctx, source: source, record: record, logger: logger, active: make(map[string]*subscription)}
}

// Reconcile consumes the successful inventory snapshot already read by BoxSync.
func (c *Collector) Reconcile(boxes []boxlite.BoxInfo) {
	c.mu.Lock()
	defer c.mu.Unlock()
	if c.active == nil || c.ctx.Err() != nil {
		return
	}
	c.wanted = make(map[string]guestRun, len(boxes))
	for _, box := range boxes {
		if box.Running && cloudBoxID(box.Name) {
			c.wanted[box.ID] = guestRun{nativeID: box.ID, cloudID: box.Name, pid: box.PID, startedAt: box.StartedAt.UTC()}
		}
	}
	for id, sub := range c.active {
		if c.wanted[id] == sub.run {
			continue
		}
		sub.cancel()
		select {
		case <-sub.done:
			delete(c.active, id)
		default:
			// The reader owns this slot until WatchSSHUsage returns.
		}
	}
	for id, run := range c.wanted {
		if c.active[id] == nil {
			c.startLocked(run)
		}
	}
}

func (c *Collector) startLocked(run guestRun) {
	ctx, cancel := context.WithCancel(c.ctx)
	sub := &subscription{run: run, cancel: cancel, done: make(chan struct{})}
	c.active[run.nativeID] = sub
	c.workers.Add(1)
	go func() {
		defer c.workers.Done()
		c.watch(ctx, run)
		c.mu.Lock()
		defer c.mu.Unlock()
		close(sub.done)
		if ctx.Err() == nil {
			// Keep an unsupported run registered until the inventory changes.
			return
		}
		delete(c.active, run.nativeID)
		if next, ok := c.wanted[run.nativeID]; ok && c.ctx.Err() == nil {
			c.startLocked(next)
		}
	}()
}

func (c *Collector) Close() {
	c.mu.Lock()
	for _, sub := range c.active {
		sub.cancel()
	}
	c.active = nil
	c.wanted = nil
	c.mu.Unlock()
	c.workers.Wait()
}

func (c *Collector) watch(ctx context.Context, run guestRun) {
	delay := time.Second
	var dropped uint64
	for ctx.Err() == nil {
		err := c.source.WatchSSHUsage(ctx, run.nativeID, func(batch *boxlite.SSHUsageBatch) {
			c.mu.Lock()
			defer c.mu.Unlock()
			if c.wanted[run.nativeID] != run || c.ctx.Err() != nil {
				return
			}
			delay = time.Second
			if batch.DroppedTotal != dropped {
				dropped = batch.DroppedTotal
				c.logger.WarnContext(ctx, "Guest SSH usage buffer dropped observations", "boxId", run.cloudID, "droppedTotal", dropped)
			}
			for _, event := range batch.Events {
				if event.OccurredAtMS <= math.MaxInt64 {
					c.record(featureusage.Event{ID: event.ID, BoxID: run.cloudID, Kind: featureusage.SSH, OccurredAt: time.UnixMilli(int64(event.OccurredAtMS)).UTC()})
				}
			}
		})
		if ctx.Err() != nil {
			return
		}
		var native *boxlite.Error
		if errors.As(err, &native) && native.Code == boxlite.ErrUnsupported {
			c.logger.WarnContext(ctx, "Guest does not support SSH usage subscriptions", "boxId", run.cloudID)
			return
		}
		if delay == time.Second {
			c.logger.WarnContext(ctx, "SSH usage subscription disconnected", "boxId", run.cloudID)
		}
		select {
		case <-ctx.Done():
			return
		case <-time.After(delay):
			delay = min(2*delay, time.Minute)
		}
	}
}

func cloudBoxID(value string) bool {
	if len(value) != 12 {
		return false
	}
	for _, char := range value {
		if !(char >= 'a' && char <= 'z' || char >= 'A' && char <= 'Z' || char >= '0' && char <= '9') {
			return false
		}
	}
	return true
}
