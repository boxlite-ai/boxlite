// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0-only

package services

import (
	"bufio"
	"context"
	"encoding/json"
	"errors"
	"net"
	"testing"
	"time"

	sdkboxlite "github.com/boxlite-ai/boxlite/sdks/go"
	blclient "github.com/boxlite-ai/runner/pkg/boxlite"
)

type memoryGrowthRuntimeStub struct {
	target   int
	before   int
	calls    int
	info     sdkboxlite.BoxInfo
	err      error
	failures []error
	used     int64
}

type memoryGrowthAuthStub struct{}

const testMemoryGrowthToken = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"

func (memoryGrowthAuthStub) VerifyMemoryGrowthToken(boxID, token string) bool {
	return boxID == "box-1" && token == testMemoryGrowthToken
}

type fixedMemoryGrowthAuthStub string

func (auth fixedMemoryGrowthAuthStub) VerifyMemoryGrowthToken(_, token string) bool {
	return token == string(auth)
}

func (s *memoryGrowthRuntimeStub) ShrinkMemoryTo(_ context.Context, _ string, targetMiB int) (sdkboxlite.BoxInfo, error) {
	s.calls++
	s.target = targetMiB
	if s.calls <= len(s.failures) {
		return s.info, s.failures[s.calls-1]
	}
	return s.info, s.err
}

func (s *memoryGrowthRuntimeStub) GrowMemoryTo(_ context.Context, _ string, targetMiB int) (blclient.MemoryGrowthResult, error) {
	s.calls++
	s.target = targetMiB
	result := blclient.MemoryGrowthResult{BeforeMiB: s.before, MemoryMiB: s.info.MemoryMiB}
	if s.calls <= len(s.failures) {
		return result, s.failures[s.calls-1]
	}
	return result, s.err
}

func (s *memoryGrowthRuntimeStub) RunningBoxMetrics(context.Context, string) (*sdkboxlite.BoxInfo, *sdkboxlite.BoxMetrics, error) {
	used := s.used
	if used == 0 {
		used = 512 * 1024 * 1024
	}
	return &sdkboxlite.BoxInfo{MemoryMiB: 1024}, &sdkboxlite.BoxMetrics{MemoryBytes: used}, nil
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
	if got := <-server.audit; got.boxID != "box-1" || got.operation != "expand" || !got.operationSucceeded {
		t.Fatalf("audit queue event = %#v", got)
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

func TestBlacklistedBoxCannotShrink(t *testing.T) {
	runtime := &memoryGrowthRuntimeStub{info: sdkboxlite.BoxInfo{MemoryMiB: 4096}}
	server := NewMemoryGrowthServer(MemoryGrowthServerConfig{Boxlite: runtime})
	server.guard.BlockForAuditOverflow("box-1", time.Now())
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

func TestBlacklistNeedsThreeConsecutiveMismatchesAndExpiresFromInsert(t *testing.T) {
	guard := newResizeGuard(time.Minute)
	start := time.Unix(100, 0)
	if guard.ObserveMismatch("box-1", true, start) || guard.ObserveMismatch("box-1", true, start.Add(time.Second)) {
		t.Fatal("Box was blacklisted before three low-use samples")
	}
	if guard.ObserveMismatch("box-1", false, start.Add(2*time.Second)) {
		t.Fatal("a matching resize must reset the consecutive mismatch count")
	}
	guard.ObserveMismatch("box-1", true, start.Add(3*time.Second))
	guard.ObserveMismatch("box-1", true, start.Add(4*time.Second))
	if !guard.ObserveMismatch("box-1", true, start.Add(5*time.Second)) {
		t.Fatal("third consecutive mismatch did not blacklist Box")
	}
	if !guard.Blocked("box-1", start.Add(64*time.Second)) {
		t.Fatal("a later low-use sample extended the blacklist TTL")
	}
	if guard.Blocked("box-1", start.Add(65*time.Second)) {
		t.Fatal("blacklist did not expire one minute after insertion")
	}
}

func TestExpiredBlacklistIsPrunedWithoutBoxReconnect(t *testing.T) {
	guard := newResizeGuard(time.Minute)
	insertedAt := time.Unix(200, 0)
	guard.BlockForAuditOverflow("box-1", insertedAt)
	if removed := guard.PruneExpired(insertedAt.Add(time.Minute)); removed != 1 {
		t.Fatalf("pruned entries = %d, want 1", removed)
	}
	guard.mu.Lock()
	_, stillPresent := guard.blocked["box-1"]
	guard.mu.Unlock()
	if stillPresent {
		t.Fatal("expired blacklist entry remained after pruning")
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
	if !server.guard.Blocked("box-1", time.Now()) {
		t.Fatal("three post-operation low-use growth audits did not blacklist the Box")
	}
}

func TestBlacklistedBoxDoesNotResize(t *testing.T) {
	runtime := &memoryGrowthRuntimeStub{info: sdkboxlite.BoxInfo{MemoryMiB: 2048}}
	server := NewMemoryGrowthServer(MemoryGrowthServerConfig{Boxlite: runtime})
	now := time.Now()
	server.guard.BlockForAuditOverflow("box-1", now)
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
	server := NewMemoryGrowthServer(MemoryGrowthServerConfig{Boxlite: &memoryGrowthRuntimeStub{}, Authenticator: memoryGrowthAuthStub{}})
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()

	firstHost, firstGuest := net.Pipe()
	go server.serveGuest(ctx, firstHost)
	if err := json.NewEncoder(firstGuest).Encode(guestMessage{Type: "hello", BoxID: "box-1", Token: testMemoryGrowthToken}); err != nil {
		t.Fatal(err)
	}
	firstAck := readGuestMessage(t, firstGuest)
	if !firstAck.OK {
		t.Fatalf("first session was rejected: %#v", firstAck)
	}

	secondHost, secondGuest := net.Pipe()
	go server.serveGuest(ctx, secondHost)
	if err := json.NewEncoder(secondGuest).Encode(guestMessage{Type: "hello", BoxID: "box-1", Token: testMemoryGrowthToken}); err != nil {
		t.Fatal(err)
	}
	secondAck := readGuestMessage(t, secondGuest)
	if secondAck.ErrorCode != "SESSION_EXISTS" {
		t.Fatalf("second session response = %#v", secondAck)
	}
	_ = firstGuest.Close()
	_ = secondGuest.Close()
}

func TestGuestVSOCKSessionRequiresMatchingAuthenticatedBoxID(t *testing.T) {
	server := NewMemoryGrowthServer(MemoryGrowthServerConfig{
		Boxlite:       &memoryGrowthRuntimeStub{},
		Authenticator: memoryGrowthAuthStub{},
	})
	runnerConn, guestConn := net.Pipe()
	defer guestConn.Close()
	go server.serveGuest(context.Background(), runnerConn)
	if err := json.NewEncoder(guestConn).Encode(guestMessage{Type: "hello", BoxID: "box-1", Token: testMemoryGrowthToken}); err != nil {
		t.Fatal(err)
	}
	if ack := readGuestMessage(t, guestConn); !ack.OK {
		t.Fatalf("valid session was rejected: %#v", ack)
	}
	if err := json.NewEncoder(guestConn).Encode(guestMessage{Type: "expand", BoxID: "box-2", RequestID: 1, DeltaMiB: 128}); err != nil {
		t.Fatal(err)
	}
	response := readGuestMessage(t, guestConn)
	if response.ErrorCode != "BOX_ID_MISMATCH" {
		t.Fatalf("cross-Box request response = %#v", response)
	}
}

func TestGuestVSOCKRejectsInvalidCredentialBeforeReservingSlot(t *testing.T) {
	server := NewMemoryGrowthServer(MemoryGrowthServerConfig{
		Boxlite:       &memoryGrowthRuntimeStub{},
		Authenticator: memoryGrowthAuthStub{},
	})
	runnerConn, guestConn := net.Pipe()
	defer runnerConn.Close()
	defer guestConn.Close()
	go server.serveGuest(context.Background(), runnerConn)
	if err := json.NewEncoder(guestConn).Encode(guestMessage{Type: "hello", BoxID: "box-1", Token: testMemoryGrowthToken[:63] + "0"}); err != nil {
		t.Fatal(err)
	}
	if response := readGuestMessage(t, guestConn); response.ErrorCode != "AUTH_FAILED" {
		t.Fatalf("invalid credential response = %#v", response)
	}
	if server.sessionExists("box-1") {
		t.Fatal("unauthenticated connection reserved the Box slot")
	}
}

func TestGuestConnectionLimiterAndCircuitBreaker(t *testing.T) {
	limiter := newConnectionLimiter()
	start := time.Unix(1_000, 0)
	for i := 0; i < connectionBurst; i++ {
		if allowed, _ := limiter.AllowBoxConnection("box-1", start); !allowed {
			t.Fatalf("connection %d of initial burst was rejected", i+1)
		}
	}
	if allowed, code := limiter.AllowBoxConnection("box-1", start.Add(time.Second)); allowed || code != "RATE_LIMITED" {
		t.Fatalf("sixth connection = allowed %v, code %q", allowed, code)
	}
	for i := 0; i < connectionCircuitFailures-1; i++ {
		allowed, code := limiter.AllowBoxConnection("box-1", start.Add(2*time.Second))
		if allowed {
			t.Fatal("connection was allowed while bucket was empty")
		}
		if i == connectionCircuitFailures-2 && code != "CIRCUIT_OPEN" {
			t.Fatalf("circuit threshold response = %q", code)
		}
	}
	if allowed, code := limiter.AllowBoxConnection("box-1", start.Add(connectionCircuitTTL-time.Second)); allowed || code != "CIRCUIT_OPEN" {
		t.Fatalf("open circuit response = allowed %v, code %q", allowed, code)
	}
	if allowed, code := limiter.AllowBoxConnection("box-1", start.Add(connectionCircuitTTL+3*time.Second)); !allowed {
		t.Fatalf("connection after circuit TTL was rejected with %q", code)
	}
}

func TestMemoryResizeRequestsAreAcceptedAndQueuedPerBox(t *testing.T) {
	server := NewMemoryGrowthServer(MemoryGrowthServerConfig{Boxlite: &memoryGrowthRuntimeStub{}})
	runnerConn, guestConn := net.Pipe()
	defer runnerConn.Close()
	defer guestConn.Close()
	session := &guestSession{boxID: "box-1", conn: runnerConn}
	ctx := context.Background()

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

	if len(server.jobs) != 1 {
		t.Fatalf("scheduled worker tokens = %d, want 1", len(server.jobs))
	}
	session.resizeQueueMu.Lock()
	defer session.resizeQueueMu.Unlock()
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
	if session.queuedRequests != 4 {
		t.Fatalf("queued requests = %d, want 4", session.queuedRequests)
	}
}

func TestResizeAcknowledgementPrecedesFastCompletionResult(t *testing.T) {
	runtime := &memoryGrowthRuntimeStub{info: sdkboxlite.BoxInfo{MemoryMiB: 2048}}
	server := NewMemoryGrowthServer(MemoryGrowthServerConfig{Boxlite: runtime, Concurrency: 1})
	ctx, cancel := context.WithCancel(context.Background())
	server.workers.Add(1)
	go server.resizeWorker(ctx)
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
	job := resizeJob{
		ctx:     context.Background(),
		session: &guestSession{boxID: "box-1", memoryMiB: 4096},
		request: guestMessage{Type: "expand", RequestID: 1, BaseMemoryMiB: 1024, TargetMemoryMiB: 2048},
	}
	if response := server.processResize(job); !response.OK || runtime.target != 2048 || response.MemoryMiB != 2048 {
		t.Fatalf("growth after host shrink = %#v, target = %d", response, runtime.target)
	}
	if len(server.audit) != 1 || (<-server.audit).beforeMemoryMiB != 1024 {
		t.Fatal("growth audit did not use the live pre-resize allocation")
	}
	runtime.before = 2048
	job.request.RequestID++
	if response := server.processResize(job); !response.OK || len(server.audit) != 0 {
		t.Fatalf("replay = %#v, unexpected audit count = %d", response, len(server.audit))
	}
}

func TestMemoryShrinkAuditUsesEffectiveSize(t *testing.T) {
	runtime := &memoryGrowthRuntimeStub{used: 700 * 1024 * 1024}
	server := NewMemoryGrowthServer(MemoryGrowthServerConfig{Boxlite: runtime})
	server.auditResize(context.Background(), resizeAuditEvent{
		boxID: "box-1", operation: "shrink", requestIDs: []uint64{1, 2, 3},
		targetMemoryMiB: 1024, resultMemoryMiB: 2048, operationSucceeded: true,
	})
	if server.guard.Blocked("box-1", time.Now()) {
		t.Fatal("a safe shrink raised by the usage guard must not count as a mismatch")
	}
}

func TestResizeSessionOwnsSlotUntilAcceptedQueueDrains(t *testing.T) {
	runtime := &memoryGrowthRuntimeStub{before: 1024, info: sdkboxlite.BoxInfo{MemoryMiB: 2048}}
	server := NewMemoryGrowthServer(MemoryGrowthServerConfig{Boxlite: runtime, Authenticator: memoryGrowthAuthStub{}})
	host, guest := net.Pipe()
	defer guest.Close()
	done := make(chan struct{})
	go func() {
		defer close(done)
		server.serveGuest(context.Background(), host)
	}()
	for _, message := range []guestMessage{
		{Type: "hello", BoxID: "box-1", Token: testMemoryGrowthToken},
		{Type: "expand", BoxID: "box-1", RequestID: 1, BaseMemoryMiB: 1024, TargetMemoryMiB: 2048},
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
	if !server.sessionExists("box-1") || len(server.jobs) != 1 {
		t.Fatal("released the Box slot with accepted work outstanding")
	}
	server.processSessionResizeQueue(context.Background(), (<-server.jobs).session)
	if server.sessionExists("box-1") || runtime.calls != 1 {
		t.Fatalf("Box slot not released after draining, calls = %d", runtime.calls)
	}
}
