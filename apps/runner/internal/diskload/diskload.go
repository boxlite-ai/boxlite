// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

// Package diskload writes a sustained burst of data to the data disk. A
// benchmark runner triggers one burst whenever a box create arrives, so the
// create competes with a disk whose write throughput is saturated.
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

// FilePrefix names the burst files Init keeps under Dir, numbered from 0.
const FilePrefix = "burst-"

const (
	// DefaultDuration bounds one burst. The writers stop once the deadline
	// passes; the files stay for the next burst.
	DefaultDuration = 20 * time.Second
	// DefaultFiles is the number of burst files written in parallel. More
	// files mean more bytes in flight on the device and a wider set of
	// blocks under write; after Init the ext4 burst path has no per-file
	// lock left.
	DefaultFiles = 3
	// DefaultBlockSize is the size of each write. It clears the 4 KiB floor
	// and the 256 KiB minimum with which Hyperdisk reaches its throughput
	// ceiling, sits on the atomic write boundary, and halves the per-write
	// work again compared to 1 MiB.
	DefaultBlockSize = 2 << 20
	// DefaultWriters is the total number of writes kept in flight across
	// the files. Twenty-four 2 MiB writes hold 48 MiB against the device:
	// with 16 MiB in flight the data disk still idled a fifth of the time
	// while writers were between writes at its ~30 ms latency, and a deeper
	// queue rides out those gaps.
	DefaultWriters = 24
	// DefaultRegion is the size of each burst file the writers cycle
	// through. Init writes every file once so that bursts only overwrite
	// initialized blocks: fallocate hands out unwritten extents, and ext4
	// converts each written range under the inode's exclusive i_data_sem at
	// IO completion, which serializes the writers and leaves the device idle.
	DefaultRegion = 64 << 20
)

type Config struct {
	// Dir holds the burst files. Pass a directory under the runtime's tmp
	// directory: the runtime empties it at startup, so Init recreates the
	// files after every runner start.
	Dir string
	// Logger defaults to slog.Default().
	Logger *slog.Logger
	// TargetMiBPerSec caps the burst at this write throughput; below it the
	// disk's own ceiling applies. Zero or negative writes as fast as the disk
	// accepts.
	TargetMiBPerSec float64
	// Duration, BlockSize, Writers, Files and Region override the defaults;
	// zero selects them. Writers are spread evenly over the files and Region
	// is the size of each file.
	Duration  time.Duration
	BlockSize int
	Writers   int
	Files     int
	Region    int
	// OpenDirect replaces the platform open in tests; extra carries the
	// creation flags.
	OpenDirect func(path string, extra int) (int, error)
}

// Result reports one finished burst.
type Result struct {
	Bytes    int64
	Duration time.Duration
	// ReissueAvg and ReissueMax are the average and longest time a writer
	// spent between two writes, not counting pacer waits: the signal that
	// separates a slow re-issue from a device that completes in bursts.
	ReissueAvg time.Duration
	ReissueMax time.Duration
	Err        error
}

// MiBPerSecond is the write throughput of the burst.
func (r Result) MiBPerSecond() float64 {
	if r.Duration <= 0 {
		return 0
	}
	return float64(r.Bytes) / (1 << 20) / r.Duration.Seconds()
}

// Load runs at most one burst at a time over the files Init prepares.
type Load struct {
	files     []string
	duration  time.Duration
	blockSize int
	writers   int
	perFile   int
	region    int
	// target is the paced throughput in bytes per second; zero paces nothing.
	target     int64
	openDirect func(path string, extra int) (int, error)
	log        *slog.Logger
	// block is the write buffer every writer shares. Init fills the files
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
	files := cfg.Files
	if files <= 0 {
		files = DefaultFiles
	}
	// Every file gets the same number of writers; a file without one would
	// never be written, so the file count yields to the writer count.
	perFile := writers / files
	if perFile < 1 {
		perFile = 1
		files = writers
	}
	paths := make([]string, files)
	for i := range paths {
		paths[i] = filepath.Join(cfg.Dir, fmt.Sprintf("%s%d", FilePrefix, i))
	}
	openDirect := cfg.OpenDirect
	if openDirect == nil {
		openDirect = openDirectFile
	}
	return &Load{
		files:      paths,
		duration:   duration,
		blockSize:  blockSize,
		writers:    writers,
		perFile:    perFile,
		region:     regionSize(cfg.Region, perFile*blockSize),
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

// Init prepares the burst files: each is preallocated and written once, in
// parallel, so that bursts only ever overwrite initialized extents and
// complete inline. Run it in its own goroutine at startup; it does its work
// on the data disk and a Trigger before it finishes starts nothing.
func (l *Load) Init(ctx context.Context) error {
	if err := os.MkdirAll(filepath.Dir(l.files[0]), 0o755); err != nil {
		return fmt.Errorf("create %s: %w", filepath.Dir(l.files[0]), err)
	}
	block, err := newBlock(l.blockSize)
	if err != nil {
		return err
	}

	start := time.Now()
	var (
		wg       sync.WaitGroup
		mu       sync.Mutex
		total    int64
		firstErr error
	)
	for _, path := range l.files {
		wg.Add(1)
		go func() {
			defer wg.Done()
			written, err := l.prepareFile(ctx, path, block)
			mu.Lock()
			defer mu.Unlock()
			total += written
			if err != nil && firstErr == nil {
				firstErr = err
			}
		}()
	}
	wg.Wait()
	if firstErr != nil {
		return firstErr
	}
	for i := range block {
		block[i] = 'x'
	}
	l.block = block
	l.ready.Store(true)

	result := Result{Bytes: total, Duration: time.Since(start)}
	l.log.Info("Data disk burst files ready", "event", "runner.disk.load.init",
		"files", len(l.files), "bytes", result.Bytes, "durationMs", result.Duration.Milliseconds(),
		"mibPerSec", math.Round(result.MiBPerSecond()*10)/10)
	return nil
}

// prepareFile replaces a stale file, preallocates the region and writes every
// block of it once. The runtime empties its tmp directory before the runner
// starts, so a leftover is not expected.
func (l *Load) prepareFile(ctx context.Context, path string, block []byte) (int64, error) {
	if err := os.Remove(path); err != nil && !errors.Is(err, os.ErrNotExist) {
		return 0, fmt.Errorf("remove stale %s: %w", path, err)
	}
	fd, err := l.openDirect(path, syscall.O_CREAT|syscall.O_EXCL)
	if err != nil {
		return 0, fmt.Errorf("create %s: %w", path, err)
	}
	defer syscall.Close(fd)
	if err := preallocate(fd, int64(l.region)); err != nil {
		return 0, fmt.Errorf("preallocate %s: %w", path, err)
	}
	written, err := fillRegion(ctx, fd, block, l.perFile, l.region)
	if err != nil {
		return written, fmt.Errorf("fill %s: %w", path, err)
	}
	return written, nil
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

// Wait blocks until the running burst, if any, has closed the files, then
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
			"targetMiBPerSec", float64(l.target)/(1<<20),
			"reissueAvgMs", millis(result.ReissueAvg), "reissueMaxMs", millis(result.ReissueMax),
			"files", len(l.files), "blockSize", l.blockSize, "writers", l.writers)
	}
	l.mu.Lock()
	l.active = false
	l.last = result
	close(done)
	l.mu.Unlock()
}

// burst overwrites the prepared files until the deadline. Every write
// reaches the device before it returns and lands on initialized extents, so
// the completion is inline and a writer re-issues without pause.
func (l *Load) burst() Result {
	fds := make([]int, 0, len(l.files))
	for _, path := range l.files {
		fd, err := l.openDirect(path, 0)
		if err != nil {
			for _, open := range fds {
				syscall.Close(open)
			}
			return Result{Err: fmt.Errorf("open %s: %w", path, err)}
		}
		fds = append(fds, fd)
	}
	defer func() {
		for _, fd := range fds {
			syscall.Close(fd)
		}
	}()

	start := time.Now()
	var gaps gapStats
	written, err := writeBursts(fds, l.block, l.perFile, l.region,
		newPacer(l.target, int64(l.writers)*int64(l.blockSize), start), start.Add(l.duration), &gaps)
	result := Result{Bytes: written, Duration: time.Since(start), ReissueAvg: gaps.Average(), ReissueMax: gaps.Max()}
	if err != nil {
		result.Err = fmt.Errorf("write burst files: %w", err)
	}
	return result
}

func millis(d time.Duration) float64 {
	return math.Round(float64(d)/float64(time.Millisecond)*10) / 10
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

// gapStats accumulates how long writers spend between two writes.
type gapStats struct {
	sum   atomic.Int64
	count atomic.Int64
	max   atomic.Int64
}

func (g *gapStats) Record(d time.Duration) {
	if d < 0 {
		d = 0
	}
	g.sum.Add(int64(d))
	g.count.Add(1)
	for old := g.max.Load(); int64(d) > old && !g.max.CompareAndSwap(old, int64(d)); old = g.max.Load() {
	}
}

func (g *gapStats) Average() time.Duration {
	if n := g.count.Load(); n > 0 {
		return time.Duration(g.sum.Load() / n)
	}
	return 0
}

func (g *gapStats) Max() time.Duration {
	return time.Duration(g.max.Load())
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

// writeBursts keeps perFile writes in flight on every file until the
// deadline, cycling through the first region bytes of each file. Writer i of
// a file owns the offsets congruent to i modulo perFile, so no two writers
// touch the same block, and region is a whole number of strides, so wrapping
// preserves that. Every block is reserved from the shared pacer before it is
// written, and gaps records the time between two writes. It returns the bytes
// written and the first write error.
func writeBursts(fds []int, block []byte, perFile, region int, pace *pacer, deadline time.Time, gaps *gapStats) (int64, error) {
	var (
		wg       sync.WaitGroup
		mu       sync.Mutex
		total    int64
		firstErr error
	)
	for _, fd := range fds {
		for i := range perFile {
			wg.Add(1)
			go func() {
				defer wg.Done()
				var (
					offset   = int64(i) * int64(len(block))
					stride   = int64(perFile) * int64(len(block))
					written  int64
					err      error
					returned time.Time
				)
				for {
					remaining := time.Until(deadline)
					if remaining <= 0 {
						break
					}
					var slept time.Duration
					if wait := pace.reserve(int64(len(block)), time.Now()); wait > 0 {
						// A slot past the deadline ends this writer's burst
						// after the deadline, so the measured duration stays
						// exact.
						last := wait >= remaining
						if last {
							wait = remaining
						}
						time.Sleep(wait)
						slept = wait
						if last {
							break
						}
					}
					if !returned.IsZero() {
						gaps.Record(time.Since(returned) - slept)
					}
					n, writeErr := syscall.Pwrite(fd, block, offset)
					returned = time.Now()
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
	}
	wg.Wait()
	return total, firstErr
}
