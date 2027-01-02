// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0-only

package services

import (
	"bufio"
	"context"
	"encoding/json"
	"errors"
	"io"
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
	runtime := &memoryGrowthRuntimeStub{info: sdkboxlite.BoxInfo{CPUs: 2, MemoryMiB: 3072}}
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

func TestGuestVSOCKHandshakeRejectsNonHello(t *testing.T) {
	server := NewMemoryGrowthServer(MemoryGrowthServerConfig{Boxlite: &memoryGrowthRuntimeStub{}})
	host, guest := net.Pipe()
	defer guest.Close()
	done := make(chan struct{})
	go func() {
		server.serveGuest(context.Background(), host, "box-1")
		close(done)
	}()

	if err := json.NewEncoder(guest).Encode(guestMessage{Type: "expand", RequestID: 1}); err != nil {
		t.Fatal(err)
	}
	response := readGuestMessage(t, guest)
	if response.Type != "hello_ack" || response.ErrorCode != "INVALID_HELLO" {
		t.Fatalf("invalid hello response = %#v", response)
	}
	<-done
}

func TestGuestVSOCKRejectsInvalidResizeFrames(t *testing.T) {
	for _, tc := range []struct {
		name      string
		request   guestMessage
		wantCode  string
		wantReqID bool
	}{
		{name: "unknown operation", request: guestMessage{Type: "probe", RequestID: 1, BaseMemoryMiB: 1024}, wantCode: "INVALID_REQUEST"},
		{name: "zero request id", request: guestMessage{Type: "expand", RequestID: 0, BaseMemoryMiB: 1024, TargetMemoryMiB: 2048}, wantCode: "INVALID_REQUEST"},
		{name: "zero expansion", request: guestMessage{Type: "expand", RequestID: 1, BaseMemoryMiB: 1024}, wantCode: "INVALID_TARGET", wantReqID: true},
		{name: "zero shrink target", request: guestMessage{Type: "shrink", RequestID: 1, BaseMemoryMiB: 1024}, wantCode: "INVALID_TARGET", wantReqID: true},
		{name: "zero base", request: guestMessage{Type: "expand", RequestID: 1, TargetMemoryMiB: 2048}, wantCode: "INVALID_BASE", wantReqID: true},
		{name: "target over supported range", request: guestMessage{Type: "expand", RequestID: 1, BaseMemoryMiB: 1024, TargetMemoryMiB: maxMemorySpecMiB + 1}, wantCode: "INVALID_TARGET", wantReqID: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			server := NewMemoryGrowthServer(MemoryGrowthServerConfig{Boxlite: &memoryGrowthRuntimeStub{}})
			host, guest := net.Pipe()
			defer guest.Close()
			done := make(chan struct{})
			go func() {
				server.serveGuest(context.Background(), host, "box-1")
				close(done)
			}()
			encoder := json.NewEncoder(guest)
			if err := encoder.Encode(guestMessage{Type: "hello"}); err != nil {
				t.Fatal(err)
			}
			if ack := readGuestMessage(t, guest); !ack.OK {
				t.Fatalf("hello failed: %#v", ack)
			}
			if err := encoder.Encode(tc.request); err != nil {
				t.Fatal(err)
			}
			response := readGuestMessage(t, guest)
			if response.ErrorCode != tc.wantCode || (tc.wantReqID && response.RequestID != tc.request.RequestID) {
				t.Fatalf("invalid resize response = %#v, want code %s", response, tc.wantCode)
			}
			_ = guest.Close()
			<-done
		})
	}
}

func TestGuestVSOCKAcceptsFramesLargerThanSixteenKiB(t *testing.T) {
	runtime := &memoryGrowthRuntimeStub{info: sdkboxlite.BoxInfo{MemoryMiB: 2048}}
	server := NewMemoryGrowthServer(MemoryGrowthServerConfig{Boxlite: runtime})
	host, guest := net.Pipe()
	defer guest.Close()
	decoder := json.NewDecoder(bufio.NewReader(guest))
	done := make(chan struct{})
	go func() {
		server.serveGuest(context.Background(), host, "box-1")
		close(done)
	}()
	encoder := json.NewEncoder(guest)
	if err := encoder.Encode(guestMessage{Type: "hello"}); err != nil {
		t.Fatal(err)
	}
	var ack guestResponse
	if err := decoder.Decode(&ack); err != nil || !ack.OK {
		t.Fatalf("hello response = %#v, err=%v", ack, err)
	}

	request := map[string]any{
		"type":              "expand",
		"request_id":        1,
		"base_memory_mib":   1024,
		"target_memory_mib": 2048,
		"padding":           strings.Repeat("x", 32*1024),
	}
	if err := encoder.Encode(request); err != nil {
		t.Fatal(err)
	}
	var accepted, result guestResponse
	if err := decoder.Decode(&accepted); err != nil || accepted.Type != "accepted" || !accepted.OK {
		t.Fatalf("large frame accepted response = %#v, err=%v", accepted, err)
	}
	if err := decoder.Decode(&result); err != nil || result.Type != "result" || !result.OK {
		t.Fatalf("large frame result = %#v, err=%v", result, err)
	}
	_ = guest.Close()
	<-done
}

func TestGuestFrameLimitRejectsOversizedHello(t *testing.T) {
	frame := `{"type":"hello","padding":"` + strings.Repeat("x", maxGuestFrameBytes) + `"}`
	var hello guestMessage
	if err := decodeGuestFrame(bufio.NewReader(strings.NewReader(frame)), &hello); !errors.Is(err, errGuestFrameTooLarge) {
		t.Fatalf("oversized hello error = %v, want %v", err, errGuestFrameTooLarge)
	}
}

func TestGuestFrameLimitRejectsOversizedResizeRequest(t *testing.T) {
	frame := `{"type":"expand","request_id":1,"base_memory_mib":1024,"target_memory_mib":2048,"padding":"` + strings.Repeat("x", maxGuestFrameBytes) + `"}`
	var request guestMessage
	if err := decodeGuestFrame(bufio.NewReader(strings.NewReader(frame)), &request); !errors.Is(err, errGuestFrameTooLarge) {
		t.Fatalf("oversized resize error = %v, want %v", err, errGuestFrameTooLarge)
	}
}

func TestGuestVSOCKRejectsDuplicateRequestID(t *testing.T) {
	runtime := &memoryGrowthRuntimeStub{info: sdkboxlite.BoxInfo{MemoryMiB: 2048}}
	server := NewMemoryGrowthServer(MemoryGrowthServerConfig{Boxlite: runtime})
	host, guest := net.Pipe()
	defer guest.Close()
	decoder := json.NewDecoder(bufio.NewReader(guest))
	done := make(chan struct{})
	go func() {
		server.serveGuest(context.Background(), host, "box-1")
		close(done)
	}()
	encoder := json.NewEncoder(guest)
	if err := encoder.Encode(guestMessage{Type: "hello"}); err != nil {
		t.Fatal(err)
	}
	var ack guestResponse
	if err := decoder.Decode(&ack); err != nil || !ack.OK {
		t.Fatalf("hello response = %#v, err=%v", ack, err)
	}
	request := guestMessage{Type: "expand", RequestID: 1, BaseMemoryMiB: 1024, TargetMemoryMiB: 2048}
	if err := encoder.Encode(request); err != nil {
		t.Fatal(err)
	}
	var accepted, result guestResponse
	if err := decoder.Decode(&accepted); err != nil || accepted.Type != "accepted" {
		t.Fatalf("first accepted response = %#v, err=%v", accepted, err)
	}
	if err := decoder.Decode(&result); err != nil || result.Type != "result" || !result.OK {
		t.Fatalf("first result = %#v, err=%v", result, err)
	}
	if err := encoder.Encode(request); err != nil {
		t.Fatal(err)
	}
	duplicate := readGuestMessage(t, guest)
	if duplicate.ErrorCode != "DUPLICATE_REQUEST" || duplicate.RequestID != request.RequestID {
		t.Fatalf("duplicate response = %#v", duplicate)
	}
	_ = guest.Close()
	<-done
}

func TestGuestVSOCKRoutesShrinkFrame(t *testing.T) {
	runtime := &memoryGrowthRuntimeStub{totalMiB: 4096, info: sdkboxlite.BoxInfo{MemoryMiB: 2048}}
	server := NewMemoryGrowthServer(MemoryGrowthServerConfig{Boxlite: runtime})
	host, guest := net.Pipe()
	defer guest.Close()
	decoder := json.NewDecoder(bufio.NewReader(guest))
	done := make(chan struct{})
	go func() {
		server.serveGuest(context.Background(), host, "box-1")
		close(done)
	}()
	encoder := json.NewEncoder(guest)
	if err := encoder.Encode(guestMessage{Type: "hello"}); err != nil {
		t.Fatal(err)
	}
	var ack guestResponse
	if err := decoder.Decode(&ack); err != nil || !ack.OK {
		t.Fatalf("hello response = %#v, err=%v", ack, err)
	}
	if err := encoder.Encode(guestMessage{
		Type: "shrink", RequestID: 1, BaseMemoryMiB: 4096, TargetMemoryMiB: 2048,
	}); err != nil {
		t.Fatal(err)
	}
	var accepted, result guestResponse
	if err := decoder.Decode(&accepted); err != nil || accepted.Type != "accepted" || !accepted.OK {
		t.Fatalf("shrink accepted response = %#v, err=%v", accepted, err)
	}
	if err := decoder.Decode(&result); err != nil || result.Type != "result" || !result.OK {
		t.Fatalf("shrink result = %#v, err=%v", result, err)
	}
	if runtime.target != 2048 {
		t.Fatalf("shrink target = %d MiB, want 2048 MiB", runtime.target)
	}
	_ = guest.Close()
	<-done
}

func TestGuestVSOCKReportsMalformedResizeFrame(t *testing.T) {
	server := NewMemoryGrowthServer(MemoryGrowthServerConfig{Boxlite: &memoryGrowthRuntimeStub{}})
	host, guest := net.Pipe()
	defer guest.Close()
	decoder := json.NewDecoder(bufio.NewReader(guest))
	done := make(chan struct{})
	go func() {
		server.serveGuest(context.Background(), host, "box-1")
		close(done)
	}()
	encoder := json.NewEncoder(guest)
	if err := encoder.Encode(guestMessage{Type: "hello"}); err != nil {
		t.Fatal(err)
	}
	var ack guestResponse
	if err := decoder.Decode(&ack); err != nil || !ack.OK {
		t.Fatalf("hello response = %#v, err=%v", ack, err)
	}
	if _, err := io.WriteString(guest, "{\"type\":\"expand\",\"request_id\":1,}\n"); err != nil {
		t.Fatal(err)
	}
	response := readGuestMessage(t, guest)
	if response.ErrorCode != "INVALID_REQUEST" {
		t.Fatalf("malformed frame response = %#v", response)
	}
	_ = guest.Close()
	<-done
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

func TestMemoryResizeMergesAdjacentAbsoluteExpansionTargets(t *testing.T) {
	server := NewMemoryGrowthServer(MemoryGrowthServerConfig{Boxlite: &memoryGrowthRuntimeStub{}})
	session := &guestSession{boxID: "box-1", conn: discardResizeConn{}}
	session.resizeMu.Lock()
	requests := []guestMessage{
		{Type: "expand", RequestID: 1, BaseMemoryMiB: 4096, TargetMemoryMiB: 6144},
		{Type: "expand", RequestID: 2, BaseMemoryMiB: 4096, TargetMemoryMiB: 8192},
		{Type: "expand", RequestID: 3, BaseMemoryMiB: 4096, TargetMemoryMiB: 7168},
	}
	for _, request := range requests {
		if err := server.acceptResize(context.Background(), session, request); err != nil {
			t.Fatalf("accept request %d: %v", request.RequestID, err)
		}
	}
	session.resizeQueueMu.Lock()
	if len(session.resizeQueue) != 1 {
		got := len(session.resizeQueue)
		session.resizeQueueMu.Unlock()
		session.resizeMu.Unlock()
		server.workers.Wait()
		t.Fatalf("queued batches = %d, want one merged expansion", got)
	}
	batch := session.resizeQueue[0]
	session.resizeQueueMu.Unlock()
	if batch.operation != "expand" || batch.targetMemoryMiB != 8192 || len(batch.requests) != 3 {
		session.resizeMu.Unlock()
		server.workers.Wait()
		t.Fatalf("merged expansion batch = %#v", batch)
	}
	session.resizeMu.Unlock()
	server.workers.Wait()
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

func TestMemoryResizeCancellationSkipsVMM(t *testing.T) {
	runtime := &memoryGrowthRuntimeStub{info: sdkboxlite.BoxInfo{MemoryMiB: 4096}}
	server := NewMemoryGrowthServer(MemoryGrowthServerConfig{Boxlite: runtime})
	ctx, cancel := context.WithCancel(context.Background())
	cancel()
	response := server.processResize(resizeJob{
		ctx:     ctx,
		session: &guestSession{boxID: "box-1", memoryMiB: 4096},
		request: guestMessage{Type: "expand", RequestID: 1, BaseMemoryMiB: 4096, TargetMemoryMiB: 8192},
	})
	if response.ErrorCode != "CANCELED" || runtime.calls != 0 {
		t.Fatalf("cancelled resize response = %#v, VMM calls = %d", response, runtime.calls)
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
