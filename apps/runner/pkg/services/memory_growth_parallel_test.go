// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0-only

package services

import (
	"context"
	"fmt"
	"io"
	"math/rand"
	"net"
	"sync"
	"testing"
	"time"

	sdkboxlite "github.com/boxlite-ai/boxlite/sdks/go"
	blclient "github.com/boxlite-ai/runner/pkg/boxlite"
)

type parallelResizeStart struct {
	boxID     string
	operation string
}

type parallelResizeRuntime struct {
	mu        sync.Mutex
	active    int
	maxActive int
	completed int
	started   map[string]string
	startCh   chan parallelResizeStart
	doneCh    chan string
	releaseCh chan struct{}
}

func newParallelResizeRuntime(boxCount int) *parallelResizeRuntime {
	return &parallelResizeRuntime{
		started:   make(map[string]string, boxCount),
		startCh:   make(chan parallelResizeStart, boxCount),
		doneCh:    make(chan string, boxCount),
		releaseCh: make(chan struct{}),
	}
}

func (r *parallelResizeRuntime) run(ctx context.Context, boxID, operation string) error {
	r.mu.Lock()
	r.active++
	if r.active > r.maxActive {
		r.maxActive = r.active
	}
	r.started[boxID] = operation
	r.mu.Unlock()

	select {
	case r.startCh <- parallelResizeStart{boxID: boxID, operation: operation}:
	case <-ctx.Done():
		r.finish(boxID)
		return ctx.Err()
	}

	select {
	case <-r.releaseCh:
	case <-ctx.Done():
		r.finish(boxID)
		return ctx.Err()
	}
	r.finish(boxID)
	return nil
}

func (r *parallelResizeRuntime) finish(boxID string) {
	r.mu.Lock()
	r.active--
	r.completed++
	r.mu.Unlock()
	r.doneCh <- boxID
}

func (r *parallelResizeRuntime) ListInfo(context.Context) ([]sdkboxlite.BoxInfo, error) {
	return nil, nil
}

func (r *parallelResizeRuntime) GrowMemoryTo(ctx context.Context, boxID string, targetMiB, _ int) (blclient.MemoryGrowthResult, error) {
	if err := r.run(ctx, boxID, "expand"); err != nil {
		return blclient.MemoryGrowthResult{}, err
	}
	return blclient.MemoryGrowthResult{BeforeMiB: 4096, MemoryMiB: targetMiB}, nil
}

func (r *parallelResizeRuntime) ShrinkMemoryTo(ctx context.Context, boxID string, targetMiB int) (sdkboxlite.BoxInfo, error) {
	if err := r.run(ctx, boxID, "shrink"); err != nil {
		return sdkboxlite.BoxInfo{}, err
	}
	return sdkboxlite.BoxInfo{MemoryMiB: targetMiB}, nil
}

func (r *parallelResizeRuntime) RunningBoxMetrics(context.Context, string) (*sdkboxlite.BoxInfo, *sdkboxlite.BoxMetrics, error) {
	return &sdkboxlite.BoxInfo{MemoryMiB: 4096}, &sdkboxlite.BoxMetrics{}, nil
}

type discardResizeConn struct{}

func (discardResizeConn) Read([]byte) (int, error)         { return 0, io.EOF }
func (discardResizeConn) Write(p []byte) (int, error)      { return len(p), nil }
func (discardResizeConn) Close() error                     { return nil }
func (discardResizeConn) LocalAddr() net.Addr              { return resizeTestAddr("local") }
func (discardResizeConn) RemoteAddr() net.Addr             { return resizeTestAddr("remote") }
func (discardResizeConn) SetDeadline(time.Time) error      { return nil }
func (discardResizeConn) SetReadDeadline(time.Time) error  { return nil }
func (discardResizeConn) SetWriteDeadline(time.Time) error { return nil }

type resizeTestAddr string

func (a resizeTestAddr) Network() string { return "memory-growth-test" }
func (a resizeTestAddr) String() string  { return string(a) }

func TestMemoryGrowthProcessesManyBoxesInParallel(t *testing.T) {
	const boxCount = 24

	runtime := newParallelResizeRuntime(boxCount)
	server := NewMemoryGrowthServer(MemoryGrowthServerConfig{Boxlite: runtime})
	ctx, cancel := context.WithCancel(context.Background())
	var releaseOnce sync.Once
	release := func() { releaseOnce.Do(func() { close(runtime.releaseCh) }) }
	t.Cleanup(func() {
		release()
		cancel()
		server.workers.Wait()
	})

	random := rand.New(rand.NewSource(20261231))
	for i := 0; i < boxCount; i++ {
		boxID := fmt.Sprintf("box-%02d", i)
		session := &guestSession{
			boxID:     boxID,
			slotID:    uint64(i + 1),
			conn:      discardResizeConn{},
			memoryMiB: 4096,
		}
		operation := "expand"
		request := guestMessage{
			Type:            operation,
			RequestID:       1,
			TargetMemoryMiB: 8192,
			BaseMemoryMiB:   4096,
		}
		if random.Intn(2) == 0 {
			operation = "shrink"
			request.Type = operation
			request.TargetMemoryMiB = 2048
		}
		if err := server.acceptResize(ctx, session, request); err != nil {
			t.Fatalf("queue %s resize for %s: %v", operation, boxID, err)
		}
	}

	startedBoxes := make(map[string]string, boxCount)
	deadline := time.NewTimer(2 * time.Second)
	defer deadline.Stop()
	for len(startedBoxes) < boxCount {
		select {
		case started := <-runtime.startCh:
			startedBoxes[started.boxID] = started.operation
		case <-deadline.C:
			t.Fatalf("only %d of %d Box operations started", len(startedBoxes), boxCount)
		}
	}

	runtime.mu.Lock()
	maxActive := runtime.maxActive
	active := runtime.active
	runtime.mu.Unlock()
	if maxActive != boxCount || active != boxCount {
		t.Fatalf("Runner active operations = %d, max = %d, want %d for distinct Boxes", active, maxActive, boxCount)
	}

	release()
	for i := 0; i < boxCount; i++ {
		select {
		case <-runtime.doneCh:
		case <-time.After(2 * time.Second):
			t.Fatalf("only %d of %d Box operations completed", i, boxCount)
		}
	}

	runtime.mu.Lock()
	completed := runtime.completed
	active = runtime.active
	expandCount := 0
	shrinkCount := 0
	for _, operation := range runtime.started {
		switch operation {
		case "expand":
			expandCount++
		case "shrink":
			shrinkCount++
		}
	}
	runtime.mu.Unlock()
	if completed != boxCount || active != 0 {
		t.Fatalf("completed=%d active=%d, want completed=%d active=0", completed, active, boxCount)
	}
	if expandCount == 0 || shrinkCount == 0 {
		t.Fatalf("random workload did not include both operations, expand=%d shrink=%d", expandCount, shrinkCount)
	}
}

func TestMemoryGrowthSerializesRequestsWithinOneBox(t *testing.T) {
	runtime := newParallelResizeRuntime(2)
	server := NewMemoryGrowthServer(MemoryGrowthServerConfig{Boxlite: runtime})
	session := &guestSession{boxID: "box-1", conn: discardResizeConn{}}
	ctx := context.Background()
	for _, request := range []guestMessage{
		{Type: "expand", RequestID: 1, DeltaMiB: 1280},
		{Type: "expand", RequestID: 2, DeltaMiB: 1280},
	} {
		if err := server.acceptResize(ctx, session, request); err != nil {
			t.Fatalf("queue request %d: %v", request.RequestID, err)
		}
	}

	select {
	case started := <-runtime.startCh:
		if started.boxID != "box-1" {
			t.Fatalf("first resize started for %q", started.boxID)
		}
	case <-time.After(time.Second):
		t.Fatal("first resize did not start")
	}
	runtime.mu.Lock()
	if runtime.maxActive != 1 {
		runtime.mu.Unlock()
		t.Fatalf("same-Box active resizes = %d, want 1", runtime.maxActive)
	}
	runtime.mu.Unlock()
	select {
	case started := <-runtime.startCh:
		t.Fatalf("second resize started before the first completed: %#v", started)
	case <-time.After(50 * time.Millisecond):
	}

	close(runtime.releaseCh)
	for completed := 0; completed < 2; completed++ {
		select {
		case <-runtime.doneCh:
		case <-time.After(time.Second):
			t.Fatalf("resize %d did not complete", completed+1)
		}
	}
	server.workers.Wait()
	runtime.mu.Lock()
	defer runtime.mu.Unlock()
	if runtime.maxActive != 1 || runtime.completed != 2 {
		t.Fatalf("same-Box execution maxActive=%d completed=%d", runtime.maxActive, runtime.completed)
	}
}
