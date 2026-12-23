package diskload

import (
	"context"
	"errors"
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

func TestInitFillsTheFileAndBurstsOnlyOverwriteIt(t *testing.T) {
	dir := t.TempDir()
	load := New(Config{
		Dir:       dir,
		Logger:    slog.New(slog.NewTextHandler(io.Discard, nil)),
		BlockSize: 64 << 10,
		Writers:   4,
		Region:    4 << 20,
	})
	if load.Trigger() {
		t.Fatal("a trigger before Init must start nothing")
	}
	if err := load.Init(t.Context()); err != nil {
		t.Fatal(err)
	}
	path := filepath.Join(dir, FileName)
	info, err := os.Stat(path)
	if err != nil {
		t.Fatal(err)
	}
	if info.Size() != 4<<20 {
		t.Fatalf("file size = %d, want the whole 4 MiB region initialized", info.Size())
	}
	for i, b := range readHead(t, path) {
		if b != 0 {
			t.Fatalf("initialized byte %d = %q, want the zero fill", i, b)
		}
	}

	if !load.Trigger() {
		t.Fatal("trigger after Init must start a burst")
	}
	result := load.Wait()
	if result.Err != nil || result.Bytes == 0 {
		t.Fatalf("burst = %+v", result)
	}
	for i, b := range readHead(t, path) {
		if b != 'x' {
			t.Fatalf("byte %d = %q after the burst, want 'x'", i, b)
		}
	}
	if info, _ = os.Stat(path); info.Size() != 4<<20 {
		t.Fatalf("file size = %d after the burst, want the burst to keep the region", info.Size())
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

func TestFailedBurstReleasesTheSlotAndKeepsTheFile(t *testing.T) {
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
	if info, err := os.Stat(load.file); err != nil || info.Size() != int64(load.region) {
		t.Fatalf("file after a failed burst: info=%v err=%v, want the initialized region intact", info, err)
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

func TestWriteBurstKeepsWholeBlocksInFlight(t *testing.T) {
	path := filepath.Join(t.TempDir(), "burst")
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
	written, err := writeBurst(fd, block, writers, 64<<20, newPacer(0, 0, time.Now()), time.Now().Add(100*time.Millisecond))
	if err != nil {
		t.Fatalf("writeBurst: %v (written=%d)", err, written)
	}
	if written <= 0 || written%int64(len(block)) != 0 {
		t.Fatalf("written = %d, want a positive multiple of the %d-byte block", written, len(block))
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

func TestWriteBurstWrapsInsideTheRegion(t *testing.T) {
	path := filepath.Join(t.TempDir(), "burst")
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
	written, err := writeBurst(fd, block, writers, region, newPacer(0, 0, time.Now()), time.Now().Add(150*time.Millisecond))
	if err != nil {
		t.Fatalf("writeBurst: %v (written=%d)", err, written)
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
	path := filepath.Join(t.TempDir(), "burst")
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
