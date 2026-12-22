package diskload

import (
	"errors"
	"io"
	"log/slog"
	"os"
	"path/filepath"
	"syscall"
	"testing"
	"time"
)

func newTestLoad(dir string, duration time.Duration) *Load {
	return New(Config{
		Dir:       dir,
		Logger:    slog.New(slog.NewTextHandler(io.Discard, nil)),
		Duration:  duration,
		BlockSize: 64 << 10,
		Writers:   4,
		Region:    4 << 20,
	})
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

func TestTriggerRunsOneBurstAtATimeAndRemovesItsFile(t *testing.T) {
	dir := t.TempDir()
	load := newTestLoad(dir, 150*time.Millisecond)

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
	if entries, _ := os.ReadDir(dir); len(entries) != 0 {
		t.Fatalf("burst left %v behind in %s", entries, dir)
	}

	if !load.Trigger() {
		t.Fatal("a finished burst must release the slot for the next one")
	}
	if again := load.Wait(); again.Err != nil || again.Bytes == 0 {
		t.Fatalf("second burst = %+v", again)
	}
}

func TestBurstWritesXBytesIntoItsOwnDirectory(t *testing.T) {
	dir := t.TempDir()
	load := newTestLoad(dir, 500*time.Millisecond)
	if !load.Trigger() {
		t.Fatal("trigger must start a burst")
	}

	var path string
	for deadline := time.Now().Add(5 * time.Second); path == ""; {
		matches, _ := filepath.Glob(filepath.Join(dir, "diskload-*", "burst"))
		if len(matches) > 0 {
			path = matches[0]
			break
		}
		if time.Now().After(deadline) {
			t.Fatal("burst file never appeared under Dir")
		}
		time.Sleep(10 * time.Millisecond)
	}

	f, err := os.Open(path)
	if err != nil {
		t.Fatalf("open %s while the burst runs: %v", path, err)
	}
	head := make([]byte, 4096)
	if _, err := f.ReadAt(head, 0); err != nil {
		t.Fatalf("read %s: %v", path, err)
	}
	f.Close()
	for i, b := range head {
		if b != 'x' {
			t.Fatalf("byte %d = %q, want 'x'", i, b)
		}
	}

	if result := load.Wait(); result.Err != nil {
		t.Fatalf("burst = %+v", result)
	}
	if entries, _ := os.ReadDir(dir); len(entries) != 0 {
		t.Fatalf("burst left %v behind in %s", entries, dir)
	}
}

func TestFailedBurstClearsTheSlotAndItsDirectory(t *testing.T) {
	dir := t.TempDir()
	boom := errors.New("open failed")
	load := New(Config{
		Dir:      dir,
		Logger:   slog.New(slog.NewTextHandler(io.Discard, nil)),
		OpenFile: func(string) (int, error) { return -1, boom },
	})
	if !load.Trigger() {
		t.Fatal("trigger must start a burst")
	}

	result := load.Wait()
	if !errors.Is(result.Err, boom) {
		t.Fatalf("err = %v, want the open error", result.Err)
	}
	if entries, _ := os.ReadDir(dir); len(entries) != 0 {
		t.Fatalf("failed burst left %v behind in %s", entries, dir)
	}
	if !load.Trigger() {
		t.Fatal("a failed burst must release the slot")
	}
	load.Wait()
}

func TestWriteBurstKeepsWholeBlocksInFlight(t *testing.T) {
	path := filepath.Join(t.TempDir(), "burst")
	fd, err := openBurstFile(path)
	if err != nil {
		t.Fatalf("open %s: %v", path, err)
	}
	defer syscall.Close(fd)
	block, release, err := newBlock(4096)
	if err != nil {
		t.Fatal(err)
	}
	defer release()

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
	fd, err := openBurstFile(path)
	if err != nil {
		t.Fatalf("open %s: %v", path, err)
	}
	defer syscall.Close(fd)
	block, release, err := newBlock(4096)
	if err != nil {
		t.Fatal(err)
	}
	defer release()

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
