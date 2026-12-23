// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

// Package diskload writes a short burst of data to the data disk. A benchmark
// runner triggers one burst whenever a box create arrives, so the create
// competes with a disk whose write throughput is saturated.
package diskload

import (
	"context"
	"errors"
	"fmt"
	"io"
	"log/slog"
	"math"
	"os"
	"path/filepath"
	"sync"
	"sync/atomic"
	"syscall"
	"time"
)

// FileName is the burst file Init keeps under Dir.
const FileName = "burst"

const (
	// DefaultDuration bounds one burst. The goroutine exits once the deadline
	// passes; the file stays for the next burst.
	DefaultDuration = time.Second
	// DefaultBlockSize is the size of each write. It clears the 4 KiB floor
	// and the 256 KiB minimum with which Hyperdisk reaches its throughput
	// ceiling, sits on the 1 MiB atomic write boundary, and quarters the
	// per-write work (system call, extent conversion) compared to 256 KiB.
	DefaultBlockSize = 1 << 20
	// DefaultWriters is the number of writes kept in flight. Sixteen 1 MiB
	// writes hold 16 MiB against the device, several times the 6 MiB that a
	// ~290 MB/s Hyperdisk needs in flight at its 20 ms loaded latency.
	DefaultWriters = 16
	// DefaultRegion is the size of the burst file the writers cycle through.
	// Init writes it once so that every burst overwrites initialized blocks:
	// fallocate hands out unwritten extents, and ext4 converts each written
	// range under the inode's exclusive i_data_sem at IO completion, which
	// serializes the writers and leaves the device idle between rounds.
	DefaultRegion = 64 << 20
)

type Config struct {
	// Dir holds the burst file. Pass a directory under the runtime's tmp
	// directory: the runtime empties it at startup, so Init recreates the
	// file after every runner start.
	Dir string
	// Logger defaults to slog.Default().
	Logger *slog.Logger
	// TargetMiBPerSec caps the burst at this write throughput; below it the
	// disk's own ceiling applies. Zero or negative writes as fast as the disk
	// accepts.
	TargetMiBPerSec float64
	// Duration, BlockSize, Writers and Region override the defaults; zero
	// selects them.
	Duration  time.Duration
	BlockSize int
	Writers   int
	Region    int
	// OpenDirect replaces the platform open in tests; extra carries the
	// creation flags.
	OpenDirect func(path string, extra int) (int, error)
}

// Result reports one finished burst.
type Result struct {
	Bytes    int64
	Duration time.Duration
	Err      error
}

// MiBPerSecond is the write throughput of the burst.
func (r Result) MiBPerSecond() float64 {
	if r.Duration <= 0 {
		return 0
	}
	return float64(r.Bytes) / (1 << 20) / r.Duration.Seconds()
}

// Load runs at most one burst at a time over the file Init prepares.
type Load struct {
	file      string
	duration  time.Duration
	blockSize int
	writers   int
	region    int
	// target is the paced throughput in bytes per second; zero paces nothing.
	target     int64
	openDirect func(path string, extra int) (int, error)
	log        *slog.Logger
	// block is the write buffer every writer shares. Init fills the file
	// with it while it is still zero, then loads 'x' for the bursts.
	block []byte
	ready atomic.Bool

	mu     sync.Mutex
	active bool
	done   chan struct{}
	last   Result
}

func New(cfg Config) *Load {
	logger := slog.Default()
	if cfg.Logger != nil {
		logger = cfg.Logger
	}
	duration := cfg.Duration
	if duration <= 0 {
		duration = DefaultDuration
	}
	blockSize := cfg.BlockSize
	if blockSize <= 0 {
		blockSize = DefaultBlockSize
	}
	writers := cfg.Writers
	if writers <= 0 {
		writers = DefaultWriters
	}
	openDirect := cfg.OpenDirect
	if openDirect == nil {
		openDirect = openDirectFile
	}
	return &Load{
		file:       filepath.Join(cfg.Dir, FileName),
		duration:   duration,
		blockSize:  blockSize,
		writers:    writers,
		region:     regionSize(cfg.Region, blockSize*writers),
		target:     int64(cfg.TargetMiBPerSec * (1 << 20)),
		openDirect: openDirect,
		log:        logger.With(slog.String("component", "diskload")),
	}
}

// regionSize rounds the configured region down to whole strides so a writer
// that wraps keeps its own offsets; a region smaller than one stride becomes
// exactly one stride.
func regionSize(configured, stride int) int {
	if configured <= 0 {
		configured = DefaultRegion
	}
	if region := configured / stride * stride; region > 0 {
		return region
	}
	return stride
}

// Init prepares the burst file: it preallocates the region and writes every
// block of it once, so that bursts only ever overwrite initialized extents
// and complete inline. Run it in its own goroutine at startup; it does its
// work on the data disk and a Trigger before it finishes starts nothing.
func (l *Load) Init(ctx context.Context) error {
	if err := os.MkdirAll(filepath.Dir(l.file), 0o755); err != nil {
		return fmt.Errorf("create %s: %w", filepath.Dir(l.file), err)
	}
	// The runtime empties its tmp directory before the runner starts, so a
	// leftover file is not expected; replace one anyway.
	if err := os.Remove(l.file); err != nil && !errors.Is(err, os.ErrNotExist) {
		return fmt.Errorf("remove stale %s: %w", l.file, err)
	}
	fd, err := l.openDirect(l.file, syscall.O_CREAT|syscall.O_EXCL)
	if err != nil {
		return fmt.Errorf("create %s: %w", l.file, err)
	}
	defer syscall.Close(fd)
	if err := preallocate(fd, int64(l.region)); err != nil {
		return fmt.Errorf("preallocate %s: %w", l.file, err)
	}
	block, err := newBlock(l.blockSize)
	if err != nil {
		return err
	}

	start := time.Now()
	written, err := fillRegion(ctx, fd, block, l.writers, l.region)
	if err != nil {
		return fmt.Errorf("fill %s: %w", l.file, err)
	}
	for i := range block {
		block[i] = 'x'
	}
	l.block = block
	l.ready.Store(true)

	result := Result{Bytes: written, Duration: time.Since(start)}
	l.log.Info("Data disk burst file ready", "event", "runner.disk.load.init",
		"bytes", result.Bytes, "durationMs", result.Duration.Milliseconds(),
		"mibPerSec", math.Round(result.MiBPerSecond()*10)/10)
	return nil
}

// Trigger starts a burst and returns without waiting for it. It reports
// whether a burst started: a burst already in progress absorbs the trigger,
// and so does an Init that has not finished yet.
func (l *Load) Trigger() bool {
	if !l.ready.Load() {
		return false
	}
	l.mu.Lock()
	defer l.mu.Unlock()
	if l.active {
		return false
	}
	l.active = true
	l.done = make(chan struct{})
	go l.run(l.done)
	return true
}

// Wait blocks until the running burst, if any, has closed the file, then
// returns the most recent result.
func (l *Load) Wait() Result {
	l.mu.Lock()
	done := l.done
	l.mu.Unlock()
	if done != nil {
		<-done
	}
	l.mu.Lock()
	defer l.mu.Unlock()
	return l.last
}

func (l *Load) run(done chan struct{}) {
	result := l.burst()
	if result.Err != nil {
		l.log.Warn("Data disk load burst failed", "event", "runner.disk.load",
			"bytes", result.Bytes, "durationMs", result.Duration.Milliseconds(), "error", result.Err)
	} else {
		l.log.Info("Data disk load burst finished", "event", "runner.disk.load",
			"bytes", result.Bytes, "durationMs", result.Duration.Milliseconds(),
			"mibPerSec", math.Round(result.MiBPerSecond()*10)/10,
			"targetMiBPerSec", float64(l.target)/(1<<20), "blockSize", l.blockSize, "writers", l.writers)
	}
	l.mu.Lock()
	l.active = false
	l.last = result
	close(done)
	l.mu.Unlock()
}

// burst overwrites the prepared file until the deadline. Every write reaches
// the device before it returns and lands on initialized extents, so the
// completion is inline and a writer re-issues without pause.
func (l *Load) burst() Result {
	fd, err := l.openDirect(l.file, 0)
	if err != nil {
		return Result{Err: fmt.Errorf("open %s: %w", l.file, err)}
	}
	defer syscall.Close(fd)

	start := time.Now()
	written, err := writeBurst(fd, l.block, l.writers, l.region,
		newPacer(l.target, int64(l.writers)*int64(l.blockSize), start), start.Add(l.duration))
	result := Result{Bytes: written, Duration: time.Since(start)}
	if err != nil {
		result.Err = fmt.Errorf("write %s: %w", l.file, err)
	}
	return result
}

// newBlock returns a page-aligned, zeroed block. Direct IO requires the buffer
// address to be aligned to the device's logical sector size, which anonymous
// memory satisfies and heap allocation does not.
func newBlock(size int) ([]byte, error) {
	block, err := syscall.Mmap(-1, 0, size, syscall.PROT_READ|syscall.PROT_WRITE, syscall.MAP_ANON|syscall.MAP_PRIVATE)
	if err != nil {
		return nil, fmt.Errorf("allocate %d-byte write buffer: %w", size, err)
	}
	return block, nil
}

// fillRegion writes every block of the region once. It stops when ctx is
// cancelled, which leaves the file partially initialized and fails Init.
func fillRegion(ctx context.Context, fd int, block []byte, writers, region int) (int64, error) {
	var (
		wg       sync.WaitGroup
		mu       sync.Mutex
		total    int64
		firstErr error
	)
	for i := range writers {
		wg.Add(1)
		go func() {
			defer wg.Done()
			stride := int64(writers) * int64(len(block))
			var written int64
			var err error
			for offset := int64(i) * int64(len(block)); offset < int64(region); offset += stride {
				if ctx.Err() != nil {
					err = ctx.Err()
					break
				}
				n, writeErr := syscall.Pwrite(fd, block, offset)
				if writeErr != nil {
					err = writeErr
					break
				}
				if n != len(block) {
					err = io.ErrShortWrite
					break
				}
				written += int64(n)
			}
			mu.Lock()
			defer mu.Unlock()
			total += written
			if err != nil && firstErr == nil {
				firstErr = err
			}
		}()
	}
	wg.Wait()
	return total, firstErr
}

// pacer caps the writers' combined throughput at target bytes per second.
// A zero target paces nothing: the writers run as fast as the disk accepts.
type pacer struct {
	target int64
	// burst is the credit the writers start with: one block each, so the
	// first round goes out at once and fills the device queue immediately.
	burst int64
	start time.Time
	sent  atomic.Int64
}

func newPacer(target, burst int64, start time.Time) *pacer {
	return &pacer{target: target, burst: burst, start: start}
}

// reserve accounts for a block about to be written and returns how long to
// wait before writing it, so that sent stays within burst + target × elapsed.
// Accounting before the write staggers the writers' slots; charging after it
// would let every writer overrun the budget and sleep in lockstep, leaving
// the device idle between rounds.
func (p *pacer) reserve(n int64, now time.Time) time.Duration {
	if p.target <= 0 {
		return 0
	}
	sent := p.sent.Add(n)
	allowed := p.burst + int64(float64(p.target)*now.Sub(p.start).Seconds())
	if sent <= allowed {
		return 0
	}
	return time.Duration(float64(sent-allowed) / float64(p.target) * float64(time.Second))
}

// writeBurst keeps writers writes in flight until the deadline, cycling
// through the first region bytes of the file. Writer i owns the offsets
// congruent to i modulo the writer count, so writers never touch the same
// block, and region is a whole number of strides, so wrapping preserves that.
// Every block is reserved from the pacer before it is written. It returns the
// bytes written and the first write error.
func writeBurst(fd int, block []byte, writers, region int, pace *pacer, deadline time.Time) (int64, error) {
	var (
		wg       sync.WaitGroup
		mu       sync.Mutex
		total    int64
		firstErr error
	)
	for i := range writers {
		wg.Add(1)
		go func() {
			defer wg.Done()
			var (
				offset  = int64(i) * int64(len(block))
				stride  = int64(writers) * int64(len(block))
				written int64
				err     error
			)
			for {
				remaining := time.Until(deadline)
				if remaining <= 0 {
					break
				}
				if wait := pace.reserve(int64(len(block)), time.Now()); wait > 0 {
					// A slot past the deadline ends this writer's burst after
					// the deadline, so the measured duration stays exact.
					last := wait >= remaining
					if last {
						wait = remaining
					}
					time.Sleep(wait)
					if last {
						break
					}
				}
				n, writeErr := syscall.Pwrite(fd, block, offset)
				if writeErr != nil {
					err = writeErr
					break
				}
				if n != len(block) {
					err = io.ErrShortWrite
					break
				}
				written += int64(n)
				if offset += stride; offset >= int64(region) {
					offset -= int64(region)
				}
			}
			mu.Lock()
			defer mu.Unlock()
			total += written
			if err != nil && firstErr == nil {
				firstErr = err
			}
		}()
	}
	wg.Wait()
	return total, firstErr
}
