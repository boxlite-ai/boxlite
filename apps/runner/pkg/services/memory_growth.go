// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0-only

package services

import (
	"bufio"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"log/slog"
	"net"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	sdkboxlite "github.com/boxlite-ai/boxlite/sdks/go"
	blclient "github.com/boxlite-ai/runner/pkg/boxlite"
)

const (
	MemoryGrowthVsockPort          = 2697
	maxMemorySpecMiB               = 32 * 1024
	defaultResizeBatch             = 5
	blacklistTTL                   = time.Minute
	maxGuestMessageBytes           = 16 * 1024
	maxResizeBusyRetries           = 7
	maxPendingResizeRequestsPerBox = 16_384
	maxActiveGuestConnections      = 4096
	guestHelloTimeout              = 5 * time.Second
	connectionBurst                = 5
	connectionRefillInterval       = 12 * time.Second
	connectionCircuitWindow        = 10 * time.Second
	connectionCircuitFailures      = 5
	connectionCircuitTTL           = time.Minute
	defaultAuditQueueCapacity      = 4096
	minExpansionAuditUsage         = 0.40
	maxShrinkAuditUsage            = 0.50
	severeShrinkAuditUsage         = 0.60
)

const resizeDatabaseBusyMessage = "SQLite connection is busy; retry the same target"

var errResizeQueueFull = errors.New("Runner resize queue is full")
var errDuplicateResizeRequest = errors.New("resize request_id is not strictly increasing")

type MemoryGrowthServerConfig struct {
	Logger        *slog.Logger
	Boxlite       MemoryGrowthRuntime
	Authenticator MemoryGrowthAuthenticator
	Concurrency   int
	QueueCapacity int
}

type MemoryGrowthAuthenticator interface {
	VerifyMemoryGrowthToken(boxID, token string) bool
}

type MemoryGrowthRuntime interface {
	GrowMemoryBy(ctx context.Context, boxID string, deltaMiB int) (sdkboxlite.BoxInfo, error)
	ShrinkMemoryTo(ctx context.Context, boxID string, targetMiB int) (sdkboxlite.BoxInfo, error)
	RunningBoxMetrics(ctx context.Context, boxID string) (*sdkboxlite.BoxInfo, *sdkboxlite.BoxMetrics, error)
}

type MemoryGrowthServer struct {
	log                  *slog.Logger
	boxlite              MemoryGrowthRuntime
	authenticator        MemoryGrowthAuthenticator
	concurrency          int
	maxPendingPerSession int
	jobs                 chan resizeJob
	audit                chan resizeAuditEvent
	connectionLimiter    *connectionLimiter
	connectionSlots      chan struct{}
	listener             net.Listener
	cancel               context.CancelFunc
	sessionsMu           sync.Mutex
	sessions             map[string]*guestSession
	guard                *resizeGuard
	workers              sync.WaitGroup
	nextSlotID           atomic.Uint64
}

type guestMessage struct {
	Type            string `json:"type"`
	BoxID           string `json:"box_id"`
	RequestID       uint64 `json:"request_id"`
	DeltaMiB        int    `json:"delta_mib"`
	TargetMemoryMiB int    `json:"target_memory_mib"`
	BaseMemoryMiB   uint32 `json:"base_memory_mib"`
	Token           string `json:"token,omitempty"`
	receivedAt      time.Time
}

type guestResponse struct {
	Type      string `json:"type"`
	RequestID uint64 `json:"request_id,omitempty"`
	OK        bool   `json:"ok"`
	ErrorCode string `json:"error_code,omitempty"`
	Error     string `json:"error,omitempty"`
	MemoryMiB int    `json:"memory_mib,omitempty"`
}

type guestSession struct {
	boxID     string
	slotID    uint64
	conn      net.Conn
	mu        sync.Mutex
	resizeMu  sync.Mutex
	memoryMiB uint32

	resizeQueueMu      sync.Mutex
	resizeQueue        []resizeBatch
	queuedRequests     int
	resizeWorkerQueued bool
	lastRequestID      uint64
}

type resizeBatch struct {
	operation       string
	requests        []guestMessage
	targetMemoryMiB int
}

type resizeJob struct {
	ctx          context.Context
	session      *guestSession
	request      guestMessage
	requestIDs   []uint64
	drainSession bool
}

type resizeAuditEvent struct {
	boxID              string
	slotID             uint64
	requestIDs         []uint64
	operation          string
	deltaMiB           int
	targetMemoryMiB    int
	beforeMemoryMiB    int
	resultMemoryMiB    int
	errorCode          string
	operationSucceeded bool
}

func NewMemoryGrowthServer(config MemoryGrowthServerConfig) *MemoryGrowthServer {
	logger := config.Logger
	if logger == nil {
		logger = slog.Default()
	}
	concurrency := config.Concurrency
	if concurrency <= 0 {
		concurrency = defaultResizeBatch
	}
	queueCapacity := config.QueueCapacity
	if queueCapacity <= 0 {
		queueCapacity = concurrency * 32
	}
	authenticator := config.Authenticator
	if authenticator == nil {
		authenticator, _ = config.Boxlite.(MemoryGrowthAuthenticator)
	}
	return &MemoryGrowthServer{
		log:                  logger.With("component", "memory_growth_server"),
		boxlite:              config.Boxlite,
		authenticator:        authenticator,
		concurrency:          concurrency,
		maxPendingPerSession: max(queueCapacity, maxPendingResizeRequestsPerBox),
		jobs:                 make(chan resizeJob, queueCapacity),
		audit:                make(chan resizeAuditEvent, defaultAuditQueueCapacity),
		connectionLimiter:    newConnectionLimiter(),
		connectionSlots:      make(chan struct{}, maxActiveGuestConnections),
		sessions:             make(map[string]*guestSession),
		guard:                newResizeGuard(blacklistTTL),
	}
}

// Start binds the host Unix endpoint that the VMM exposes as guest VSOCK port
// 2697, then starts the batch workers. Guest connections are accepted
// independently; resize requests share a global worker pool and each Box's
// accepted requests are drained in order by one worker at a time.
func (s *MemoryGrowthServer) Start(parent context.Context) error {
	listener, err := listenMemoryGrowthEndpoint()
	if errors.Is(err, errVsockUnavailable) {
		s.log.Info("Guest memory growth VSOCK bridge is unavailable on this platform")
		return nil
	}
	if err != nil {
		return fmt.Errorf("listen for guest memory growth VSOCK bridge on port %d: %w", MemoryGrowthVsockPort, err)
	}
	if s.authenticator == nil {
		_ = listener.Close()
		return errors.New("Guest memory resize session authenticator is required")
	}
	s.listener = listener
	ctx, cancel := context.WithCancel(parent)
	s.cancel = cancel
	for i := 0; i < s.concurrency; i++ {
		s.workers.Add(1)
		go s.resizeWorker(ctx)
	}
	s.workers.Add(1)
	go s.auditWorker(ctx)
	go s.acceptLoop(ctx)
	s.log.Info("Guest memory growth VSOCK bridge started", "port", MemoryGrowthVsockPort, "batch", s.concurrency)
	return nil
}

func (s *MemoryGrowthServer) Stop() {
	if s.cancel != nil {
		s.cancel()
	}
	if s.listener != nil {
		_ = s.listener.Close()
	}
	s.sessionsMu.Lock()
	for _, session := range s.sessions {
		_ = session.conn.Close()
	}
	s.sessionsMu.Unlock()
	s.workers.Wait()
}

func (s *MemoryGrowthServer) acceptLoop(ctx context.Context) {
	for {
		conn, err := s.listener.Accept()
		if err != nil {
			if ctx.Err() == nil {
				s.log.ErrorContext(ctx, "Guest memory growth VSOCK accept failed", "error", err)
			}
			return
		}
		if !s.connectionLimiter.AllowHandshake(time.Now()) {
			_ = conn.Close()
			continue
		}
		select {
		case s.connectionSlots <- struct{}{}:
			go func() {
				defer func() { <-s.connectionSlots }()
				s.serveGuest(ctx, conn)
			}()
		default:
			_ = conn.Close()
		}
	}
}

func (s *MemoryGrowthServer) serveGuest(ctx context.Context, conn net.Conn) {
	_ = conn.SetReadDeadline(time.Now().Add(guestHelloTimeout))
	scanner := bufio.NewScanner(conn)
	scanner.Buffer(make([]byte, 1024), maxGuestMessageBytes)
	if !scanner.Scan() {
		_ = conn.Close()
		return
	}
	var hello guestMessage
	helloBytes := scanner.Bytes()
	if err := json.Unmarshal(helloBytes, &hello); err != nil || hello.Type != "hello" || strings.TrimSpace(hello.BoxID) == "" || len(hello.BoxID) > 256 || len(hello.Token) != 64 {
		s.log.WarnContext(ctx, "Rejected malformed Guest memory resize hello", "type", hello.Type, "boxIDLength", len(hello.BoxID), "tokenLength", len(hello.Token), "messageBytes", len(helloBytes))
		_ = writeGuestResponse(conn, nil, guestResponse{Type: "hello_ack", ErrorCode: "INVALID_HELLO", Error: "first message must identify the Box"})
		_ = conn.Close()
		return
	}
	if s.authenticator == nil || !s.authenticator.VerifyMemoryGrowthToken(hello.BoxID, hello.Token) {
		_ = writeGuestResponse(conn, nil, guestResponse{Type: "hello_ack", ErrorCode: "AUTH_FAILED", Error: "Runner could not authenticate this Box session"})
		_ = conn.Close()
		return
	}
	_ = conn.SetReadDeadline(time.Time{})
	if s.guard.Blocked(hello.BoxID, time.Now()) {
		_ = writeGuestResponse(conn, nil, guestResponse{Type: "hello_ack", ErrorCode: "BLACKLISTED", Error: "Box is temporarily blocked from memory resize"})
		_ = conn.Close()
		return
	}
	if allowed, code := s.connectionLimiter.AllowBoxConnection(hello.BoxID, time.Now()); !allowed {
		_ = writeGuestResponse(conn, nil, guestResponse{Type: "hello_ack", ErrorCode: code, Error: "Box VSOCK connection rate limit exceeded"})
		_ = conn.Close()
		return
	}
	if s.sessionExists(hello.BoxID) {
		_ = writeGuestResponse(conn, nil, guestResponse{Type: "hello_ack", ErrorCode: "SESSION_EXISTS", Error: "a guest session already exists for this Box"})
		_ = conn.Close()
		return
	}

	session := &guestSession{boxID: hello.BoxID, slotID: s.nextSlotID.Add(1), conn: conn}
	s.sessionsMu.Lock()
	if _, exists := s.sessions[hello.BoxID]; exists {
		s.sessionsMu.Unlock()
		_ = writeGuestResponse(conn, session, guestResponse{Type: "hello_ack", ErrorCode: "SESSION_EXISTS", Error: "a guest session already exists for this Box"})
		_ = conn.Close()
		return
	}
	s.sessions[hello.BoxID] = session
	s.sessionsMu.Unlock()
	s.log.InfoContext(ctx, "Guest memory resize session connected", "boxId", hello.BoxID, "slotId", session.slotID)
	defer func() {
		s.sessionsMu.Lock()
		if current := s.sessions[hello.BoxID]; current == session && current.slotID == session.slotID {
			delete(s.sessions, hello.BoxID)
		}
		s.sessionsMu.Unlock()
		_ = conn.Close()
	}()
	if info, _, err := s.boxlite.RunningBoxMetrics(ctx, hello.BoxID); err == nil && info != nil && info.MemoryMiB > 0 {
		session.memoryMiB = uint32(info.MemoryMiB)
	} else if err != nil {
		s.log.WarnContext(ctx, "Could not initialize Host memory baseline for Guest session", "boxId", hello.BoxID, "slotId", session.slotID, "error", err)
	}
	if err := writeGuestResponse(conn, session, guestResponse{Type: "hello_ack", OK: true}); err != nil {
		return
	}

	for scanner.Scan() {
		var request guestMessage
		if err := json.Unmarshal(scanner.Bytes(), &request); err != nil || (request.Type != "expand" && request.Type != "shrink") || request.RequestID == 0 || request.Token != "" {
			_ = writeGuestResponse(conn, session, guestResponse{Type: "result", ErrorCode: "INVALID_REQUEST", Error: "expected a valid expand or shrink request"})
			return
		}
		request.receivedAt = time.Now()
		if request.BoxID != session.boxID {
			_ = writeGuestResponse(conn, session, guestResponse{Type: "result", RequestID: request.RequestID, ErrorCode: "BOX_ID_MISMATCH", Error: "message Box ID does not match the authenticated connection"})
			return
		}
		if request.Type == "expand" && request.TargetMemoryMiB <= 0 && request.DeltaMiB <= 0 {
			_ = writeGuestResponse(conn, session, guestResponse{Type: "result", RequestID: request.RequestID, ErrorCode: "INVALID_TARGET", Error: "target_memory_mib or delta_mib must be positive"})
			continue
		}
		if request.Type == "shrink" && request.TargetMemoryMiB <= 0 {
			_ = writeGuestResponse(conn, session, guestResponse{Type: "result", ErrorCode: "INVALID_TARGET", Error: "target_memory_mib must be positive"})
			continue
		}
		if request.BaseMemoryMiB == 0 || request.BaseMemoryMiB > maxMemorySpecMiB {
			_ = writeGuestResponse(conn, session, guestResponse{Type: "result", RequestID: request.RequestID, ErrorCode: "INVALID_BASE", Error: "base_memory_mib must be within the supported Box memory range"})
			return
		}
		if request.Type == "shrink" && request.TargetMemoryMiB > maxMemorySpecMiB {
			_ = writeGuestResponse(conn, session, guestResponse{Type: "result", RequestID: request.RequestID, ErrorCode: "INVALID_TARGET", Error: "target_memory_mib exceeds the supported Box memory range"})
			return
		}
		if request.Type == "expand" && request.TargetMemoryMiB > maxMemorySpecMiB {
			_ = writeGuestResponse(conn, session, guestResponse{Type: "result", RequestID: request.RequestID, ErrorCode: "INVALID_TARGET", Error: "target_memory_mib exceeds the supported Box memory range"})
			return
		}
		if s.guard.Blocked(session.boxID, time.Now()) {
			_ = writeGuestResponse(conn, session, guestResponse{Type: "result", RequestID: request.RequestID, ErrorCode: "BLACKLISTED", Error: "Box is temporarily blocked from memory resize"})
			return
		}
		s.log.DebugContext(ctx, "Guest memory resize request received", "boxId", session.boxID, "slotId", session.slotID, "requestId", request.RequestID, "type", request.Type, "deltaMiB", request.DeltaMiB, "targetMemoryMiB", request.TargetMemoryMiB)
		if err := s.acceptResize(ctx, session, request); err != nil {
			if errors.Is(err, errDuplicateResizeRequest) {
				_ = writeGuestResponse(conn, session, guestResponse{Type: "result", RequestID: request.RequestID, ErrorCode: "DUPLICATE_REQUEST", Error: err.Error()})
				continue
			}
			if !errors.Is(err, errResizeQueueFull) {
				return
			}
			response := guestResponse{
				Type:      "result",
				RequestID: request.RequestID,
				ErrorCode: "QUEUE_FULL",
				Error:     err.Error(),
			}
			if writeErr := writeGuestResponse(conn, session, response); writeErr != nil {
				return
			}
		}
	}
	if err := scanner.Err(); err != nil && ctx.Err() == nil && !errors.Is(err, io.EOF) {
		s.log.WarnContext(ctx, "Guest memory growth session ended", "boxId", hello.BoxID, "error", err)
	}
}

func (s *MemoryGrowthServer) sessionExists(boxID string) bool {
	s.sessionsMu.Lock()
	defer s.sessionsMu.Unlock()
	return s.sessions[boxID] != nil
}

type connectionBucket struct {
	tokens       float64
	lastRefill   time.Time
	blockedUntil time.Time
	denials      []time.Time
}

type connectionLimiter struct {
	mu           sync.Mutex
	globalTokens float64
	globalRefill time.Time
	boxes        map[string]*connectionBucket
}

func newConnectionLimiter() *connectionLimiter {
	now := time.Now()
	return &connectionLimiter{
		globalTokens: 64,
		globalRefill: now,
		boxes:        make(map[string]*connectionBucket),
	}
}

// AllowHandshake bounds unauthenticated work before a Box identity is trusted.
func (l *connectionLimiter) AllowHandshake(now time.Time) bool {
	l.mu.Lock()
	defer l.mu.Unlock()
	if elapsed := now.Sub(l.globalRefill).Seconds(); elapsed > 0 {
		l.globalTokens = min(64, l.globalTokens+elapsed*10)
		l.globalRefill = now
	}
	if l.globalTokens < 1 {
		return false
	}
	l.globalTokens--
	return true
}

// AllowBoxConnection permits five authenticated connection attempts per
// minute, then opens a one-minute circuit after five rapid denied attempts.
func (l *connectionLimiter) AllowBoxConnection(boxID string, now time.Time) (bool, string) {
	l.mu.Lock()
	defer l.mu.Unlock()
	bucket := l.boxes[boxID]
	if bucket == nil {
		bucket = &connectionBucket{tokens: connectionBurst, lastRefill: now}
		l.boxes[boxID] = bucket
	}
	if now.Before(bucket.blockedUntil) {
		return false, "CIRCUIT_OPEN"
	}
	if !bucket.blockedUntil.IsZero() {
		bucket.blockedUntil = time.Time{}
		bucket.denials = nil
	}
	if elapsed := now.Sub(bucket.lastRefill).Seconds(); elapsed > 0 {
		bucket.tokens = min(float64(connectionBurst), bucket.tokens+elapsed/connectionRefillInterval.Seconds())
		bucket.lastRefill = now
	}
	if bucket.tokens >= 1 {
		bucket.tokens--
		bucket.denials = nil
		return true, ""
	}

	cutoff := now.Add(-connectionCircuitWindow)
	kept := bucket.denials[:0]
	for _, denial := range bucket.denials {
		if !denial.Before(cutoff) {
			kept = append(kept, denial)
		}
	}
	bucket.denials = append(kept, now)
	if len(bucket.denials) >= connectionCircuitFailures {
		bucket.blockedUntil = now.Add(connectionCircuitTTL)
		bucket.denials = nil
		return false, "CIRCUIT_OPEN"
	}
	return false, "RATE_LIMITED"
}

func (s *MemoryGrowthServer) resizeWorker(ctx context.Context) {
	defer s.workers.Done()
	for {
		select {
		case job := <-s.jobs:
			if job.drainSession {
				s.processSessionResizeQueue(ctx, job.session)
				continue
			}
			response := s.processResize(job)
			if err := writeGuestResponse(job.session.conn, job.session, response); err != nil {
				s.log.DebugContext(ctx, "Could not return guest resize response", "boxId", job.session.boxID, "error", err)
			}
		case <-ctx.Done():
			return
		}
	}
}

// acceptResize queues a request and sends an acceptance response before a
// worker can take it. Adjacent shrinks share the lowest absolute target.
// Growth requests stay ordered; absolute targets make retries idempotent and
// let the worker skip requests already satisfied by an earlier resize.
func (s *MemoryGrowthServer) acceptResize(ctx context.Context, session *guestSession, request guestMessage) error {
	acceptStartedAt := time.Now()
	// Hold the response lock before making the job visible to a worker. The
	// VMM operation can finish quickly, so without this lock its result could
	// race ahead of the accepted acknowledgement on the same connection.
	session.mu.Lock()
	defer session.mu.Unlock()
	session.resizeQueueMu.Lock()
	defer session.resizeQueueMu.Unlock()
	if request.RequestID <= session.lastRequestID {
		return errDuplicateResizeRequest
	}

	if session.queuedRequests >= s.maxPendingPerSession {
		return fmt.Errorf("%w: too many pending memory resize requests for this Box", errResizeQueueFull)
	}

	mergedShrink := request.Type == "shrink" && len(session.resizeQueue) > 0 &&
		session.resizeQueue[len(session.resizeQueue)-1].operation == "shrink"
	mergedExpansionTarget := request.Type == "expand" && request.TargetMemoryMiB > 0 && len(session.resizeQueue) > 0 &&
		session.resizeQueue[len(session.resizeQueue)-1].operation == "expand" &&
		len(session.resizeQueue[len(session.resizeQueue)-1].requests) > 0 &&
		session.resizeQueue[len(session.resizeQueue)-1].requests[0].TargetMemoryMiB > 0
	mergedBatch := mergedShrink || mergedExpansionTarget
	previousTarget := 0
	if mergedBatch {
		batch := &session.resizeQueue[len(session.resizeQueue)-1]
		previousTarget = batch.targetMemoryMiB
		if mergedShrink {
			batch.targetMemoryMiB = min(batch.targetMemoryMiB, request.TargetMemoryMiB)
		} else {
			batch.targetMemoryMiB = max(batch.targetMemoryMiB, request.TargetMemoryMiB)
		}
		batch.requests = append(batch.requests, request)
	} else {
		session.resizeQueue = append(session.resizeQueue, resizeBatch{
			operation:       request.Type,
			requests:        []guestMessage{request},
			targetMemoryMiB: request.TargetMemoryMiB,
		})
	}
	session.queuedRequests++

	if !session.resizeWorkerQueued {
		select {
		case s.jobs <- resizeJob{ctx: ctx, session: session, drainSession: true}:
			session.resizeWorkerQueued = true
		default:
			session.queuedRequests--
			if mergedBatch {
				batch := &session.resizeQueue[len(session.resizeQueue)-1]
				batch.targetMemoryMiB = previousTarget
				batch.requests = batch.requests[:len(batch.requests)-1]
			} else {
				session.resizeQueue = session.resizeQueue[:len(session.resizeQueue)-1]
			}
			return errResizeQueueFull
		}
	}
	session.lastRequestID = request.RequestID
	responseWriteStartedAt := time.Now()
	err := json.NewEncoder(session.conn).Encode(guestResponse{
		Type:      "accepted",
		RequestID: request.RequestID,
		OK:        true,
	})
	if !request.receivedAt.IsZero() {
		s.log.DebugContext(ctx, "Guest memory resize request accepted",
			"boxId", session.boxID,
			"slotId", session.slotID,
			"requestId", request.RequestID,
			"receive_to_accepted_ms", responseWriteStartedAt.Sub(request.receivedAt).Milliseconds(),
			"accept_queue_and_lock_ms", responseWriteStartedAt.Sub(acceptStartedAt).Milliseconds(),
			"accepted_response_write_ms", time.Since(responseWriteStartedAt).Milliseconds(),
		)
	}
	return err
}

func (s *MemoryGrowthServer) processSessionResizeQueue(ctx context.Context, session *guestSession) {
	session.resizeMu.Lock()
	defer session.resizeMu.Unlock()

	for {
		batch, ok := session.takeResizeBatch()
		if !ok {
			return
		}
		batchStartedAt := time.Now()
		batchIDs := make([]uint64, 0, len(batch.requests))
		for _, request := range batch.requests {
			batchIDs = append(batchIDs, request.RequestID)
		}
		firstRequest := batch.requests[0]
		lastRequest := batch.requests[len(batch.requests)-1]
		if !firstRequest.receivedAt.IsZero() && !lastRequest.receivedAt.IsZero() {
			s.log.DebugContext(ctx, "Guest memory resize batch dequeued",
				"boxId", session.boxID,
				"slotId", session.slotID,
				"requestIds", batchIDs,
				"batchSize", len(batch.requests),
				"first_request_queue_wait_ms", batchStartedAt.Sub(firstRequest.receivedAt).Milliseconds(),
				"last_request_queue_wait_ms", batchStartedAt.Sub(lastRequest.receivedAt).Milliseconds(),
			)
		}

		mergeAbsoluteTargets := batch.operation == "shrink" ||
			(batch.operation == "expand" && len(batch.requests) > 0 && batch.requests[0].TargetMemoryMiB > 0)
		if mergeAbsoluteTargets {
			request := batch.requests[0]
			request.TargetMemoryMiB = batch.targetMemoryMiB
			requestIDs := make([]uint64, 0, len(batch.requests))
			for _, original := range batch.requests {
				requestIDs = append(requestIDs, original.RequestID)
			}
			response := s.processResizeLocked(resizeJob{ctx: ctx, session: session, request: request, requestIDs: requestIDs})
			for _, original := range batch.requests {
				response.RequestID = original.RequestID
				responseWriteStartedAt := time.Now()
				err := writeGuestResponse(session.conn, session, response)
				if !original.receivedAt.IsZero() {
					s.log.DebugContext(ctx, "Runner wrote Guest resize result",
						"boxId", session.boxID,
						"slotId", session.slotID,
						"requestId", original.RequestID,
						"operation", batch.operation,
						"resultMemoryMiB", response.MemoryMiB,
						"receive_to_result_write_ms", responseWriteStartedAt.Sub(original.receivedAt).Milliseconds(),
						"result_response_write_ms", time.Since(responseWriteStartedAt).Milliseconds(),
					)
				}
				if err != nil {
					s.log.DebugContext(ctx, "Could not return guest resize response", "boxId", session.boxID, "error", err)
				}
			}
			continue
		}

		for _, request := range batch.requests {
			response := s.processResizeLocked(resizeJob{ctx: ctx, session: session, request: request, requestIDs: []uint64{request.RequestID}})
			responseWriteStartedAt := time.Now()
			err := writeGuestResponse(session.conn, session, response)
			if !request.receivedAt.IsZero() {
				s.log.DebugContext(ctx, "Runner wrote Guest resize result",
					"boxId", session.boxID,
					"slotId", session.slotID,
					"requestId", request.RequestID,
					"operation", batch.operation,
					"resultMemoryMiB", response.MemoryMiB,
					"receive_to_result_write_ms", responseWriteStartedAt.Sub(request.receivedAt).Milliseconds(),
					"result_response_write_ms", time.Since(responseWriteStartedAt).Milliseconds(),
				)
			}
			if err != nil {
				s.log.DebugContext(ctx, "Could not return guest resize response", "boxId", session.boxID, "error", err)
			}
		}
	}
}

func (session *guestSession) takeResizeBatch() (resizeBatch, bool) {
	session.resizeQueueMu.Lock()
	defer session.resizeQueueMu.Unlock()
	if len(session.resizeQueue) == 0 {
		session.resizeWorkerQueued = false
		return resizeBatch{}, false
	}
	batch := session.resizeQueue[0]
	session.resizeQueue[0] = resizeBatch{}
	session.resizeQueue = session.resizeQueue[1:]
	session.queuedRequests -= len(batch.requests)
	return batch, true
}

func (s *MemoryGrowthServer) processResize(job resizeJob) guestResponse {
	boxID := job.session.boxID
	operation := job.request.Type
	if operation == "" {
		operation = "expand"
	}
	job.request.Type = operation
	if err := job.ctx.Err(); err != nil {
		return guestResponse{Type: "result", RequestID: job.request.RequestID, ErrorCode: "CANCELED", Error: err.Error()}
	}
	if s.guard.Blocked(boxID, time.Now()) {
		return guestResponse{Type: "result", RequestID: job.request.RequestID, ErrorCode: "BLACKLISTED", Error: "Box is temporarily blocked from memory resize"}
	}
	job.session.resizeMu.Lock()
	defer job.session.resizeMu.Unlock()
	return s.processResizeLocked(job)
}

func (s *MemoryGrowthServer) processResizeLocked(job resizeJob) guestResponse {
	boxID := job.session.boxID
	operation := job.request.Type
	if operation == "" {
		operation = "expand"
	}
	job.request.Type = operation
	if err := job.ctx.Err(); err != nil {
		return guestResponse{Type: "result", RequestID: job.request.RequestID, ErrorCode: "CANCELED", Error: err.Error()}
	}
	if s.guard.Blocked(boxID, time.Now()) {
		return guestResponse{Type: "result", RequestID: job.request.RequestID, ErrorCode: "BLACKLISTED", Error: "Box is temporarily blocked from memory resize"}
	}
	beforeMemoryMiB := int(job.session.memoryMiB)
	if beforeMemoryMiB == 0 && job.request.BaseMemoryMiB > 0 {
		beforeMemoryMiB = int(job.request.BaseMemoryMiB)
	}
	if job.request.BaseMemoryMiB > 0 {
		if operation == "expand" && job.session.memoryMiB == 0 {
			job.session.memoryMiB = job.request.BaseMemoryMiB
		}
		// Absolute expansion targets remain useful even when their base sample
		// is stale: Runner applies the target against its current session size.
		// Keep stale-base suppression for legacy delta requests and for shrinks.
		staleLegacyExpansion := operation == "expand" && job.request.TargetMemoryMiB == 0
		if job.session.memoryMiB > 0 && job.request.BaseMemoryMiB < job.session.memoryMiB &&
			(operation == "shrink" || staleLegacyExpansion) {
			s.log.DebugContext(job.ctx, "Skipping stale Guest memory resize request", "boxId", boxID, "requestId", job.request.RequestID, "baseMemoryMiB", job.request.BaseMemoryMiB, "currentMemoryMiB", job.session.memoryMiB)
			return guestResponse{
				Type:      "result",
				RequestID: job.request.RequestID,
				OK:        true,
				MemoryMiB: int(job.session.memoryMiB),
			}
		}
	}
	if operation == "shrink" {
		info, err := s.shrinkMemoryWithRetry(job.ctx, boxID, job.request.TargetMemoryMiB)
		if err != nil {
			code := "RESIZE_FAILED"
			if errors.Is(err, blclient.ErrMemoryUsageTooHighForShrink) {
				code = "USAGE_TOO_HIGH"
			}
			s.enqueueResizeAudit(job, beforeMemoryMiB, info.MemoryMiB, code, false)
			return guestResponse{Type: "result", RequestID: job.request.RequestID, ErrorCode: code, Error: err.Error()}
		}
		if info.MemoryMiB > 0 && uint64(info.MemoryMiB) <= uint64(^uint32(0)) {
			job.session.memoryMiB = uint32(info.MemoryMiB)
		}
		s.log.DebugContext(job.ctx, "Guest memory shrink completed", "boxId", boxID, "requestId", job.request.RequestID, "baseMemoryMiB", job.request.BaseMemoryMiB, "targetMemoryMiB", job.request.TargetMemoryMiB, "memoryMiB", info.MemoryMiB)
		s.enqueueResizeAudit(job, beforeMemoryMiB, info.MemoryMiB, "", true)
		return guestResponse{Type: "result", RequestID: job.request.RequestID, OK: true, MemoryMiB: info.MemoryMiB}
	}
	if job.request.TargetMemoryMiB > 0 {
		currentMemoryMiB := int(job.session.memoryMiB)
		targetMemoryMiB := job.request.TargetMemoryMiB
		if targetMemoryMiB <= currentMemoryMiB {
			return guestResponse{
				Type:      "result",
				RequestID: job.request.RequestID,
				OK:        true,
				MemoryMiB: currentMemoryMiB,
			}
		}
		deltaMiB := targetMemoryMiB - currentMemoryMiB
		job.request.TargetMemoryMiB = targetMemoryMiB
		job.request.DeltaMiB = deltaMiB
		vmmStartedAt := time.Now()
		s.log.DebugContext(job.ctx, "Runner started BoxLite memory growth",
			"boxId", boxID,
			"slotId", job.session.slotID,
			"requestIds", job.requestIDs,
			"beforeMemoryMiB", currentMemoryMiB,
			"targetMemoryMiB", targetMemoryMiB,
			"deltaMiB", deltaMiB,
		)
		info, err := s.growMemoryWithRetry(job.ctx, boxID, deltaMiB)
		vmmDurationMs := time.Since(vmmStartedAt).Milliseconds()
		s.log.DebugContext(job.ctx, "Runner BoxLite memory growth call completed",
			"boxId", boxID,
			"slotId", job.session.slotID,
			"requestIds", job.requestIDs,
			"duration_ms", vmmDurationMs,
			"success", err == nil,
			"resultMemoryMiB", info.MemoryMiB,
		)
		if err != nil {
			code := "RESIZE_FAILED"
			if errors.Is(err, blclient.ErrMemoryCapacityReached) {
				code = "CAPACITY_REACHED"
			}
			s.enqueueResizeAudit(job, beforeMemoryMiB, info.MemoryMiB, code, false)
			return guestResponse{Type: "result", RequestID: job.request.RequestID, ErrorCode: code, Error: err.Error()}
		}
		if info.MemoryMiB > 0 && uint64(info.MemoryMiB) <= uint64(^uint32(0)) {
			job.session.memoryMiB = uint32(info.MemoryMiB)
		}
		s.log.DebugContext(job.ctx, "Guest memory growth completed", "boxId", boxID, "requestId", job.request.RequestID, "baseMemoryMiB", job.request.BaseMemoryMiB, "targetMemoryMiB", targetMemoryMiB, "deltaMiB", deltaMiB, "memoryMiB", info.MemoryMiB)
		s.enqueueResizeAudit(job, beforeMemoryMiB, info.MemoryMiB, "", true)
		return guestResponse{
			Type:      "result",
			RequestID: job.request.RequestID,
			OK:        true,
			MemoryMiB: info.MemoryMiB,
		}
	}

	deltaMiB := job.request.DeltaMiB
	remainingMemoryMiB := maxMemorySpecMiB - beforeMemoryMiB
	if remainingMemoryMiB <= 0 {
		return guestResponse{Type: "result", RequestID: job.request.RequestID, OK: true, MemoryMiB: beforeMemoryMiB}
	}
	if deltaMiB > remainingMemoryMiB {
		deltaMiB = remainingMemoryMiB
	}
	info, err := s.growMemoryWithRetry(job.ctx, boxID, deltaMiB)
	if err != nil {
		code := "RESIZE_FAILED"
		if errors.Is(err, blclient.ErrMemoryCapacityReached) {
			code = "CAPACITY_REACHED"
		}
		s.enqueueResizeAudit(job, beforeMemoryMiB, info.MemoryMiB, code, false)
		return guestResponse{Type: "result", RequestID: job.request.RequestID, ErrorCode: code, Error: err.Error()}
	}
	if info.MemoryMiB > 0 && uint64(info.MemoryMiB) <= uint64(^uint32(0)) {
		job.session.memoryMiB = uint32(info.MemoryMiB)
	}
	s.log.DebugContext(job.ctx, "Guest memory growth completed", "boxId", boxID, "requestId", job.request.RequestID, "baseMemoryMiB", job.request.BaseMemoryMiB, "memoryMiB", info.MemoryMiB)
	s.enqueueResizeAudit(job, beforeMemoryMiB, info.MemoryMiB, "", true)

	return guestResponse{
		Type:      "result",
		RequestID: job.request.RequestID,
		OK:        true,
		MemoryMiB: info.MemoryMiB,
	}
}

func (s *MemoryGrowthServer) enqueueResizeAudit(job resizeJob, beforeMemoryMiB, resultMemoryMiB int, errorCode string, succeeded bool) {
	requestIDs := job.requestIDs
	if len(requestIDs) == 0 {
		requestIDs = []uint64{job.request.RequestID}
	}
	event := resizeAuditEvent{
		boxID:              job.session.boxID,
		slotID:             job.session.slotID,
		requestIDs:         append([]uint64(nil), requestIDs...),
		operation:          job.request.Type,
		deltaMiB:           job.request.DeltaMiB,
		targetMemoryMiB:    job.request.TargetMemoryMiB,
		beforeMemoryMiB:    beforeMemoryMiB,
		resultMemoryMiB:    resultMemoryMiB,
		errorCode:          errorCode,
		operationSucceeded: succeeded,
	}
	select {
	case s.audit <- event:
	default:
		// The resize already completed. If audit is saturated, block future
		// operations rather than silently losing evidence or delaying Guest.
		s.guard.BlockForAuditOverflow(event.boxID, time.Now())
		s.log.Error("Guest memory resize audit queue overflow; Box temporarily blocked", "boxId", event.boxID, "slotId", event.slotID)
	}
}

func (s *MemoryGrowthServer) shrinkMemoryWithRetry(ctx context.Context, boxID string, targetMiB int) (sdkboxlite.BoxInfo, error) {
	var info sdkboxlite.BoxInfo
	var err error
	backoff := 25 * time.Millisecond
	for attempt := 0; attempt <= maxResizeBusyRetries; attempt++ {
		info, err = s.boxlite.ShrinkMemoryTo(ctx, boxID, targetMiB)
		if err == nil || errors.Is(err, blclient.ErrMemoryUsageTooHighForShrink) || !strings.Contains(err.Error(), resizeDatabaseBusyMessage) || attempt == maxResizeBusyRetries {
			return info, err
		}
		timer := time.NewTimer(backoff)
		select {
		case <-ctx.Done():
			timer.Stop()
			return sdkboxlite.BoxInfo{}, ctx.Err()
		case <-timer.C:
		}
		backoff = min(backoff*2, 400*time.Millisecond)
	}
	return info, err
}

func (s *MemoryGrowthServer) growMemoryWithRetry(ctx context.Context, boxID string, deltaMiB int) (sdkboxlite.BoxInfo, error) {
	var info sdkboxlite.BoxInfo
	var err error
	backoff := 25 * time.Millisecond
	for attempt := 0; attempt <= maxResizeBusyRetries; attempt++ {
		info, err = s.boxlite.GrowMemoryBy(ctx, boxID, deltaMiB)
		if err == nil || !strings.Contains(err.Error(), resizeDatabaseBusyMessage) || attempt == maxResizeBusyRetries {
			return info, err
		}
		timer := time.NewTimer(backoff)
		select {
		case <-ctx.Done():
			timer.Stop()
			return sdkboxlite.BoxInfo{}, ctx.Err()
		case <-timer.C:
		}
		backoff = min(backoff*2, 400*time.Millisecond)
	}
	return info, err
}

func writeGuestResponse(conn net.Conn, session *guestSession, response guestResponse) error {
	if session != nil {
		session.mu.Lock()
		defer session.mu.Unlock()
	}
	return json.NewEncoder(conn).Encode(response)
}

func (s *MemoryGrowthServer) auditWorker(ctx context.Context) {
	defer s.workers.Done()
	cleanup := time.NewTicker(10 * time.Second)
	defer cleanup.Stop()
	for {
		select {
		case event := <-s.audit:
			s.auditResize(ctx, event)
		case now := <-cleanup.C:
			s.guard.PruneExpired(now)
		case <-ctx.Done():
			return
		}
	}
}

func (s *MemoryGrowthServer) auditResize(ctx context.Context, event resizeAuditEvent) {
	info, metrics, err := s.boxlite.RunningBoxMetrics(ctx, event.boxID)
	if err != nil || info == nil || metrics == nil || info.MemoryMiB <= 0 {
		if err != nil {
			s.log.WarnContext(ctx, "Could not audit completed Guest memory resize", "boxId", event.boxID, "slotId", event.slotID, "requestIds", event.requestIDs, "error", err)
		}
		return
	}
	denominatorMiB := info.MemoryMiB
	if event.operation == "expand" && event.beforeMemoryMiB > 0 {
		// Use the pre-operation capacity. Using the new total after growth would
		// make a healthy expansion look like low utilization by construction.
		denominatorMiB = event.beforeMemoryMiB
	}
	usage := float64(metrics.MemoryBytes) / float64(denominatorMiB*1024*1024)
	mismatch := false
	switch event.operation {
	case "expand":
		mismatch = event.operationSucceeded && usage < minExpansionAuditUsage
	case "shrink":
		if event.operationSucceeded && event.targetMemoryMiB > 0 {
			mismatch = float64(metrics.MemoryBytes)/float64(event.targetMemoryMiB*1024*1024) > maxShrinkAuditUsage
		} else if event.errorCode == "USAGE_TOO_HIGH" {
			mismatch = usage > severeShrinkAuditUsage
		}
	}
	blacklisted := false
	if mismatch {
		for range event.requestIDs {
			if s.guard.ObserveMismatch(event.boxID, true, time.Now()) {
				blacklisted = true
				break
			}
		}
	} else {
		s.guard.ObserveMismatch(event.boxID, false, time.Now())
	}
	if blacklisted {
		s.log.WarnContext(ctx, "Temporarily blacklisted Box after repeated unexpected memory resize behavior", "boxId", event.boxID, "slotId", event.slotID, "requestIds", event.requestIDs, "operation", event.operation, "usagePercent", usage*100, "ttl", blacklistTTL)
		return
	}
	s.log.DebugContext(ctx, "Audited completed Guest memory resize", "boxId", event.boxID, "slotId", event.slotID, "requestIds", event.requestIDs, "operation", event.operation, "beforeMemoryMiB", event.beforeMemoryMiB, "resultMemoryMiB", event.resultMemoryMiB, "usagePercent", usage*100, "mismatch", mismatch, "errorCode", event.errorCode)
}

type resizeGuard struct {
	mu           sync.Mutex
	ttl          time.Duration
	blocked      map[string]time.Time
	mismatchRuns map[string]int
}

func newResizeGuard(ttl time.Duration) *resizeGuard {
	return &resizeGuard{ttl: ttl, blocked: make(map[string]time.Time), mismatchRuns: make(map[string]int)}
}

func (g *resizeGuard) Blocked(boxID string, now time.Time) bool {
	g.mu.Lock()
	defer g.mu.Unlock()
	expires, ok := g.blocked[boxID]
	if !ok {
		return false
	}
	if !now.Before(expires) {
		delete(g.blocked, boxID)
		delete(g.mismatchRuns, boxID)
		return false
	}
	return true
}

// ObserveMismatch counts consecutive post-operation audit failures. A normal
// operation resets the run; blacklist expiry is fixed at insertion time.
func (g *resizeGuard) ObserveMismatch(boxID string, mismatch bool, now time.Time) bool {
	g.mu.Lock()
	defer g.mu.Unlock()
	if expires, ok := g.blocked[boxID]; ok {
		if now.Before(expires) {
			return false
		}
		delete(g.blocked, boxID)
		delete(g.mismatchRuns, boxID)
	}
	if !mismatch {
		delete(g.mismatchRuns, boxID)
		return false
	}
	g.mismatchRuns[boxID]++
	if g.mismatchRuns[boxID] < 3 {
		return false
	}
	g.blocked[boxID] = now.Add(g.ttl)
	delete(g.mismatchRuns, boxID)
	return true
}

func (g *resizeGuard) BlockForAuditOverflow(boxID string, now time.Time) {
	g.mu.Lock()
	defer g.mu.Unlock()
	if expires, ok := g.blocked[boxID]; ok && now.Before(expires) {
		return
	}
	g.blocked[boxID] = now.Add(g.ttl)
	delete(g.mismatchRuns, boxID)
}

// PruneExpired removes blacklist entries even when their Boxes never reconnect.
func (g *resizeGuard) PruneExpired(now time.Time) int {
	g.mu.Lock()
	defer g.mu.Unlock()
	removed := 0
	for boxID, expires := range g.blocked {
		if !now.Before(expires) {
			delete(g.blocked, boxID)
			delete(g.mismatchRuns, boxID)
			removed++
		}
	}
	return removed
}
