// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0-only

package executor

import (
	"errors"
	"sync"
	"time"

	apiclient "github.com/boxlite-ai/boxlite/libs/api-client-go"
)

const (
	defaultJobCacheTTL      = 300 * time.Second
	defaultJobCacheCapacity = 1024
)

var (
	ErrDirectCreateCapacity     = errors.New("direct create job capacity reached")
	ErrDirectCreateShuttingDown = errors.New("runner is shutting down")
)

type jobResult struct {
	reportBy       time.Time
	startup        *startupEvidence
	status         apiclient.JobStatus
	resultMetadata any
	errorMessage   *string
}

type jobCacheEntry struct {
	done      bool
	result    *jobResult
	reported  bool
	reporting bool
	expiresAt time.Time
}

type jobCache struct {
	mu       sync.Mutex
	entries  map[string]*jobCacheEntry
	ttl      time.Duration
	capacity int
	now      func() time.Time
}

func newJobCache(ttl time.Duration, capacity int, now func() time.Time) *jobCache {
	return &jobCache{entries: make(map[string]*jobCacheEntry), ttl: ttl, capacity: capacity, now: now}
}

func (c *jobCache) register(jobID string) (*jobCacheEntry, bool, error) {
	c.mu.Lock()
	defer c.mu.Unlock()
	now := c.now()
	// A reporting entry's cached result is the only copy of the report: the
	// sweep must keep it until the in-flight report settles (reported, or
	// abandoned back to evictable), or a duplicate accept would re-execute
	// a job that is mid-report.
	for id, entry := range c.entries {
		if entry.done && !entry.reporting && !now.Before(entry.expiresAt) {
			delete(c.entries, id)
		}
	}
	if entry := c.entries[jobID]; entry != nil {
		return entry, false, nil
	}
	if len(c.entries) >= c.capacity {
		// Capacity may only evict a settled entry: a done-but-unreported one
		// holds the only copy of a result the API never confirmed, and dropping
		// it would strand that job unreported. While report delivery keeps
		// failing, such entries are freed only by the TTL sweep above, so a
		// persistent outage can fill the cache and make register answer
		// ErrDirectCreateCapacity — the accepted fallback — until each entry
		// expires, bounded by the cache TTL.
		var oldestID string
		var oldest time.Time
		for id, entry := range c.entries {
			if entry.done && entry.reported && (oldestID == "" || entry.expiresAt.Before(oldest)) {
				oldestID = id
				oldest = entry.expiresAt
			}
		}
		if oldestID == "" {
			return nil, false, ErrDirectCreateCapacity
		}
		delete(c.entries, oldestID)
	}
	entry := &jobCacheEntry{expiresAt: now.Add(c.ttl)}
	c.entries[jobID] = entry
	return entry, true, nil
}

func (c *jobCache) discardUnclaimed(id string, entry *jobCacheEntry) {
	c.mu.Lock()
	defer c.mu.Unlock()
	if c.entries[id] == entry && !entry.done {
		delete(c.entries, id)
	}
}

func (c *jobCache) complete(entry *jobCacheEntry, result *jobResult) {
	c.mu.Lock()
	defer c.mu.Unlock()
	entry.result = result
	entry.done = true
	entry.expiresAt = c.now().Add(c.ttl)
}

// beginReport claims the single in-flight report for an entry: a duplicate
// accept or a startup replay must not spawn an overlapping report loop for
// the same result. The claim covers completed, not-yet-reported entries only;
// a failed attempt releases it so a later replay can retry the report.
func (c *jobCache) beginReport(entry *jobCacheEntry) bool {
	c.mu.Lock()
	defer c.mu.Unlock()
	if !entry.done || entry.reported || entry.reporting {
		return false
	}
	entry.reporting = true
	return true
}

func (c *jobCache) markReported(entry *jobCacheEntry) {
	c.mu.Lock()
	entry.reported = true
	entry.reporting = false
	c.mu.Unlock()
}

// abandonReport releases the report claim without marking the entry
// reported, so a later replay can retry the report.
func (c *jobCache) abandonReport(entry *jobCacheEntry) {
	c.mu.Lock()
	entry.reporting = false
	c.mu.Unlock()
}

func (c *jobCache) snapshot(entry *jobCacheEntry) (bool, *jobResult, bool) {
	c.mu.Lock()
	defer c.mu.Unlock()
	return entry.done, entry.result, entry.reported
}
