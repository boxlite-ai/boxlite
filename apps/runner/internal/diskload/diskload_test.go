package diskload

import (
	"context"
	"errors"
	"fmt"
	"io"
	"log/slog"
	"os"
	"path/filepath"
	"syscall"
	"testing"
	"time"
)

func newTestLoad(t *testing.T, target float64, duration time.Duration) *Load {
	t.Helper()
	load := New(Config{
		Dir:             t.TempDir(),
		Logger:          slog.New(slog.NewTextHandler(io.Discard, nil)),
		Duration:        duration,
		BlockSize:       64 << 10,
		Writers:         4,
		Files:           2,
		Region:          4 << 20,
		TargetMiBPerSec: target,
	})
	if err := load.Init(t.Context()); err != nil {
		t.Fatal(err)
	}
	return load
}

func readHead(t *testing.T, path string) []byte {
	t.Helper()
	f, err := os.Open(path)
	if err != nil {
		t.Fatal(err)
	}
	defer f.Close()
	head := make([]byte, 4096)
	if _, err := f.ReadAt(head, 0); err != nil {
		t.Fatalf("read %s: %v", path, err)
	}
	return head
}

func TestRegionSizeIsWholeStrides(t *testing.T) {
	for _, tc := range []struct{ configured, stride, want int }{
		{0, 16 << 20, DefaultRegion},
		{10, 4096, 4096},
		{10000, 4096, 8192},
		{1 << 20, 64 << 10, 1 << 20},
	} {
		if got := regionSize(tc.configured, tc.stride); got != tc.want {
			t.Fatalf("regionSize(%d, %d) = %d, want %d", tc.configured, tc.stride, got, tc.want)
		}
	}
}

func TestWritersSpreadEvenlyOverTheFiles(t *testing.T) {
	for _, tc := range []struct{ writers, files, wantFiles, wantPerFile int }{
		{24, 3, 3, 8},
		{4, 5, 4, 1},
		{0, 0, DefaultFiles, DefaultWriters / DefaultFiles},
	} {
		load := New(Config{Dir: t.TempDir(), Writers: tc.writers, Files: tc.files})
		if len(load.files) != tc.wantFiles || load.perFile != tc.wantPerFile {
			t.Fatalf("writers=%d files=%d: got %d files with %d writers each, want %d and %d",
				tc.writers, tc.files, len(load.files), load.perFile, tc.wantFiles, tc.wantPerFile)
		}
		for i, path := range load.files {
			if want := filepath.Join(load.files[0], "..", fmt.Sprintf("%s%d", FilePrefix, i)); path != filepath.Clean(want) {
				t.Fatalf("file %d = %s, want %s", i, path, want)
			}
		}
	}
}

func TestInitFillsEveryFileAndBurstsOnlyOverwriteThem(t *testing.T) {
	dir := t.TempDir()
	load := New(Config{
		Dir:       dir,
		Logger:    slog.New(slog.NewTextHandler(io.Discard, nil)),
		Duration:  150 * time.Millisecond,
		BlockSize: 64 << 10,
		Writers:   4,
		Files:     2,
		Region:    4 << 20,
	})
	if load.Trigger() {
		t.Fatal("a trigger before Init must start nothing")
	}
	if err := load.Init(t.Context()); err != nil {
		t.Fatal(err)
	}
	paths := []string{filepath.Join(dir, "burst-0"), filepath.Join(dir, "burst-1")}
	for _, path := range paths {
		info, err := os.Stat(path)
		if err != nil {
			t.Fatal(err)
		}
		if info.Size() != 4<<20 {
			t.Fatalf("%s size = %d, want the whole 4 MiB region initialized", path, info.Size())
		}
		for i, b := range readHead(t, path) {
			if b != 0 {
				t.Fatalf("%s byte %d = %q, want the zero fill", path, i, b)
			}
		}
	}

	if !load.Trigger() {
		t.Fatal("trigger after Init must start a burst")
	}
	result := load.Wait()
	if result.Err != nil || result.Bytes == 0 {
		t.Fatalf("burst = %+v", result)
	}
	for _, path := range paths {
		for i, b := range readHead(t, path) {
			if b != 'x' {
				t.Fatalf("%s byte %d = %q after the burst, want 'x'", path, i, b)
			}
		}
		if info, _ := os.Stat(path); info.Size() != 4<<20 {
			t.Fatalf("%s size = %d after the burst, want the burst to keep the region", path, info.Size())
		}
	}
}

func TestTriggerRunsOneBurstAtATime(t *testing.T) {
	load := newTestLoad(t, 0, 150*time.Millisecond)

	if !load.Trigger() {
		t.Fatal("the first trigger must start a burst")
	}
	if load.Trigger() {
		t.Fatal("a trigger during a running burst must start nothing")
	}

	result := load.Wait()
	if result.Err != nil || result.Bytes == 0 || result.Duration < 150*time.Millisecond {
		t.Fatalf("burst = %+v, want a clean burst lasting at least its duration", result)
	}
	if result.Bytes%(64<<10) != 0 {
		t.Fatalf("bytes = %d, want whole 64 KiB blocks", result.Bytes)
	}

	if !load.Trigger() {
		t.Fatal("a finished burst must release the slot for the next one")
	}
	if again := load.Wait(); again.Err != nil || again.Bytes == 0 {
		t.Fatalf("second burst = %+v", again)
	}
}

func TestFailedBurstReleasesTheSlotAndKeepsTheFiles(t *testing.T) {
	load := newTestLoad(t, 0, 0)
	boom := errors.New("open failed")
	load.openDirect = func(string, int) (int, error) { return -1, boom }
	if !load.Trigger() {
		t.Fatal("trigger must start a burst")
	}

	result := load.Wait()
	if !errors.Is(result.Err, boom) {
		t.Fatalf("err = %v, want the open error", result.Err)
	}
	for _, path := range load.files {
		if info, err := os.Stat(path); err != nil || info.Size() != int64(load.region) {
			t.Fatalf("%s after a failed burst: info=%v err=%v, want the initialized region intact", path, info, err)
		}
	}
	if !load.Trigger() {
		t.Fatal("a failed burst must release the slot")
	}
	load.Wait()
}

func TestPacerReservesSlotsWithinTheBudget(t *testing.T) {
	start := time.Unix(0, 0)
	if wait := newPacer(0, 0, start).reserve(1<<40, start); wait != 0 {
		t.Fatalf("unlimited pacer waited %v", wait)
	}

	// 100 bytes per second with a 50-byte starting credit.
	p := newPacer(100, 50, start)
	for _, tc := range []struct {
		n    int64
		at   time.Duration
		want time.Duration
	}{
		{50, 0, 0},                      // the starting credit covers the first round
		{10, 100 * time.Millisecond, 0}, // 60 reserved, 60 allowed
		{60, 500 * time.Millisecond, 200 * time.Millisecond}, // 120 reserved, 100 allowed
	} {
		if wait := p.reserve(tc.n, start.Add(tc.at)); wait != tc.want {
			t.Fatalf("reserve(%d at %v) = %v, want %v", tc.n, tc.at, wait, tc.want)
		}
	}
}

func TestPacedBurstStaysNearTheTarget(t *testing.T) {
	const (
		target = 4.0 // MiB/s, far below what any test host's disk sustains
		block  = 64 << 10
	)
	load := New(Config{
		Dir:             t.TempDir(),
		Logger:          slog.New(slog.NewTextHandler(io.Discard, nil)),
		Duration:        300 * time.Millisecond,
		BlockSize:       block,
		Writers:         4,
		Files:           1,
		Region:          4 << 20,
		TargetMiBPerSec: target,
	})
	if err := load.Init(t.Context()); err != nil {
		t.Fatal(err)
	}
	if !load.Trigger() {
		t.Fatal("trigger must start a burst")
	}

	result := load.Wait()
	if result.Err != nil {
		t.Fatalf("burst = %+v", result)
	}
	bytesPerSec := int64(target * (1 << 20))
	budget := int64(float64(bytesPerSec) * 0.3)
	// The writers start with one block of credit each, so the burst may
	// exceed the budget by that much.
	if max := budget + 4*int64(block); result.Bytes > max {
		t.Fatalf("bytes = %d, want at most %d (%v MiB/s target plus one block per writer)", result.Bytes, max, target)
	}
	if result.Bytes < budget/2 {
		t.Fatalf("bytes = %d, want at least %d: pacing must not stall the burst", result.Bytes, budget/2)
	}
}

func TestGapStatsKeepAverageAndMaximum(t *testing.T) {
	var g gapStats
	if g.Average() != 0 || g.Max() != 0 {
		t.Fatal("empty gap stats must report zero")
	}
	g.Record(-time.Second)
	g.Record(2 * time.Millisecond)
	g.Record(5 * time.Millisecond)
	wantAvg := time.Duration((int64(2*time.Millisecond) + int64(5*time.Millisecond)) / 3)
	if g.Average() != wantAvg || g.Max() != 5*time.Millisecond {
		t.Fatalf("gaps = avg %v max %v, want %v and 5ms", g.Average(), g.Max(), wantAvg)
	}
}

func TestWriteBurstsKeepWholeBlocksInFlight(t *testing.T) {
	path := filepath.Join(t.TempDir(), "burst-0")
	fd, err := openDirectFile(path, syscall.O_CREAT|syscall.O_EXCL)
	if err != nil {
		t.Fatalf("open %s: %v", path, err)
	}
	defer syscall.Close(fd)
	block, err := newBlock(4096)
	if err != nil {
		t.Fatal(err)
	}

	const writers = 3
	var gaps gapStats
	written, err := writeBursts([]int{fd}, block, writers, 64<<20, newPacer(0, 0, time.Now()), time.Now().Add(100*time.Millisecond), &gaps)
	if err != nil {
		t.Fatalf("writeBursts: %v (written=%d)", err, written)
	}
	if written <= 0 || written%int64(len(block)) != 0 {
		t.Fatalf("written = %d, want a positive multiple of the %d-byte block", written, len(block))
	}
	if gaps.count.Load() == 0 || gaps.Max() < 0 {
		t.Fatalf("gaps recorded %d times with max %v, want the re-issue gaps tracked", gaps.count.Load(), gaps.Max())
	}
	info, err := os.Stat(path)
	if err != nil {
		t.Fatal(err)
	}
	// Each writer stops on its own, so the file ends wherever the furthest
	// writer stopped: always on a block boundary.
	if size := info.Size(); size <= 0 || size%int64(len(block)) != 0 {
		t.Fatalf("file size = %d, want a positive multiple of the %d-byte block", size, len(block))
	}
}

func TestWriteBurstsWrapInsideTheRegion(t *testing.T) {
	path := filepath.Join(t.TempDir(), "burst-0")
	fd, err := openDirectFile(path, syscall.O_CREAT|syscall.O_EXCL)
	if err != nil {
		t.Fatalf("open %s: %v", path, err)
	}
	defer syscall.Close(fd)
	block, err := newBlock(4096)
	if err != nil {
		t.Fatal(err)
	}

	// Two writers of 4 KiB blocks cycle through two strides: a burst longer
	// than one pass must wrap instead of extending the file.
	const writers, region = 2, 2 * 2 * 4096
	var gaps gapStats
	written, err := writeBursts([]int{fd}, block, writers, region, newPacer(0, 0, time.Now()), time.Now().Add(150*time.Millisecond), &gaps)
	if err != nil {
		t.Fatalf("writeBursts: %v (written=%d)", err, written)
	}
	if written <= region {
		t.Fatalf("written = %d, want more than one pass over the %d-byte region", written, region)
	}
	info, err := os.Stat(path)
	if err != nil {
		t.Fatal(err)
	}
	if size := info.Size(); size <= 0 || size > region {
		t.Fatalf("file size = %d, want the writers to stay inside the %d-byte region", size, region)
	}
}

func TestFillRegionWritesEveryBlockOnceAndStopsWhenCancelled(t *testing.T) {
	path := filepath.Join(t.TempDir(), "burst-0")
	fd, err := openDirectFile(path, syscall.O_CREAT|syscall.O_EXCL)
	if err != nil {
		t.Fatalf("open %s: %v", path, err)
	}
	defer syscall.Close(fd)
	block, err := newBlock(4096)
	if err != nil {
		t.Fatal(err)
	}

	// Two writers of 4 KiB blocks cover 6 blocks: exactly the region.
	written, err := fillRegion(context.Background(), fd, block, 2, 6*4096)
	if err != nil || written != 6*4096 {
		t.Fatalf("fillRegion wrote %d, err=%v; want exactly 24576 bytes", written, err)
	}
	if info, _ := os.Stat(path); info.Size() != 6*4096 {
		t.Fatalf("file size = %d, want 24576", info.Size())
	}

	ctx, cancel := context.WithCancel(t.Context())
	cancel()
	if written, err := fillRegion(ctx, fd, block, 2, 6*4096); !errors.Is(err, context.Canceled) || written != 0 {
		t.Fatalf("cancelled fill wrote %d, err=%v; want nothing and context.Canceled", written, err)
	}
}
