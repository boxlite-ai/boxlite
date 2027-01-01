// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0-only

package services

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"log/slog"
	"net"
	"strings"
	"syscall"
	"testing"
	"time"

	sdkboxlite "github.com/boxlite-ai/boxlite/sdks/go"
	blclient "github.com/boxlite-ai/runner/pkg/boxlite"
)

type memoryGrowthRuntimeStub struct {
	target       int
	lastBoxID    string
	before       int
	calls        int
	info         sdkboxlite.BoxInfo
	err          error
	failures     []error
	used         int64
	totalMiB     int
	retryHostMiB int
	onAttempt    func()
	onMetrics    func(string)
}

func (s *memoryGrowthRuntimeStub) ListInfo(context.Context) ([]sdkboxlite.BoxInfo, error) {
	return []sdkboxlite.BoxInfo{s.info}, nil
}

func (s *memoryGrowthRuntimeStub) ShrinkMemoryTo(_ context.Context, _ string, targetMiB int) (sdkboxlite.BoxInfo, error) {
	s.calls++
	if s.onAttempt != nil {
		s.onAttempt()
	}
	s.target = targetMiB
	if s.calls <= len(s.failures) {
		return s.info, s.failures[s.calls-1]
	}
	return s.info, s.err
}

func (s *memoryGrowthRuntimeStub) GrowMemoryTo(_ context.Context, boxID string, targetMiB, retryHostMiB int) (blclient.MemoryGrowthResult, error) {
	s.lastBoxID = boxID
	if retryHostMiB != 0 {
		targetMiB = retryHostMiB
	}
	s.calls++
	if s.onAttempt != nil {
		s.onAttempt()
	}
	s.target = targetMiB
	result := blclient.MemoryGrowthResult{BeforeMiB: s.before, MemoryMiB: s.info.MemoryMiB}
	if s.calls <= len(s.failures) {
		result.RetryHostMiB = s.retryHostMiB
		return result, s.failures[s.calls-1]
	}
	return result, s.err
}

func (s *memoryGrowthRuntimeStub) RunningBoxMetrics(_ context.Context, id string) (*sdkboxlite.BoxInfo, *sdkboxlite.BoxMetrics, error) {
	if s.onMetrics != nil {
		s.onMetrics(id)
	}
	used := s.used
	if used == 0 {
		used = 512 * 1024 * 1024
	}
	total := s.totalMiB
	if total == 0 {
		total = 1024
	}
	return &sdkboxlite.BoxInfo{MemoryMiB: total}, &sdkboxlite.BoxMetrics{MemoryBytes: used}, nil
}

func TestMemoryGrowthRequestHasNoSingleResizeCap(t *testing.T) {
	var audited string
	runtime := &memoryGrowthRuntimeStub{info: sdkboxlite.BoxInfo{CPUs: 2, MemoryMiB: 3072}, onMetrics: func(id string) { audited = id }}
	server := NewMemoryGrowthServer(MemoryGrowthServerConfig{Boxlite: runtime})
	job := resizeJob{
		ctx:     context.Background(),
		session: &guestSession{boxID: "box-1"},
		request: guestMessage{RequestID: 1, DeltaMiB: 5 * 1024},
	}
	response := server.processResize(job)
	if !response.OK || runtime.target != 5*1024 {
		t.Fatalf("response = %#v, applied target = %d MiB", response, runtime.target)
	}
	server.workers.Wait()
	if audited != "box-1" {
		t.Fatalf("audited Box = %q", audited)
	}
}

func TestMemoryGrowthSkipsRequestBasedOnStaleMemory(t *testing.T) {
	runtime := &memoryGrowthRuntimeStub{info: sdkboxlite.BoxInfo{MemoryMiB: 8192}}
	server := NewMemoryGrowthServer(MemoryGrowthServerConfig{Boxlite: runtime})
	session := &guestSession{boxID: "box-1", memoryMiB: 8192}
	response := server.processResize(resizeJob{
		ctx:     context.Background(),
		session: session,
		request: guestMessage{RequestID: 2, DeltaMiB: 1280, BaseMemoryMiB: 4096},
	})
	if !response.OK || response.MemoryMiB != 8192 || runtime.calls != 0 {
		t.Fatalf("response = %#v, resize calls = %d", response, runtime.calls)
	}
}

func TestMemoryShrinkRechecksStaleSessionBaseline(t *testing.T) {
	for _, tc := range []struct {
		name              string
		live, want, calls int
	}{
		{"partial unplug", 6000, 4096, 1},
		{"superseded by growth", 7168, 7168, 0},
	} {
		t.Run(tc.name, func(t *testing.T) {
			runtime := &memoryGrowthRuntimeStub{totalMiB: tc.live, info: sdkboxlite.BoxInfo{MemoryMiB: 4096}}
			server := NewMemoryGrowthServer(MemoryGrowthServerConfig{Boxlite: runtime})
			session := &guestSession{boxID: "box-1", memoryMiB: 8192}
			response := server.processResize(resizeJob{
				ctx: t.Context(), session: session,
				request: guestMessage{Type: "shrink", RequestID: 1, BaseMemoryMiB: 6000, TargetMemoryMiB: 4096},
			})
			server.workers.Wait()
			if !response.OK || response.MemoryMiB != tc.want || int(session.memoryMiB) != tc.want || runtime.calls != tc.calls {
				t.Fatalf("response=%+v session=%d calls=%d", response, session.memoryMiB, runtime.calls)
			}
		})
	}
}

type retryListener struct {
	net.Listener
	calls int
}

func (l *retryListener) Accept() (net.Conn, error) {
	l.calls++
	if l.calls == 1 {
		return nil, &net.DNSError{IsTemporary: true}
	}
	return nil, net.ErrClosed
}

func TestMemoryGrowthRetriesTemporaryAcceptFailure(t *testing.T) {
	listener := &retryListener{}
	server := NewMemoryGrowthServer(MemoryGrowthServerConfig{})
	server.listener = listener
	server.acceptLoop(t.Context())
	if listener.calls != 2 {
		t.Fatalf("Accept called %d times; transient errors must not disable resize", listener.calls)
	}
}

type resourceRetryListener struct {
	net.Listener
	calls int
}

func (l *resourceRetryListener) Accept() (net.Conn, error) {
	l.calls++
	if l.calls == 1 {
		return nil, &net.OpError{Op: "accept", Net: "vsock", Err: syscall.ENOBUFS}
	}
	return nil, net.ErrClosed
}

func TestMemoryGrowthRetriesRecoverableResourceAcceptFailure(t *testing.T) {
	listener := &resourceRetryListener{}
	server := NewMemoryGrowthServer(MemoryGrowthServerConfig{})
	server.listener = listener
	server.acceptLoop(t.Context())
	if listener.calls != 2 {
		t.Fatalf("Accept called %d times; recoverable resource errors must not disable resize", listener.calls)
	}
}

type resizeDeadlineConn struct {
	net.Conn
	writeDeadline time.Time
}

func (c *resizeDeadlineConn) SetWriteDeadline(t time.Time) error {
	c.writeDeadline = t
	return c.Conn.SetWriteDeadline(t)
}

func TestGuestResizeResponseHasWriteDeadline(t *testing.T) {
	writer, reader := net.Pipe()
	defer writer.Close()
	defer reader.Close()
	conn := &resizeDeadlineConn{Conn: writer}
	done := make(chan error, 1)
	go func() { done <- encodeGuestResponse(conn, guestResponse{Type: "result", OK: true}) }()
	readGuestMessage(t, reader)
	if err := <-done; err != nil || conn.writeDeadline.IsZero() {
		t.Fatalf("write deadline=%v err=%v", conn.writeDeadline, err)
	}
}

func TestBlacklistedBoxCannotShrink(t *testing.T) {
	runtime := &memoryGrowthRuntimeStub{info: sdkboxlite.BoxInfo{MemoryMiB: 4096}}
	server := NewMemoryGrowthServer(MemoryGrowthServerConfig{Boxlite: runtime})
	server.guard.recordAudit("box-1", 3)
	session := &guestSession{boxID: "box-1", memoryMiB: 32768}
	response := server.processResize(resizeJob{
		ctx:     context.Background(),
		session: session,
		request: guestMessage{Type: "shrink", RequestID: 3, TargetMemoryMiB: 4096, BaseMemoryMiB: 32768},
	})
	if response.ErrorCode != "BLACKLISTED" || runtime.calls != 0 || session.memoryMiB != 32768 {
		t.Fatalf("response = %#v, target = %d, session memory = %d", response, runtime.target, session.memoryMiB)
	}
}

func TestMemoryShrinkStopsWhenUsageIsAboveFortyPercent(t *testing.T) {
	runtime := &memoryGrowthRuntimeStub{
		err: errors.Join(blclient.ErrMemoryUsageTooHighForShrink, errors.New("usage guard")),
	}
	server := NewMemoryGrowthServer(MemoryGrowthServerConfig{Boxlite: runtime})
	response := server.processResize(resizeJob{
		ctx:     context.Background(),
		session: &guestSession{boxID: "box-1", memoryMiB: 1024},
		request: guestMessage{Type: "shrink", RequestID: 4, TargetMemoryMiB: 896, BaseMemoryMiB: 1024},
	})
	if response.ErrorCode != "USAGE_TOO_HIGH" || runtime.target != 896 {
		t.Fatalf("response = %#v, target = %d", response, runtime.target)
	}
}

func TestMemoryShrinkResumesOnlyWhileMakingProgress(t *testing.T) {
	timeout := &sdkboxlite.Error{Code: sdkboxlite.ErrEngine, Message: "memory resize to 4096 MiB is incomplete after 60 seconds; query resources or retry the target"}
	for _, tc := range []struct {
		name     string
		sampled  int
		failure  error
		attempts int
	}{
		{"in progress", 13824, timeout, 2},
		{"stalled", 32614, timeout, 1},
		{"unrelated", 13824, &sdkboxlite.Error{Code: sdkboxlite.ErrEngine, Message: "VMM disconnected"}, 1},
	} {
		t.Run(tc.name, func(t *testing.T) {
			runtime := &memoryGrowthRuntimeStub{info: sdkboxlite.BoxInfo{MemoryMiB: 32614}, totalMiB: tc.sampled, failures: []error{tc.failure}}
			server := NewMemoryGrowthServer(MemoryGrowthServerConfig{Boxlite: runtime})
			_, err := server.shrinkMemoryWithRetry(t.Context(), "box-1", 4096)
			if runtime.calls != tc.attempts || runtime.target != 4096 || (err == nil) != (tc.attempts == 2) {
				t.Fatalf("calls=%d target=%d err=%v", runtime.calls, runtime.target, err)
			}
		})
	}
}

func TestMemoryGrowthRetryUsesExactHostTarget(t *testing.T) {
	for _, failure := range []error{blclient.ErrMemoryCeilingAdjusted, errors.New(resizeDatabaseBusyMessage)} {
		runtime := &memoryGrowthRuntimeStub{retryHostMiB: 16384, failures: []error{failure}}
		server := NewMemoryGrowthServer(MemoryGrowthServerConfig{Boxlite: runtime})
		if _, err := server.growMemoryWithRetry(t.Context(), "box-1", 19456); err != nil || runtime.calls != 2 || runtime.target != 16384 {
			t.Fatalf("error=%v calls=%d target=%d", err, runtime.calls, runtime.target)
		}
	}
}

func TestMemoryGrowthRetriesSQLiteBusy(t *testing.T) {
	runtime := &memoryGrowthRuntimeStub{
		info: sdkboxlite.BoxInfo{CPUs: 2, MemoryMiB: 5120},
		failures: []error{
			errors.New("boxlite: database error: SQLite connection is busy; retry the same target"),
			errors.New("boxlite: database error: memory converged to 5120 MiB but completion could not be saved: SQLite connection is busy; retry the same target"),
		},
	}
	server := NewMemoryGrowthServer(MemoryGrowthServerConfig{Boxlite: runtime})
	response := server.processResize(resizeJob{
		ctx:     context.Background(),
		session: &guestSession{boxID: "box-1"},
		request: guestMessage{RequestID: 1, DeltaMiB: 1280},
	})
	if !response.OK || runtime.calls != 3 {
		t.Fatalf("response = %#v, resize calls = %d", response, runtime.calls)
	}
}

func TestBlacklistNeedsThreeConsecutiveMismatchesAndDoesNotExpire(t *testing.T) {
	guard := NewMemoryGrowthServer(MemoryGrowthServerConfig{}).guard
	if guard.recordAudit("box-1", 2) || guard.recordAudit("box-1", 0) || guard.recordAudit("box-1", 2) {
		t.Fatal("a normal audit must reset the consecutive mismatch count")
	}
	if !guard.recordAudit("box-1", 1) {
		t.Fatal("third consecutive mismatch did not blacklist Box")
	}
	guard.recordAudit("box-1", 0)
	if !guard.Blocked("box-1") || guard.Blocked("box-2") {
		t.Fatal("a later audit revoked the block or affected another Box")
	}
}

func TestResizeBlacklistWritesStructuredLog(t *testing.T) {
	var logs bytes.Buffer
	runtime := &memoryGrowthRuntimeStub{used: 700 * 1024 * 1024, totalMiB: 1000}
	server := NewMemoryGrowthServer(MemoryGrowthServerConfig{
		Boxlite: runtime,
		Logger:  slog.New(slog.NewJSONHandler(&logs, nil)),
	})
	event := resizeAuditEvent{
		boxID:              "box-1",
		slotID:             7,
		requestIDs:         []uint64{11},
		operation:          "shrink",
		resultMemoryMiB:    1000,
		operationSucceeded: true,
	}
	for range 3 {
		server.auditResize(context.Background(), event)
	}
	line := logs.String()
	if !strings.Contains(line, `"event":"automatic_resize_blacklisted"`) ||
		!strings.Contains(line, `"boxId":"box-1"`) ||
		!strings.Contains(line, `"permanent":true`) {
		t.Fatalf("blacklist log missing structured fields: %s", line)
	}
}

func TestResizeBlacklistSurvivesRestart(t *testing.T) {
	runtime := &memoryGrowthRuntimeStub{used: 100 * 1024 * 1024, info: sdkboxlite.BoxInfo{MemoryMiB: 2048}}
	cfg := MemoryGrowthServerConfig{Boxlite: runtime, BlacklistDir: t.TempDir()}
	start := func() *MemoryGrowthServer {
		s := NewMemoryGrowthServer(cfg)
		if err := s.guard.restore(); err != nil {
			t.Fatal(err)
		}
		return s
	}
	first := start()
	for id := uint64(1); id <= 3; id++ {
		first.auditResize(context.Background(), resizeAuditEvent{
			boxID: "box-1", requestIDs: []uint64{id}, operation: "expand",
			beforeMemoryMiB: 1024, operationSucceeded: true,
		})
	}
	first.guard.recordAudit("box-2", 2)
	first.guard.recordAudit("box-3", 3)

	restarted := start()
	host, guest := net.Pipe()
	defer guest.Close()
	go restarted.serveGuest(context.Background(), host, "box-1")
	if err := json.NewEncoder(guest).Encode(guestMessage{Type: "hello"}); err != nil {
		t.Fatal(err)
	}
	if ack := readGuestMessage(t, guest); ack.ErrorCode != "BLACKLISTED" {
		t.Fatalf("blocked Box reconnected: %#v", ack)
	}
	for _, id := range []string{"box-1", "box-3"} {
		for _, op := range []string{"expand", "shrink"} {
			got := restarted.processResize(resizeJob{
				ctx: context.Background(), session: &guestSession{boxID: id},
				request: guestMessage{Type: op, RequestID: 4, TargetMemoryMiB: 2048},
			})
			if got.ErrorCode != "BLACKLISTED" || runtime.calls != 0 {
				t.Fatalf("%s %s = %#v, calls = %d", id, op, got, runtime.calls)
			}
		}
	}
	if restarted.guard.recordAudit("box-2", 1) || restarted.guard.Blocked("box-2") {
		t.Fatal("partial audit runs must not become permanent")
	}
}

func TestResizeBlacklistRejectsEstablishedSession(t *testing.T) {
	server := NewMemoryGrowthServer(MemoryGrowthServerConfig{
		Boxlite: &memoryGrowthRuntimeStub{},
	})
	host, guest := net.Pipe()
	defer guest.Close()
	go server.serveGuest(context.Background(), host, "box-1")
	encoder := json.NewEncoder(guest)
	if err := encoder.Encode(guestMessage{Type: "hello"}); err != nil {
		t.Fatal(err)
	}
	if ack := readGuestMessage(t, guest); !ack.OK {
		t.Fatalf("valid session was rejected: %#v", ack)
	}
	server.guard.recordAudit("box-1", 3)
	if err := encoder.Encode(guestMessage{Type: "expand", RequestID: 1, BaseMemoryMiB: 1024, TargetMemoryMiB: 2048}); err != nil {
		t.Fatal(err)
	}
	if got := readGuestMessage(t, guest); got.ErrorCode != "BLACKLISTED" {
		t.Fatalf("blocked request = %#v", got)
	}
}

func TestResizeBlacklistStopsQueuedWork(t *testing.T) {
	runtime := &memoryGrowthRuntimeStub{}
	server := NewMemoryGrowthServer(MemoryGrowthServerConfig{Boxlite: runtime})
	host, guest := net.Pipe()
	defer host.Close()
	defer guest.Close()
	session := &guestSession{boxID: "box-1", conn: host}
	ctx := context.Background()
	session.resizeMu.Lock()
	for _, req := range []guestMessage{
		{Type: "expand", RequestID: 1, TargetMemoryMiB: 3072, BaseMemoryMiB: 2048},
		{Type: "shrink", RequestID: 2, TargetMemoryMiB: 1024, BaseMemoryMiB: 2048},
	} {
		done := make(chan error, 1)
		go func() { done <- server.acceptResize(ctx, session, req) }()
		ack := readGuestMessage(t, guest)
		if err := <-done; err != nil || ack.Type != "accepted" || !ack.OK {
			t.Fatalf("queue %s: %#v, err = %v", req.Type, ack, err)
		}
	}
	server.guard.recordAudit(session.boxID, 3)
	session.resizeMu.Unlock()
	for id := uint64(1); id <= 2; id++ {
		got := readGuestMessage(t, guest)
		if got.RequestID != id || got.ErrorCode != "BLACKLISTED" {
			t.Fatalf("queued request %d = %#v", id, got)
		}
	}
	server.workers.Wait()
	if runtime.calls != 0 || len(server.audits) != 0 {
		t.Fatalf("blocked work reached runtime or audit: calls = %d, audits = %d", runtime.calls, len(server.audits))
	}
}

func TestResizeBlacklistStopsSQLiteBusyRetries(t *testing.T) {
	for _, op := range []string{"expand", "shrink"} {
		t.Run(op, func(t *testing.T) {
			runtime := &memoryGrowthRuntimeStub{failures: []error{errors.New(resizeDatabaseBusyMessage)}}
			server := NewMemoryGrowthServer(MemoryGrowthServerConfig{Boxlite: runtime})
			runtime.onAttempt = func() { server.guard.recordAudit("box-1", 3) }
			got := server.processResize(resizeJob{
				ctx: context.Background(), session: &guestSession{boxID: "box-1"},
				request: guestMessage{Type: op, RequestID: 1, TargetMemoryMiB: 1024},
			})
			if got.ErrorCode != "BLACKLISTED" || runtime.calls != 1 || len(server.audits) != 0 {
				t.Fatalf("result = %#v, calls = %d, audits = %d", got, runtime.calls, len(server.audits))
			}
		})
	}
}

func TestPostResizeAuditBlacklistsThreeUnexpectedGrowths(t *testing.T) {
	runtime := &memoryGrowthRuntimeStub{used: 100 * 1024 * 1024}
	server := NewMemoryGrowthServer(MemoryGrowthServerConfig{Boxlite: runtime})
	for i := 0; i < 3; i++ {
		server.auditResize(context.Background(), resizeAuditEvent{
			boxID:              "box-1",
			requestIDs:         []uint64{uint64(i + 1)},
			operation:          "expand",
			beforeMemoryMiB:    4096,
			operationSucceeded: true,
		})
	}
	if !server.guard.Blocked("box-1") {
		t.Fatal("three post-operation low-use growth audits did not blacklist the Box")
	}
}

func TestBlacklistedBoxDoesNotResize(t *testing.T) {
	runtime := &memoryGrowthRuntimeStub{info: sdkboxlite.BoxInfo{MemoryMiB: 2048}}
	server := NewMemoryGrowthServer(MemoryGrowthServerConfig{Boxlite: runtime})
	server.guard.recordAudit("box-1", 3)
	response := server.processResize(resizeJob{
		ctx:     context.Background(),
		session: &guestSession{boxID: "box-1"},
		request: guestMessage{RequestID: 1, DeltaMiB: 128},
	})
	if response.ErrorCode != "BLACKLISTED" || runtime.calls != 0 {
		t.Fatalf("response = %#v, resize calls = %d", response, runtime.calls)
	}
}

func TestGuestVSOCKSessionIsDeduplicatedByBoxID(t *testing.T) {
	server := NewMemoryGrowthServer(MemoryGrowthServerConfig{Boxlite: &memoryGrowthRuntimeStub{}})
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()

	firstHost, firstGuest := net.Pipe()
	go server.serveGuest(ctx, firstHost, "box-1")
	if err := json.NewEncoder(firstGuest).Encode(guestMessage{Type: "hello"}); err != nil {
		t.Fatal(err)
	}
	firstAck := readGuestMessage(t, firstGuest)
	if !firstAck.OK {
		t.Fatalf("first session was rejected: %#v", firstAck)
	}

	secondHost, secondGuest := net.Pipe()
	go server.serveGuest(ctx, secondHost, "box-1")
	if err := json.NewEncoder(secondGuest).Encode(guestMessage{Type: "hello"}); err != nil {
		t.Fatal(err)
	}
	secondAck := readGuestMessage(t, secondGuest)
	if secondAck.ErrorCode != "SESSION_EXISTS" {
		t.Fatalf("second session response = %#v", secondAck)
	}
	_ = firstGuest.Close()
	_ = secondGuest.Close()
}

func TestGuestResizeUsesHostRoute(t *testing.T) {
	runtime := &memoryGrowthRuntimeStub{before: 1024, info: sdkboxlite.BoxInfo{MemoryMiB: 2048}}
	server := NewMemoryGrowthServer(MemoryGrowthServerConfig{Boxlite: runtime})
	host, guest := net.Pipe()
	defer guest.Close()
	go server.serveGuest(context.Background(), host, "box-1")
	if err := json.NewEncoder(guest).Encode(guestMessage{Type: "hello"}); err != nil {
		t.Fatal(err)
	}
	if ack := readGuestMessage(t, guest); !ack.OK {
		t.Fatalf("hello failed: %#v", ack)
	}
	// Older Guests may still include a Box ID. It cannot redirect the request.
	if err := json.NewEncoder(guest).Encode(map[string]any{
		"type": "expand", "request_id": 1, "base_memory_mib": 1024,
		"target_memory_mib": 2048, "box_id": "ignored",
	}); err != nil {
		t.Fatal(err)
	}
	for _, typ := range []string{"accepted", "result"} {
		if got := readGuestMessage(t, guest); !got.OK || got.Type != typ {
			t.Fatalf("expected %s, got %#v", typ, got)
		}
	}
	server.workers.Wait()
	if runtime.lastBoxID != "box-1" {
		t.Fatalf("resize routed to %q", runtime.lastBoxID)
	}
}

func TestMemoryResizeRequestsAreAcceptedAndQueuedPerBox(t *testing.T) {
	server := NewMemoryGrowthServer(MemoryGrowthServerConfig{Boxlite: &memoryGrowthRuntimeStub{}})
	defer server.workers.Wait()
	runnerConn, guestConn := net.Pipe()
	defer runnerConn.Close()
	defer guestConn.Close()
	session := &guestSession{boxID: "box-1", conn: runnerConn}
	ctx := context.Background()
	session.resizeMu.Lock()
	defer session.resizeMu.Unlock()

	requests := []guestMessage{
		{Type: "expand", RequestID: 1, DeltaMiB: 1280, BaseMemoryMiB: 4096},
		{Type: "expand", RequestID: 2, DeltaMiB: 512, BaseMemoryMiB: 4096},
		{Type: "shrink", RequestID: 3, TargetMemoryMiB: 8192, BaseMemoryMiB: 16384},
		{Type: "shrink", RequestID: 4, TargetMemoryMiB: 4096, BaseMemoryMiB: 16384},
	}
	for _, request := range requests {
		accepted := make(chan error, 1)
		go func() { accepted <- server.acceptResize(ctx, session, request) }()
		response := readGuestMessage(t, guestConn)
		if err := <-accepted; err != nil {
			t.Fatalf("accept request %d: %v", request.RequestID, err)
		}
		if response.Type != "accepted" || !response.OK || response.RequestID != request.RequestID {
			t.Fatalf("accept response for request %d = %#v", request.RequestID, response)
		}
	}

	session.resizeQueueMu.Lock()
	defer session.resizeQueueMu.Unlock()
	if !session.resizeWorkerRunning {
		t.Fatal("resize goroutine was not scheduled")
	}
	if len(session.resizeQueue) != 3 {
		t.Fatalf("queued batches = %d, want two ordered expansions and one merged shrink", len(session.resizeQueue))
	}
	if got := session.resizeQueue[0].operation; got != "expand" {
		t.Fatalf("first queued operation = %q, want expand", got)
	}
	if got := session.resizeQueue[1].operation; got != "expand" || session.resizeQueue[1].requests[0].RequestID != 2 {
		t.Fatalf("second queued operation = %#v, want second expansion", session.resizeQueue[1])
	}
	shrink := session.resizeQueue[2]
	if shrink.operation != "shrink" || shrink.targetMemoryMiB != 4096 || len(shrink.requests) != 2 {
		t.Fatalf("merged shrink batch = %#v", shrink)
	}

}

func TestMemoryResizeQueueRejectsRequestsAfterPerSessionCap(t *testing.T) {
	runtime := &memoryGrowthRuntimeStub{}
	server := NewMemoryGrowthServer(MemoryGrowthServerConfig{Boxlite: runtime})
	host, guest := net.Pipe()
	defer host.Close()
	defer guest.Close()
	go server.serveGuest(context.Background(), host, "box-1")
	if err := json.NewEncoder(guest).Encode(guestMessage{Type: "hello"}); err != nil {
		t.Fatal(err)
	}
	if ack := readGuestMessage(t, guest); !ack.OK {
		t.Fatalf("hello failed: %#v", ack)
	}
	server.sessionsMu.Lock()
	session := server.sessions["box-1"]
	server.sessionsMu.Unlock()
	if session == nil {
		t.Fatal("session was not registered")
	}
	session.resizeQueueMu.Lock()
	session.pendingRequests = maxResizeQueueRequests
	session.resizeWorkerRunning = true
	session.lastRequestID = 1
	session.resizeQueueMu.Unlock()
	if err := json.NewEncoder(guest).Encode(guestMessage{
		Type: "expand", RequestID: 2, BaseMemoryMiB: 1024, TargetMemoryMiB: 2048,
	}); err != nil {
		t.Fatal(err)
	}
	response := readGuestMessage(t, guest)
	if response.OK || response.ErrorCode != "QUEUE_FULL" {
		t.Fatalf("full queue response = %#v", response)
	}
}

func TestResizeAcknowledgementPrecedesFastCompletionResult(t *testing.T) {
	runtime := &memoryGrowthRuntimeStub{info: sdkboxlite.BoxInfo{MemoryMiB: 2048}}
	server := NewMemoryGrowthServer(MemoryGrowthServerConfig{Boxlite: runtime})
	ctx, cancel := context.WithCancel(context.Background())
	defer func() {
		cancel()
		server.workers.Wait()
	}()

	runnerConn, guestConn := net.Pipe()
	defer runnerConn.Close()
	defer guestConn.Close()
	session := &guestSession{boxID: "box-1", conn: runnerConn}
	acceptedErr := make(chan error, 1)
	go func() {
		acceptedErr <- server.acceptResize(ctx, session, guestMessage{
			Type: "expand", RequestID: 1, DeltaMiB: 128, BaseMemoryMiB: 1024,
		})
	}()
	decoder := json.NewDecoder(bufio.NewReader(guestConn))
	var accepted guestResponse
	if err := decoder.Decode(&accepted); err != nil {
		t.Fatal(err)
	}
	if err := <-acceptedErr; err != nil {
		t.Fatal(err)
	}
	if accepted.Type != "accepted" || accepted.RequestID != 1 {
		t.Fatalf("first response = %#v, want accepted acknowledgement", accepted)
	}
	var result guestResponse
	if err := decoder.Decode(&result); err != nil {
		t.Fatal(err)
	}
	if result.Type != "result" || result.RequestID != 1 || !result.OK {
		t.Fatalf("second response = %#v, want successful result", result)
	}
}

func readGuestMessage(t *testing.T, conn net.Conn) guestResponse {
	t.Helper()
	_ = conn.SetReadDeadline(time.Now().Add(time.Second))
	var response guestResponse
	if err := json.NewDecoder(bufio.NewReader(conn)).Decode(&response); err != nil {
		t.Fatal(err)
	}
	return response
}

func TestResizeFailureReturnsCapacityErrorCode(t *testing.T) {
	runtime := &memoryGrowthRuntimeStub{err: errors.Join(blclient.ErrMemoryCapacityReached, errors.New("no headroom"))}
	server := NewMemoryGrowthServer(MemoryGrowthServerConfig{Boxlite: runtime})
	response := server.processResize(resizeJob{
		ctx:     context.Background(),
		session: &guestSession{boxID: "box-1"},
		request: guestMessage{RequestID: 1, DeltaMiB: 256},
	})
	if response.ErrorCode != "CAPACITY_REACHED" {
		t.Fatalf("response = %#v", response)
	}
}

func TestMemoryGrowthAfterHostShrinkUsesLiveBaselineAndSkipsReplayAudit(t *testing.T) {
	runtime := &memoryGrowthRuntimeStub{before: 1024, info: sdkboxlite.BoxInfo{MemoryMiB: 2048}}
	server := NewMemoryGrowthServer(MemoryGrowthServerConfig{Boxlite: runtime})
	auditCalls := 0
	runtime.onMetrics = func(string) { auditCalls++ }
	server.guard.recordAudit("box-1", 2)
	job := resizeJob{
		ctx:     context.Background(),
		session: &guestSession{boxID: "box-1", memoryMiB: 4096},
		request: guestMessage{Type: "expand", RequestID: 1, BaseMemoryMiB: 1024, TargetMemoryMiB: 2048},
	}
	if response := server.processResize(job); !response.OK || runtime.target != 2048 || response.MemoryMiB != 2048 {
		t.Fatalf("growth after host shrink = %#v, target = %d", response, runtime.target)
	}
	server.workers.Wait()
	if auditCalls != 1 || server.guard.Blocked("box-1") {
		t.Fatal("growth audit did not use the live pre-resize allocation")
	}
	runtime.before = 2048
	job.request.RequestID++
	response := server.processResize(job)
	server.workers.Wait()
	if !response.OK || auditCalls != 1 {
		t.Fatalf("replay = %#v, audit count = %d", response, auditCalls)
	}
}

func TestMemoryShrinkAuditThreshold(t *testing.T) {
	const mib = 1024 * 1024
	for _, tc := range []struct {
		name      string
		errorCode string
		used      int64
		blocked   bool
	}{
		{"success below", "", 550 * mib, false},
		{"success at 60 percent", "", 600 * mib, false},
		{"success above", "", 600*mib + 1, true},
		{"usage rejection below", "USAGE_TOO_HIGH", 550 * mib, false},
		{"usage rejection at 60 percent", "USAGE_TOO_HIGH", 600 * mib, false},
		{"usage rejection above", "USAGE_TOO_HIGH", 600*mib + 1, true},
		{"other failure", "RESIZE_FAILED", 700 * mib, false},
	} {
		t.Run(tc.name, func(t *testing.T) {
			runtime := &memoryGrowthRuntimeStub{used: tc.used, totalMiB: 1000}
			server := NewMemoryGrowthServer(MemoryGrowthServerConfig{Boxlite: runtime})
			for id := uint64(1); id <= 3; id++ {
				server.auditResize(context.Background(), resizeAuditEvent{
					boxID: "box-1", operation: "shrink", requestIDs: []uint64{id},
					resultMemoryMiB: 1000, operationSucceeded: tc.errorCode == "", errorCode: tc.errorCode,
				})
			}
			if got := server.guard.Blocked("box-1"); got != tc.blocked {
				t.Fatalf("blocked = %t, want %t", got, tc.blocked)
			}
		})
	}
}

func TestMemoryShrinkAuditUsesEffectiveSize(t *testing.T) {
	runtime := &memoryGrowthRuntimeStub{used: 700 * 1024 * 1024}
	server := NewMemoryGrowthServer(MemoryGrowthServerConfig{Boxlite: runtime})
	server.auditResize(context.Background(), resizeAuditEvent{
		boxID: "box-1", operation: "shrink", requestIDs: []uint64{1, 2, 3},
		targetMemoryMiB: 1024, resultMemoryMiB: 2048, operationSucceeded: true,
	})
	if server.guard.Blocked("box-1") {
		t.Fatal("a safe shrink raised by the usage guard must not count as a mismatch")
	}
}

func TestMemoryShrinkAuditSkipPreservesMismatchCount(t *testing.T) {
	runtime := &memoryGrowthRuntimeStub{used: 700 * 1024 * 1024, totalMiB: 1000}
	server := NewMemoryGrowthServer(MemoryGrowthServerConfig{Boxlite: runtime})
	event := resizeAuditEvent{
		boxID: "box-1", operation: "shrink", resultMemoryMiB: 1000,
		operationSucceeded: true,
	}
	for range 2 {
		server.auditResize(context.Background(), event)
	}
	if server.guard.Blocked("box-1") {
		t.Fatal("two mismatches must not blacklist the Box")
	}

	// A later resize changed the sampled capacity. This audit must be skipped
	// without adding a mismatch or resetting the two prior observations.
	runtime.used = 1900 * 1024 * 1024
	runtime.totalMiB = 2000
	server.auditResize(context.Background(), event)
	if server.guard.Blocked("box-1") {
		t.Fatal("an audit skipped after a capacity change must not add a mismatch")
	}

	runtime.used = 700 * 1024 * 1024
	runtime.totalMiB = 1000
	server.auditResize(context.Background(), event)
	if !server.guard.Blocked("box-1") {
		t.Fatal("the next mismatch after a skipped audit must complete the threshold")
	}
}

func TestMemoryShrinkAuditSkipsAfterCapacityChanges(t *testing.T) {
	runtime := &memoryGrowthRuntimeStub{used: 3900 * 1024 * 1024, totalMiB: 4096}
	server := NewMemoryGrowthServer(MemoryGrowthServerConfig{Boxlite: runtime})
	server.auditResize(context.Background(), resizeAuditEvent{
		boxID: "box-1", operation: "shrink", requestIDs: []uint64{1, 2, 3},
		resultMemoryMiB: 2048, operationSucceeded: true,
	})
	if server.guard.Blocked("box-1") {
		t.Fatal("a shrink audit sampled after a later resize must be ignored")
	}
}

func TestResizeSessionOwnsSlotUntilAcceptedQueueDrains(t *testing.T) {
	runtime := &memoryGrowthRuntimeStub{before: 1024, info: sdkboxlite.BoxInfo{MemoryMiB: 2048}}
	server := NewMemoryGrowthServer(MemoryGrowthServerConfig{Boxlite: runtime})
	host, guest := net.Pipe()
	defer guest.Close()
	release := make(chan struct{})
	runtime.onAttempt = func() { <-release }
	done := make(chan struct{})
	go func() {
		defer close(done)
		server.serveGuest(context.Background(), host, "box-1")
	}()
	for _, message := range []guestMessage{
		{Type: "hello"},
		{Type: "expand", RequestID: 1, BaseMemoryMiB: 1024, TargetMemoryMiB: 2048},
	} {
		if err := json.NewEncoder(guest).Encode(message); err != nil {
			t.Fatal(err)
		}
		if ack := readGuestMessage(t, guest); !ack.OK {
			t.Fatalf("request rejected: %#v", ack)
		}
	}
	_ = guest.Close()
	select {
	case <-done:
	case <-time.After(time.Second):
		t.Fatal("disconnected session did not finish reading")
	}
	if !server.sessionExists("box-1") {
		t.Fatal("released the Box slot with accepted work outstanding")
	}
	close(release)
	server.workers.Wait()
	if server.sessionExists("box-1") || runtime.calls != 1 {
		t.Fatalf("Box slot not released after draining, calls = %d", runtime.calls)
	}
}
