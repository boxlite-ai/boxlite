// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

// Package diskload writes a short burst of data to the data disk. A benchmark
// runner triggers one burst whenever a box create arrives, so the create
// competes with a disk whose write throughput is saturated.
package diskload

import (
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

const (
	// DefaultDuration bounds one burst. The goroutine exits and removes its
	// file once the deadline passes.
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
	// DefaultRegion is the file size the writers cycle through. fallocate
	// hands out unwritten extents, and ext4 converts each written range
	// under the inode's exclusive i_data_sem at IO completion, which
	// serializes the writers and leaves the device idle between rounds.
	// Cycling through a small region keeps that first pass short: the rest
	// of the burst overwrites initialized blocks and completes inline.
	DefaultRegion = 64 << 20
)

type Config struct {
	// Dir is the directory on the data disk that holds burst directories.
	// Pass the runtime's tmp directory: the runtime empties it at startup, so
	// a burst cut off by a crash leaves nothing behind.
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
	// OpenFile replaces the platform open in tests.
	OpenFile func(path string) (int, error)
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

// Load runs at most one burst at a time.
type Load struct {
	dir       string
	duration  time.Duration
	blockSize int
	writers   int
	region    int
	// target is the paced throughput in bytes per second; zero paces nothing.
	target   int64
	openFile func(path string) (int, error)
	log      *slog.Logger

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
	openFile := cfg.OpenFile
	if openFile == nil {
		openFile = openBurstFile
	}
	return &Load{
		dir:       cfg.Dir,
		duration:  duration,
		blockSize: blockSize,
		writers:   writers,
		region:    regionSize(cfg.Region, blockSize*writers),
		target:    int64(cfg.TargetMiBPerSec * (1 << 20)),
		openFile:  openFile,
		log:       logger.With(slog.String("component", "diskload")),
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

// Trigger starts a burst and returns without waiting for it. It reports
// whether a burst started; a burst already in progress absorbs the trigger.
func (l *Load) Trigger() bool {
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

// Wait blocks until the running burst, if any, has removed its files, then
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

// burst writes to a temporary file under Dir until the deadline, then removes
// the file and its directory. Every write reaches the device before it
// returns: a buffered one-second burst would sit in the page cache and leave
// the disk idle.
func (l *Load) burst() Result {
	if err := os.MkdirAll(l.dir, 0o755); err != nil {
		return Result{Err: fmt.Errorf("create %s: %w", l.dir, err)}
	}
	dir, err := os.MkdirTemp(l.dir, "diskload-")
	if err != nil {
		return Result{Err: fmt.Errorf("create burst directory in %s: %w", l.dir, err)}
	}
	defer os.RemoveAll(dir)

	path := filepath.Join(dir, "burst")
	fd, err := l.openFile(path)
	if err != nil {
		return Result{Err: fmt.Errorf("open %s: %w", path, err)}
	}
	defer syscall.Close(fd)
	// Best effort: without the region every write extends the file, which
	// ext4 serializes on the exclusive inode lock, leaving the writers one
	// deep. A disk too full for the region still gets that slower burst.
	_ = preallocate(fd, int64(l.region))

	block, release, err := newBlock(l.blockSize)
	if err != nil {
		return Result{Err: fmt.Errorf("write %s: %w", path, err)}
	}
	defer release()

	start := time.Now()
	written, err := writeBurst(fd, block, l.writers, l.region,
		newPacer(l.target, int64(l.writers)*int64(l.blockSize), start), start.Add(l.duration))
	result := Result{Bytes: written, Duration: time.Since(start)}
	if err != nil {
		result.Err = fmt.Errorf("write %s: %w", path, err)
	}
	return result
}

// newBlock returns a page-aligned block filled with 'x'. Direct IO requires
// the buffer address to be aligned to the device's logical sector size, which
// anonymous memory satisfies and heap allocation does not.
func newBlock(size int) ([]byte, func(), error) {
	block, err := syscall.Mmap(-1, 0, size, syscall.PROT_READ|syscall.PROT_WRITE, syscall.MAP_ANON|syscall.MAP_PRIVATE)
	if err != nil {
		return nil, nil, fmt.Errorf("allocate %d-byte write buffer: %w", size, err)
	}
	for i := range block {
		block[i] = 'x'
	}
	return block, func() { syscall.Munmap(block) }, nil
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
