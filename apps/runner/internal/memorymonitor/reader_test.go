package memorymonitor

import (
	"context"
	"errors"
	"math"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"syscall"
	"testing"
	"time"
)

func TestMemoryIncidentReadsWholeBoxCgroup(t *testing.T) {
	root := t.TempDir()
	proc, groups := filepath.Join(root, "proc"), filepath.Join(root, "groups")
	write := func(path, body string) {
		t.Helper()
		if err := os.MkdirAll(filepath.Dir(path), 0755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(path, []byte(body), 0644); err != nil {
			t.Fatal(err)
		}
	}
	if _, err := readCgroupMemory(proc, groups, Box{}); err == nil {
		t.Fatal("accepted missing cgroup PID")
	}
	if _, err := readCgroupMemory(proc, groups, Box{PID: 123}); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("missing membership: %v", err)
	}
	write(filepath.Join(proc, "123/cgroup"), "1:memory:/parent\n0::/boxlite/runtime-a\n")
	write(filepath.Join(groups, "boxlite/runtime-a/memory.current"), "4294967296\n")
	// A launcher-only value must not replace the cgroup including VM children.
	write(filepath.Join(proc, "123/status"), "VmRSS:\t1 kB\n")
	m := testMonitor([]Box{{ID: "business-a", RuntimeID: "runtime-a", PID: 123, Image: "image:a"}})
	m.read = newMemoryReader(proc, groups)
	if runtime.GOOS != "linux" {
		// The cgroup parser works on fixtures even when the host dispatches to RSS.
		m.read = func(_ context.Context, box Box) (uint64, error) {
			return readCgroupMemory(proc, groups, box)
		}
	}
	m.Observe(context.Background(), time.Now(), 90)
	event := <-m.reports
	if !event.SamplingComplete || len(event.Boxes) != 1 || event.Boxes[0].MemoryBytes != 4294967296 || event.Boxes[0].BoxID != "business-a" {
		t.Fatalf("wrong attribution: %+v", event)
	}
	for _, membership := range []string{"0::/", "0::/boxlite/other", "0::/boxlite/../runtime-a", "0::boxlite/runtime-a", "1:memory:/boxlite/runtime-a"} {
		write(filepath.Join(proc, "123/cgroup"), membership)
		if _, err := readCgroupMemory(proc, groups, Box{RuntimeID: "runtime-a", PID: 123}); err == nil {
			t.Fatalf("accepted membership %q", membership)
		}
	}
	write(filepath.Join(proc, "123/cgroup"), "0::/boxlite/runtime-a\n")
	for _, body := range []string{"", "-1", "1.2", "9223372036854775808", "10 extra"} {
		write(filepath.Join(groups, "boxlite/runtime-a/memory.current"), body)
		if _, err := readCgroupMemory(proc, groups, Box{RuntimeID: "runtime-a", PID: 123}); err == nil {
			t.Fatalf("accepted counter %q", body)
		}
	}
	if err := os.Remove(filepath.Join(groups, "boxlite/runtime-a/memory.current")); err != nil {
		t.Fatal(err)
	}
	m.Observe(context.Background(), time.Now(), 90)
	event = <-m.reports
	if event.SamplingComplete || len(event.Boxes) != 0 {
		t.Fatalf("missing cgroup was attributed: %+v", event)
	}
}

func TestMemoryReaderRejectsCanceledAndMissingProcesses(t *testing.T) {
	ctx, cancel := context.WithCancel(t.Context())
	cancel()
	if _, err := readMemory(ctx, Box{}); !errors.Is(err, context.Canceled) {
		t.Fatalf("cancellation must precede PID lookup: %v", err)
	}
	if _, err := readMemory(t.Context(), Box{PID: 0}); err == nil {
		t.Fatal("accepted missing PID")
	}
	if _, err := readProcessMemory(t.Context(), math.MaxInt32, time.Now()); err == nil {
		t.Fatal("accepted nonexistent process")
	}
	if runtime.GOOS != "linux" {
		if rss, err := readMemory(t.Context(), Box{PID: os.Getpid(), StartedAt: time.Now()}); err != nil || rss == 0 {
			t.Fatalf("process fallback: RSS=%d err=%v", rss, err)
		}
	}
}

func TestMemoryReaderRejectsMigrationDuringRead(t *testing.T) {
	root := t.TempDir()
	member := filepath.Join(root, "123/cgroup")
	counter := filepath.Join(root, "boxlite/runtime-a/memory.current")
	for _, path := range []string{member, counter} {
		if err := os.MkdirAll(filepath.Dir(path), 0700); err != nil {
			t.Fatal(err)
		}
	}
	if err := os.WriteFile(member, []byte("0::/boxlite/runtime-a\n"), 0600); err != nil {
		t.Fatal(err)
	}
	if err := syscall.Mkfifo(counter, 0600); err != nil {
		t.Fatal(err)
	}
	// The writer opens only after the reader has checked the first membership.
	// Hold EOF until the process has moved to a different cgroup.
	result := make(chan error, 1)
	go func() {
		_, err := readCgroupMemory(root, root, Box{PID: 123, RuntimeID: "runtime-a"})
		result <- err
	}()
	w, err := os.OpenFile(counter, os.O_WRONLY, 0)
	if err != nil {
		t.Fatal(err)
	}
	defer w.Close()
	if err := os.WriteFile(member, []byte("0::/boxlite/runtime-b\n"), 0600); err != nil {
		t.Fatal(err)
	}
	if _, err := w.WriteString("42\n"); err != nil {
		t.Fatal(err)
	}
	if err := w.Close(); err != nil {
		t.Fatal(err)
	}
	if err := <-result; err == nil || !strings.Contains(err.Error(), "membership changed") {
		t.Fatalf("expected changed membership, got %v", err)
	}
}
