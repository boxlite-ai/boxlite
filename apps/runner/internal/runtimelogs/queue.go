// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package runtimelogs

import (
	"sync"
	"time"
)

const (
	DefaultMaxTotalBytes    = 64 * 1024 * 1024 // 64 MiB host limit
	DefaultMaxOrgBytes      = 32 * 1024 * 1024 // 32 MiB per-organization limit
	DefaultMaxBatchRecords  = 256
	DefaultMaxBatchBytes    = 256 * 1024 // 256 KiB uncompressed target per upload batch
	DefaultReservedGapSlots = 16
	entryOverheadBytes      = 96
)

// Entry mirrors one assembled line or inline gap produced by Rust or Go.
type Entry struct {
	TimestampMS    int64
	Source         string
	Stream         string
	ExecutionID    string
	Body           string
	IsPartial      bool
	IsTruncated    bool
	GapReason      string
	DroppedRecords *uint64
	DroppedBytes   *uint64
}

func (e Entry) IsGap() bool { return e.GapReason != "" }

func (e Entry) ApproxBytes() int {
	return len(e.Body) + len(e.ExecutionID) + len(e.GapReason) + entryOverheadBytes
}

// SequencedRecord is one Entry frozen with its per-epoch monotonic sequence number.
type SequencedRecord struct {
	Seq   uint64
	Entry Entry
}

// InFlightBatch is one frozen upload batch for a single (BoxID, Epoch).
type InFlightBatch struct {
	OrgID          string
	BoxID          string
	Epoch          uint32
	Records        []SequencedRecord
	ApproxBytes    int
	PureGap        bool
	NormalRecords  uint64
	NormalBodySize uint64
	Attempts       int
}

type boxKey struct {
	boxID string
	epoch uint32
}

type boxQueue struct {
	orgID       string
	boxID       string
	epoch       uint32
	nextSeq     uint64
	headGap     *Entry // permanent-reject gap inserted BEFORE queued entries
	entries     []Entry
	tailGap     *Entry // queue-full gap inserted AFTER queued entries
	gapSlots    int    // count of Rust gap entries preserved inside entries
	queuedBytes int
	inFlight    *InFlightBatch
	retryAt     time.Time
	closed      bool
	aborted     bool
}

func (b *boxQueue) hasPendingWork() bool {
	return b.headGap != nil || len(b.entries) > 0 || b.tailGap != nil
}

// QueueConfig tunes FairQueue bounds.
type QueueConfig struct {
	MaxTotalBytes   int
	MaxOrgBytes     int
	MaxBatchRecords int
	MaxBatchBytes   int
}

func (c QueueConfig) withDefaults() QueueConfig {
	if c.MaxTotalBytes <= 0 {
		c.MaxTotalBytes = DefaultMaxTotalBytes
	}
	if c.MaxOrgBytes <= 0 {
		c.MaxOrgBytes = DefaultMaxOrgBytes
	}
	if c.MaxOrgBytes > c.MaxTotalBytes {
		c.MaxOrgBytes = c.MaxTotalBytes
	}
	if c.MaxBatchRecords <= 0 {
		c.MaxBatchRecords = DefaultMaxBatchRecords
	}
	if c.MaxBatchBytes <= 0 {
		c.MaxBatchBytes = DefaultMaxBatchBytes
	}
	return c
}

// FairQueue enforces global (64 MiB) and per-org (32 MiB) memory caps across
// queued, in-flight, and retrying batches, schedules across orgs round-robin,
// enforces at most one in-flight batch per (boxID, epoch), and assigns monotonic
// seq numbers at batch dequeue time so gap causality (gap(A) -> B -> gap(C)) holds.
type FairQueue struct {
	mu         sync.Mutex
	cfg        QueueConfig
	totalBytes int
	orgBytes   map[string]int
	orgBoxes   map[string][]boxKey
	orgCursor  map[string]int
	orgOrder   []string
	nextOrgIdx int
	boxes      map[boxKey]*boxQueue
	notifyCh   chan struct{}
}

func NewFairQueue(cfg QueueConfig) *FairQueue {
	return &FairQueue{
		cfg:       cfg.withDefaults(),
		orgBytes:  make(map[string]int),
		orgBoxes:  make(map[string][]boxKey),
		orgCursor: make(map[string]int),
		boxes:     make(map[boxKey]*boxQueue),
		notifyCh:  make(chan struct{}, 1),
	}
}

// Notify returns a channel signaled whenever new work or capacity becomes ready.
func (q *FairQueue) Notify() <-chan struct{} {
	return q.notifyCh
}

func (q *FairQueue) signal() {
	select {
	case q.notifyCh <- struct{}{}:
	default:
	}
}

func (q *FairQueue) ensureBoxLocked(orgID, boxID string, epoch uint32) *boxQueue {
	key := boxKey{boxID: boxID, epoch: epoch}
	if b, ok := q.boxes[key]; ok {
		return b
	}
	b := &boxQueue{
		orgID:   orgID,
		boxID:   boxID,
		epoch:   epoch,
		nextSeq: 1,
	}
	q.boxes[key] = b
	if _, exists := q.orgBoxes[orgID]; !exists {
		q.orgOrder = append(q.orgOrder, orgID)
	}
	q.orgBoxes[orgID] = append(q.orgBoxes[orgID], key)
	return b
}

// Enqueue appends entries for (orgID, boxID, epoch). When host or per-org memory
// limits are exceeded, new normal entries are dropped and accumulated into tailGap
// (placed AFTER already-queued entries). Rust-produced gap entries use a small
// reserved per-box slot budget so their reason and counts are not overwritten.
func (q *FairQueue) Enqueue(orgID, boxID string, epoch uint32, entries []Entry) (dropped uint64) {
	if len(entries) == 0 {
		return 0
	}
	q.mu.Lock()
	defer q.mu.Unlock()

	b := q.ensureBoxLocked(orgID, boxID, epoch)
	if b.aborted {
		return uint64(len(entries))
	}

	for _, e := range entries {
		cost := e.ApproxBytes()
		fits := q.totalBytes+cost <= q.cfg.MaxTotalBytes && q.orgBytes[orgID]+cost <= q.cfg.MaxOrgBytes

		if e.IsGap() {
			if fits || b.gapSlots < DefaultReservedGapSlots {
				// Preserve Rust gap verbatim; coalesce only if adjacent with identical key/reason.
				if b.tailGap != nil {
					if canMergeGap(b.tailGap, &e) {
						mergeGapInto(b.tailGap, e)
						continue
					}
					// Flush existing tailGap into entries before appending distinct gap.
					b.entries = append(b.entries, *b.tailGap)
					b.gapSlots++
					b.tailGap = nil
				}
				if n := len(b.entries); n > 0 && b.entries[n-1].IsGap() && canMergeGap(&b.entries[n-1], &e) {
					mergeGapInto(&b.entries[n-1], e)
				} else {
					b.entries = append(b.entries, e)
					b.gapSlots++
					if fits {
						q.addBytesLocked(b, cost)
					}
				}
				continue
			}
			// Gap slot budget exhausted: merge into tailGap if compatible.
			if b.tailGap == nil {
				cp := e
				b.tailGap = &cp
			} else if canMergeGap(b.tailGap, &e) {
				mergeGapInto(b.tailGap, e)
			}
			continue
		}

		if !fits {
			dropped++
			one := uint64(1)
			bodyLen := uint64(len(e.Body))
			g := Entry{
				TimestampMS:    e.TimestampMS,
				Source:         e.Source,
				Stream:         e.Stream,
				ExecutionID:    e.ExecutionID,
				GapReason:      "runner_queue_full",
				DroppedRecords: &one,
				DroppedBytes:   &bodyLen,
			}
			if b.tailGap == nil {
				b.tailGap = &g
			} else if canMergeGap(b.tailGap, &g) {
				mergeGapInto(b.tailGap, g)
			} else {
				// Distinct stream/source hit queue full: preserve previous tailGap in reserved slot if available.
				if b.gapSlots < DefaultReservedGapSlots {
					b.entries = append(b.entries, *b.tailGap)
					b.gapSlots++
					b.tailGap = &g
				} else {
					// Fallback box-level queue-full summary without fabricating unknown stream counts.
					b.tailGap.Source = ""
					b.tailGap.Stream = ""
					b.tailGap.ExecutionID = ""
					b.tailGap.GapReason = "runner_queue_full"
					mergeGapInto(b.tailGap, g)
				}
			}
			continue
		}

		// Flush tailGap before appending new normal entry so order stays B -> gap(C) -> D.
		if b.tailGap != nil {
			b.entries = append(b.entries, *b.tailGap)
			b.gapSlots++
			b.tailGap = nil
		}
		b.entries = append(b.entries, e)
		q.addBytesLocked(b, cost)
	}

	q.signal()
	return dropped
}

// MarkClosed marks the box stream drained so any trailing pure-gap batch is flushed.
func (q *FairQueue) MarkClosed(boxID string, epoch uint32) {
	q.mu.Lock()
	defer q.mu.Unlock()
	key := boxKey{boxID: boxID, epoch: epoch}
	b, ok := q.boxes[key]
	if !ok {
		return
	}
	b.closed = true
	if !b.hasPendingWork() && b.inFlight == nil {
		q.removeBoxLocked(key, b)
		return
	}
	q.signal()
}

// Dequeue picks the next ready batch using per-organization round-robin scheduling.
// Returns (batch, nextRetryWait). If batch is nil and nextRetryWait > 0, caller
// should wait up to nextRetryWait or Notify().
func (q *FairQueue) Dequeue(now time.Time) (*InFlightBatch, time.Duration) {
	q.mu.Lock()
	defer q.mu.Unlock()

	if len(q.orgOrder) == 0 {
		return nil, 0
	}

	var minWait time.Duration
	numOrgs := len(q.orgOrder)
	for i := 0; i < numOrgs; i++ {
		orgIdx := (q.nextOrgIdx + i) % numOrgs
		orgID := q.orgOrder[orgIdx]
		keys := q.orgBoxes[orgID]
		if len(keys) == 0 {
			continue
		}
		startBox := q.orgCursor[orgID] % len(keys)
		for j := 0; j < len(keys); j++ {
			boxIdx := (startBox + j) % len(keys)
			key := keys[boxIdx]
			b := q.boxes[key]
			if b == nil || b.aborted {
				continue
			}

			// Retry an existing frozen in-flight batch if its backoff expired.
			if b.inFlight != nil {
				if !b.retryAt.IsZero() {
					if now.Before(b.retryAt) {
						wait := b.retryAt.Sub(now)
						if minWait == 0 || wait < minWait {
							minWait = wait
						}
						continue
					}
					b.retryAt = time.Time{}
					b.inFlight.Attempts++
					q.orgCursor[orgID] = (boxIdx + 1) % len(keys)
					q.nextOrgIdx = (orgIdx + 1) % numOrgs
					return b.inFlight, 0
				}
				// Currently uploading on another worker; max 1 in-flight per box.
				continue
			}

			if !b.hasPendingWork() {
				if b.closed {
					q.removeBoxLocked(key, b)
				}
				continue
			}

			batch := q.assembleBatchLocked(b)
			b.inFlight = batch
			q.orgCursor[orgID] = (boxIdx + 1) % len(keys)
			q.nextOrgIdx = (orgIdx + 1) % numOrgs
			return batch, 0
		}
	}

	return nil, minWait
}

func (q *FairQueue) assembleBatchLocked(b *boxQueue) *InFlightBatch {
	records := make([]SequencedRecord, 0, min(q.cfg.MaxBatchRecords, len(b.entries)+2))
	batchBytes := 0
	var normalCount uint64
	var normalBody uint64
	pureGap := true

	appendRec := func(e Entry, deductedFromQueue bool) {
		seq := b.nextSeq
		b.nextSeq++
		records = append(records, SequencedRecord{Seq: seq, Entry: e})
		cost := e.ApproxBytes()
		batchBytes += cost
		if !e.IsGap() {
			pureGap = false
			normalCount++
			normalBody += uint64(len(e.Body))
		}
		if !deductedFromQueue {
			// Account for gap record while in flight without exceeding hard accounting consistency.
			q.addBytesLocked(b, cost)
		}
	}

	if b.headGap != nil {
		g := *b.headGap
		b.headGap = nil
		appendRec(g, false)
	}

	consumed := 0
	for consumed < len(b.entries) && len(records) < q.cfg.MaxBatchRecords {
		e := b.entries[consumed]
		cost := e.ApproxBytes()
		if len(records) > 0 && batchBytes+cost > q.cfg.MaxBatchBytes {
			break
		}
		if e.IsGap() && b.gapSlots > 0 {
			b.gapSlots--
		}
		appendRec(e, true)
		consumed++
	}
	if consumed > 0 {
		remaining := len(b.entries) - consumed
		copy(b.entries, b.entries[consumed:])
		clear(b.entries[remaining:])
		b.entries = b.entries[:remaining]
	}

	// Only emit tailGap once all preceding queued entries have been drained (preserves B -> gap(C)).
	if len(b.entries) == 0 && b.tailGap != nil && len(records) < q.cfg.MaxBatchRecords {
		g := *b.tailGap
		b.tailGap = nil
		appendRec(g, false)
	}

	return &InFlightBatch{
		OrgID:          b.orgID,
		BoxID:          b.boxID,
		Epoch:          b.epoch,
		Records:        records,
		ApproxBytes:    batchBytes,
		PureGap:        pureGap,
		NormalRecords:  normalCount,
		NormalBodySize: normalBody,
		Attempts:       1,
	}
}

// AckSuccess marks the box's in-flight batch committed and frees its memory.
func (q *FairQueue) AckSuccess(boxID string, epoch uint32) {
	q.mu.Lock()
	defer q.mu.Unlock()
	key := boxKey{boxID: boxID, epoch: epoch}
	b, ok := q.boxes[key]
	if !ok || b.inFlight == nil {
		return
	}
	q.subBytesLocked(b, b.inFlight.ApproxBytes)
	b.inFlight = nil
	b.retryAt = time.Time{}
	if b.closed && !b.hasPendingWork() {
		q.removeBoxLocked(key, b)
	} else if b.hasPendingWork() {
		q.signal()
	}
}

// ScheduleRetry keeps the exact frozen batch (same epoch + seq) in flight until retryAt.
func (q *FairQueue) ScheduleRetry(boxID string, epoch uint32, retryAt time.Time) {
	q.mu.Lock()
	defer q.mu.Unlock()
	key := boxKey{boxID: boxID, epoch: epoch}
	b, ok := q.boxes[key]
	if !ok || b.inFlight == nil || b.aborted {
		return
	}
	b.retryAt = retryAt
	q.signal()
}

// HandlePermanentReject drops the rejected batch, inserts a collector_rejected headGap
// in front of queued entries (preserving gap(A) -> B order), and never reuses seq.
// If the rejected batch was pure-gap, skips without infinite loop.
func (q *FairQueue) HandlePermanentReject(boxID string, epoch uint32, nowMS int64) (droppedPureGap bool) {
	q.mu.Lock()
	defer q.mu.Unlock()
	key := boxKey{boxID: boxID, epoch: epoch}
	b, ok := q.boxes[key]
	if !ok || b.inFlight == nil {
		return false
	}
	batch := b.inFlight
	q.subBytesLocked(b, batch.ApproxBytes)
	b.inFlight = nil
	b.retryAt = time.Time{}

	if batch.PureGap {
		if b.closed && !b.hasPendingWork() {
			q.removeBoxLocked(key, b)
		} else if b.hasPendingWork() {
			q.signal()
		}
		return true
	}

	recs := batch.NormalRecords
	bytes := batch.NormalBodySize
	gap := Entry{
		TimestampMS:    nowMS,
		GapReason:      "collector_rejected",
		DroppedRecords: &recs,
		DroppedBytes:   &bytes,
	}
	if b.headGap == nil {
		b.headGap = &gap
	} else if canMergeGap(b.headGap, &gap) {
		mergeGapInto(b.headGap, gap)
	} else {
		b.headGap = &gap
	}
	q.signal()
	return false
}

// AbortBoxEpoch permanently stops uploading for (boxID, epoch) (e.g. 401/403/409).
func (q *FairQueue) AbortBoxEpoch(boxID string, epoch uint32) {
	q.mu.Lock()
	defer q.mu.Unlock()
	key := boxKey{boxID: boxID, epoch: epoch}
	b, ok := q.boxes[key]
	if !ok {
		return
	}
	b.aborted = true
	q.removeBoxLocked(key, b)
}

// Stats returns current total and per-org accounted bytes for observability and tests.
func (q *FairQueue) Stats() (totalBytes int, orgBytes map[string]int) {
	q.mu.Lock()
	defer q.mu.Unlock()
	cp := make(map[string]int, len(q.orgBytes))
	for k, v := range q.orgBytes {
		cp[k] = v
	}
	return q.totalBytes, cp
}

// HasPending returns true while any box still holds queued, gap, or in-flight work.
func (q *FairQueue) HasPending() bool {
	q.mu.Lock()
	defer q.mu.Unlock()
	for _, b := range q.boxes {
		if !b.aborted && (b.inFlight != nil || b.hasPendingWork()) {
			return true
		}
	}
	return false
}

func (q *FairQueue) addBytesLocked(b *boxQueue, delta int) {
	if delta <= 0 {
		return
	}
	b.queuedBytes += delta
	q.totalBytes += delta
	q.orgBytes[b.orgID] += delta
}

func (q *FairQueue) subBytesLocked(b *boxQueue, delta int) {
	if delta <= 0 {
		return
	}
	if delta > b.queuedBytes {
		delta = b.queuedBytes
	}
	b.queuedBytes -= delta
	q.totalBytes = max(0, q.totalBytes-delta)
	q.orgBytes[b.orgID] = max(0, q.orgBytes[b.orgID]-delta)
	if q.orgBytes[b.orgID] == 0 {
		delete(q.orgBytes, b.orgID)
	}
}

func (q *FairQueue) removeBoxLocked(key boxKey, b *boxQueue) {
	if b.queuedBytes > 0 {
		q.subBytesLocked(b, b.queuedBytes)
	}
	delete(q.boxes, key)
	keys := q.orgBoxes[b.orgID]
	for i, k := range keys {
		if k == key {
			keys = append(keys[:i], keys[i+1:]...)
			break
		}
	}
	if len(keys) == 0 {
		delete(q.orgBoxes, b.orgID)
		delete(q.orgCursor, b.orgID)
		for i, org := range q.orgOrder {
			if org == b.orgID {
				q.orgOrder = append(q.orgOrder[:i], q.orgOrder[i+1:]...)
				if q.nextOrgIdx >= len(q.orgOrder) {
					q.nextOrgIdx = 0
				}
				break
			}
		}
	} else {
		q.orgBoxes[b.orgID] = keys
	}
}

func canMergeGap(a, b *Entry) bool {
	return a.Source == b.Source &&
		a.Stream == b.Stream &&
		a.ExecutionID == b.ExecutionID &&
		a.GapReason == b.GapReason
}

func mergeGapInto(dst *Entry, src Entry) {
	dst.TimestampMS = src.TimestampMS
	if dst.DroppedRecords != nil && src.DroppedRecords != nil {
		sum := *dst.DroppedRecords + *src.DroppedRecords
		dst.DroppedRecords = &sum
	} else {
		dst.DroppedRecords = nil
	}
	if dst.DroppedBytes != nil && src.DroppedBytes != nil {
		sum := *dst.DroppedBytes + *src.DroppedBytes
		dst.DroppedBytes = &sum
	} else {
		dst.DroppedBytes = nil
	}
}
