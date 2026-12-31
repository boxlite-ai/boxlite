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
	"syscall"
	"time"

	sdkboxlite "github.com/boxlite-ai/boxlite/sdks/go"
	blclient "github.com/boxlite-ai/runner/pkg/boxlite"
)

const (
	MemoryGrowthVsockPort  = 2697
	maxMemorySpecMiB       = blclient.MaxMemorySpecMiB
	maxGuestMessageBytes   = 16 * 1024
	maxResizeQueueRequests = 1024
	maxResizeBusyRetries   = 7
	resizeHelloTimeout     = 5 * time.Second
	resizeWriteTimeout     = 3 * time.Second
	minExpansionAuditUsage = 0.40
	maxShrinkAuditUsage    = 0.60
)

const resizeDatabaseBusyMessage = "SQLite connection is busy; retry the same target"

var errDuplicateResizeRequest = errors.New("resize request_id is not strictly increasing")
var errResizeBlacklisted = errors.New("automatic memory resize is disabled for this Box")
var errResizeQueueFull = errors.New("automatic memory resize queue is full")

type MemoryGrowthServerConfig struct {
	BlacklistDir string
	Logger       *slog.Logger
	Boxlite      MemoryGrowthRuntime
}

type MemoryGrowthRuntime interface {
	ListInfo(ctx context.Context) ([]sdkboxlite.BoxInfo, error)
	GrowMemoryTo(ctx context.Context, boxID string, targetMiB, retryHostMiB int) (blclient.MemoryGrowthResult, error)
	ShrinkMemoryTo(ctx context.Context, boxID string, targetMiB int) (sdkboxlite.BoxInfo, error)
	RunningBoxMetrics(ctx context.Context, boxID string) (*sdkboxlite.BoxInfo, *sdkboxlite.BoxMetrics, error)
}

type MemoryGrowthServer struct {
	log        *slog.Logger
	boxlite    MemoryGrowthRuntime
	auditMu    sync.Mutex
	audits     map[string][]resizeAuditEvent
	listener   net.Listener
	cancel     context.CancelFunc
	sessionsMu sync.Mutex
	sessions   map[string]*guestSession
	guard      *resizeGuard
	workers    sync.WaitGroup
	nextSlotID atomic.Uint64
}

type guestMessage struct {
	Type            string `json:"type"`
	RequestID       uint64 `json:"request_id"`
	DeltaMiB        int    `json:"delta_mib"`
	TargetMemoryMiB int    `json:"target_memory_mib"`
	BaseMemoryMiB   uint32 `json:"base_memory_mib"`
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

	resizeQueueMu       sync.Mutex
	resizeQueue         []resizeBatch
	pendingRequests     int
	resizeWorkerRunning bool
	disconnected        bool
	lastRequestID       uint64
}

type resizeBatch struct {
	operation       string
	requests        []guestMessage
	targetMemoryMiB int
}

type resizeJob struct {
	ctx        context.Context
	session    *guestSession
	request    guestMessage
	requestIDs []uint64
}

type resizeAuditEvent struct {
	ctx                context.Context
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
	return &MemoryGrowthServer{
		log:      logger.With("component", "memory_growth_server"),
		boxlite:  config.Boxlite,
		audits:   make(map[string][]resizeAuditEvent),
		sessions: make(map[string]*guestSession),
		guard:    newResizeGuard(config.BlacklistDir, logger),
	}
}

// Start binds the Unix endpoint behind guest VSOCK port 2697. Each Box
// drains its own resize queue, independently of other Boxes and audits.
func (s *MemoryGrowthServer) Start(parent context.Context) error {
	listener, err := listenMemoryGrowthEndpoint()
	if errors.Is(err, errVsockUnavailable) {
		s.log.Info("Guest memory growth VSOCK bridge is unavailable on this platform")
		return nil
	}
	if err != nil {
		return fmt.Errorf("listen for guest memory growth VSOCK bridge on port %d: %w", MemoryGrowthVsockPort, err)
	}
	if err := s.guard.restore(); err != nil {
		_ = listener.Close()
		return fmt.Errorf("load automatic memory resize blacklist: %w", err)
	}
	s.listener = listener
	ctx, cancel := context.WithCancel(parent)
	s.cancel = cancel
	s.workers.Go(func() { s.acceptLoop(ctx) })
	s.log.Info("Guest memory growth VSOCK bridge started", "port", MemoryGrowthVsockPort)
	return nil
}

func (s *MemoryGrowthServer) Stop() {
	if s.cancel != nil {
		s.cancel()
	}
	if s.listener != nil {
		_ = s.listener.Close()
	}
	s.workers.Wait()
}

func (s *MemoryGrowthServer) acceptLoop(ctx context.Context) {
	const initialDelay = 5 * time.Millisecond
	delay := initialDelay
	for {
		conn, err := s.listener.Accept()
		if err != nil {
			if ctx.Err() != nil || errors.Is(err, net.ErrClosed) {
				return
			}
			if !recoverableAcceptError(err) {
				s.log.ErrorContext(ctx, "Guest memory growth VSOCK accept failed", "error", err)
				return
			}
			s.log.WarnContext(ctx, "Retrying temporary VSOCK accept failure", "error", err, "delay", delay)
			select {
			case <-ctx.Done():
				return
			case <-time.After(delay):
			}
			delay = min(delay*2, time.Second)
			continue
		}
		delay = initialDelay
		s.workers.Go(func() {
			// Also interrupt connections still waiting for their first frame.
			stopClose := context.AfterFunc(ctx, func() { _ = conn.Close() })
			defer stopClose()
			peer, err := memoryGrowthPeer(ctx, conn, s.boxlite)
			if err != nil {
				_ = conn.Close()
				s.log.WarnContext(ctx, "Could not route memory resize connection", "error", err)
				return
			}
			s.serveGuest(blclient.WithMemoryResizePeer(ctx, peer), conn, peer.Name)
		})
	}
}

func recoverableAcceptError(err error) bool {
	var netErr net.Error
	if errors.As(err, &netErr) && netErr.Temporary() {
		return true
	}
	return errors.Is(err, syscall.EMFILE) ||
		errors.Is(err, syscall.ENFILE) ||
		errors.Is(err, syscall.ENOBUFS) ||
		errors.Is(err, syscall.ENOMEM)
}

func (s *MemoryGrowthServer) serveGuest(ctx context.Context, conn net.Conn, boxID string) {
	defer conn.Close()
	scanner := bufio.NewScanner(conn)
	scanner.Buffer(make([]byte, 1024), maxGuestMessageBytes)
	if err := conn.SetReadDeadline(time.Now().Add(resizeHelloTimeout)); err != nil || !scanner.Scan() {
		return
	}
	// An idle Box can legitimately go hours without another frame.
	if err := conn.SetReadDeadline(time.Time{}); err != nil {
		return
	}
	var hello guestMessage
	if err := json.Unmarshal(scanner.Bytes(), &hello); err != nil || hello.Type != "hello" {
		_ = writeGuestResponse(conn, nil, guestResponse{Type: "hello_ack", ErrorCode: "INVALID_HELLO", Error: "first message must be hello"})
		return
	}
	if s.guard.Blocked(boxID) {
		_ = writeGuestResponse(conn, nil, guestResponse{Type: "hello_ack", ErrorCode: "BLACKLISTED", Error: errResizeBlacklisted.Error()})
		return
	}
	session := &guestSession{boxID: boxID, slotID: s.nextSlotID.Add(1), conn: conn}
	s.sessionsMu.Lock()
	if _, exists := s.sessions[boxID]; exists {
		s.sessionsMu.Unlock()
		_ = writeGuestResponse(conn, session, guestResponse{Type: "hello_ack", ErrorCode: "SESSION_EXISTS", Error: "a guest session already exists for this Box"})
		return
	}
	s.sessions[boxID] = session
	s.sessionsMu.Unlock()
	s.log.InfoContext(ctx, "Guest memory resize session connected", "boxId", boxID, "slotId", session.slotID)
	defer func() {
		session.resizeQueueMu.Lock()
		session.disconnected = true
		session.resizeQueueMu.Unlock()
		s.releaseIdleSession(session)
	}()
	if info, _, err := s.boxlite.RunningBoxMetrics(ctx, boxID); err == nil && info != nil && info.MemoryMiB > 0 {
		session.memoryMiB = uint32(info.MemoryMiB)
	} else if err != nil {
		s.log.WarnContext(ctx, "Could not initialize Host memory baseline for Guest session", "boxId", boxID, "slotId", session.slotID, "error", err)
	}
	if err := writeGuestResponse(conn, session, guestResponse{Type: "hello_ack", OK: true}); err != nil {
		return
	}

	for scanner.Scan() {
		var request guestMessage
		if err := json.Unmarshal(scanner.Bytes(), &request); err != nil || (request.Type != "expand" && request.Type != "shrink") || request.RequestID == 0 {
			_ = writeGuestResponse(conn, session, guestResponse{Type: "result", ErrorCode: "INVALID_REQUEST", Error: "expected a valid expand or shrink request"})
			return
		}
		request.receivedAt = time.Now()
		if request.Type == "expand" && request.TargetMemoryMiB <= 0 && request.DeltaMiB <= 0 {
			_ = writeGuestResponse(conn, session, guestResponse{Type: "result", RequestID: request.RequestID, ErrorCode: "INVALID_TARGET", Error: "target_memory_mib or delta_mib must be positive"})
			continue
		}
		if request.Type == "shrink" && request.TargetMemoryMiB <= 0 {
			_ = writeGuestResponse(conn, session, guestResponse{Type: "result", RequestID: request.RequestID, ErrorCode: "INVALID_TARGET", Error: "target_memory_mib must be positive"})
			continue
		}
		if request.BaseMemoryMiB == 0 || request.BaseMemoryMiB > maxMemorySpecMiB {
			_ = writeGuestResponse(conn, session, guestResponse{Type: "result", RequestID: request.RequestID, ErrorCode: "INVALID_BASE", Error: "base_memory_mib must be within the supported Box memory range"})
			return
		}
		if request.TargetMemoryMiB > maxMemorySpecMiB {
			_ = writeGuestResponse(conn, session, guestResponse{Type: "result", RequestID: request.RequestID, ErrorCode: "INVALID_TARGET", Error: "target_memory_mib exceeds the supported Box memory range"})
			return
		}
		if s.guard.Blocked(session.boxID) {
			_ = writeGuestResponse(conn, session, blacklistedResizeResult(request.RequestID))
			return
		}
		s.log.DebugContext(ctx, "Guest memory resize request received", "boxId", session.boxID, "slotId", session.slotID, "requestId", request.RequestID, "type", request.Type, "deltaMiB", request.DeltaMiB, "targetMemoryMiB", request.TargetMemoryMiB)
		if err := s.acceptResize(ctx, session, request); err != nil {
			if errors.Is(err, errDuplicateResizeRequest) {
				_ = writeGuestResponse(conn, session, guestResponse{Type: "result", RequestID: request.RequestID, ErrorCode: "DUPLICATE_REQUEST", Error: err.Error()})
				continue
			}
			if errors.Is(err, errResizeQueueFull) {
				_ = writeGuestResponse(conn, session, guestResponse{Type: "result", RequestID: request.RequestID, ErrorCode: "QUEUE_FULL", Error: err.Error()})
				continue
			}
			return
		}
	}
	if err := scanner.Err(); err != nil && ctx.Err() == nil && !errors.Is(err, io.EOF) {
		s.log.WarnContext(ctx, "Guest memory growth session ended", "boxId", boxID, "error", err)
	}
}

// Keep the Box slot until every accepted resize has finished, even on EOF.
func (s *MemoryGrowthServer) releaseIdleSession(session *guestSession) {
	session.resizeQueueMu.Lock()
	idle := session.disconnected && !session.resizeWorkerRunning
	session.resizeQueueMu.Unlock()
	if !idle {
		return
	}
	s.sessionsMu.Lock()
	defer s.sessionsMu.Unlock()
	if s.sessions[session.boxID] == session {
		delete(s.sessions, session.boxID)
	}
}

func (s *MemoryGrowthServer) sessionExists(boxID string) bool {
	s.sessionsMu.Lock()
	defer s.sessionsMu.Unlock()
	return s.sessions[boxID] != nil
}

// acceptResize acknowledges requests before execution. Adjacent absolute
// targets merge to the largest growth target or the smallest shrink target.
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
	if session.pendingRequests >= maxResizeQueueRequests {
		return errResizeQueueFull
	}

	mergedShrink := request.Type == "shrink" && len(session.resizeQueue) > 0 &&
		session.resizeQueue[len(session.resizeQueue)-1].operation == "shrink"
	mergedExpansionTarget := request.Type == "expand" && request.TargetMemoryMiB > 0 && len(session.resizeQueue) > 0 &&
		session.resizeQueue[len(session.resizeQueue)-1].operation == "expand" &&
		len(session.resizeQueue[len(session.resizeQueue)-1].requests) > 0 &&
		session.resizeQueue[len(session.resizeQueue)-1].requests[0].TargetMemoryMiB > 0
	mergedBatch := mergedShrink || mergedExpansionTarget
	if mergedBatch {
		batch := &session.resizeQueue[len(session.resizeQueue)-1]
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
	session.pendingRequests++

	if !session.resizeWorkerRunning {
		session.resizeWorkerRunning = true
		s.workers.Go(func() { s.processSessionResizeQueue(ctx, session) })
	}
	session.lastRequestID = request.RequestID
	responseWriteStartedAt := time.Now()
	err := encodeGuestResponse(session.conn, guestResponse{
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
	defer s.releaseIdleSession(session)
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
			session.finishResizeBatch(len(batch.requests))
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
		session.finishResizeBatch(len(batch.requests))
	}
}

func (session *guestSession) finishResizeBatch(requests int) {
	session.resizeQueueMu.Lock()
	session.pendingRequests -= requests
	if session.pendingRequests < 0 {
		session.pendingRequests = 0
	}
	session.resizeQueueMu.Unlock()
}

func (session *guestSession) takeResizeBatch() (resizeBatch, bool) {
	session.resizeQueueMu.Lock()
	defer session.resizeQueueMu.Unlock()
	if len(session.resizeQueue) == 0 {
		session.resizeWorkerRunning = false
		return resizeBatch{}, false
	}
	batch := session.resizeQueue[0]
	session.resizeQueue[0] = resizeBatch{}
	session.resizeQueue = session.resizeQueue[1:]
	return batch, true
}

func blacklistedResizeResult(requestID uint64) guestResponse {
	return guestResponse{Type: "result", RequestID: requestID, ErrorCode: "BLACKLISTED", Error: errResizeBlacklisted.Error()}
}

func (s *MemoryGrowthServer) processResize(job resizeJob) guestResponse {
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
	if s.guard.Blocked(boxID) {
		return blacklistedResizeResult(job.request.RequestID)
	}
	beforeMemoryMiB := int(job.session.memoryMiB)
	if beforeMemoryMiB == 0 && job.request.BaseMemoryMiB > 0 {
		beforeMemoryMiB = int(job.request.BaseMemoryMiB)
	}
	if job.request.BaseMemoryMiB > 0 {
		if operation == "expand" && job.session.memoryMiB == 0 {
			job.session.memoryMiB = job.request.BaseMemoryMiB
		}
		// A partial unplug or a manual resize can invalidate the session cache.
		// Confirm a suspected stale base before suppressing an absolute shrink.
		if operation == "shrink" && job.request.BaseMemoryMiB < job.session.memoryMiB {
			live, _, err := s.boxlite.RunningBoxMetrics(job.ctx, boxID)
			if err != nil || live == nil || live.MemoryMiB <= 0 || live.MemoryMiB > maxMemorySpecMiB {
				return guestResponse{Type: "result", RequestID: job.request.RequestID, ErrorCode: "RESIZE_FAILED", Error: "cannot confirm live shrink baseline"}
			}
			beforeMemoryMiB = live.MemoryMiB
			job.session.memoryMiB = uint32(beforeMemoryMiB)
		}
		if job.request.BaseMemoryMiB < job.session.memoryMiB &&
			(operation == "shrink" || job.request.TargetMemoryMiB == 0) {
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
		if errors.Is(err, errResizeBlacklisted) {
			return blacklistedResizeResult(job.request.RequestID)
		}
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
	// Translate legacy deltas once, before any retries. Never suppress an
	// absolute request using a session baseline that a host resize can stale.
	if job.request.TargetMemoryMiB == 0 {
		remaining := maxMemorySpecMiB - beforeMemoryMiB
		if remaining <= 0 {
			return guestResponse{Type: "result", RequestID: job.request.RequestID, OK: true, MemoryMiB: beforeMemoryMiB}
		}
		job.request.TargetMemoryMiB = beforeMemoryMiB + min(job.request.DeltaMiB, remaining)
	}
	started := time.Now()
	info, err := s.growMemoryWithRetry(job.ctx, boxID, job.request.TargetMemoryMiB)
	if errors.Is(err, errResizeBlacklisted) {
		return blacklistedResizeResult(job.request.RequestID)
	}
	beforeMemoryMiB = info.BeforeMiB
	s.log.DebugContext(job.ctx, "Runner BoxLite memory growth call completed",
		"boxId", boxID, "slotId", job.session.slotID, "requestIds", job.requestIDs,
		"targetMemoryMiB", job.request.TargetMemoryMiB, "duration_ms", time.Since(started).Milliseconds(),
		"success", err == nil, "resultMemoryMiB", info.MemoryMiB)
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
	// A replay that was already satisfied must not count as another growth.
	if info.MemoryMiB > beforeMemoryMiB {
		s.enqueueResizeAudit(job, beforeMemoryMiB, info.MemoryMiB, "", true)
	}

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
		ctx:                job.ctx,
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
	// One goroutine per active Box preserves audit order across reconnects.
	// An existing key means an audit is in flight even if its queue is empty.
	s.auditMu.Lock()
	pending, running := s.audits[event.boxID]
	if running {
		s.audits[event.boxID] = append(pending, event)
	} else {
		s.audits[event.boxID] = nil
	}
	s.auditMu.Unlock()
	if !running {
		s.workers.Go(func() { s.drainAudits(event) })
	}
}

func (s *MemoryGrowthServer) shrinkMemoryWithRetry(ctx context.Context, boxID string, targetMiB int) (sdkboxlite.BoxInfo, error) {
	var info sdkboxlite.BoxInfo
	var err error
	backoff := 25 * time.Millisecond
	// The runtime keeps a pending absolute target when a large unplug takes
	// longer than a single 60 s call. Reconcile it without starting a second
	// direction or retrying a stalled VMM indefinitely.
	const maxProgressRetries = 2
	progressRetries := 0
	for busyRetries := 0; ; {
		if ctx.Err() != nil {
			return info, ctx.Err()
		}
		if s.guard.Blocked(boxID) {
			return info, errResizeBlacklisted
		}
		info, err = s.boxlite.ShrinkMemoryTo(ctx, boxID, targetMiB)
		if err == nil || errors.Is(err, blclient.ErrMemoryUsageTooHighForShrink) {
			return info, err
		}
		var engineErr *sdkboxlite.Error
		if progressRetries < maxProgressRetries && errors.As(err, &engineErr) && engineErr.Code == sdkboxlite.ErrEngine &&
			strings.Contains(engineErr.Message, "memory resize to ") && strings.Contains(engineErr.Message, "MiB is incomplete after ") {
			now, _, readErr := s.boxlite.RunningBoxMetrics(ctx, boxID)
			if readErr != nil || now == nil || now.MemoryMiB <= 0 || now.MemoryMiB >= info.MemoryMiB {
				return info, err
			}
			progressRetries++
			s.log.InfoContext(ctx, "Continuing pending Guest memory shrink", "boxId", boxID, "beforeMiB", info.MemoryMiB, "currentMiB", now.MemoryMiB, "targetMiB", targetMiB)
			continue
		}
		if !strings.Contains(err.Error(), resizeDatabaseBusyMessage) || busyRetries == maxResizeBusyRetries {
			return info, err
		}
		busyRetries++
		timer := time.NewTimer(backoff)
		select {
		case <-ctx.Done():
			timer.Stop()
			return sdkboxlite.BoxInfo{}, ctx.Err()
		case <-timer.C:
		}
		backoff = min(backoff*2, 400*time.Millisecond)
	}
}

func (s *MemoryGrowthServer) growMemoryWithRetry(ctx context.Context, boxID string, targetMiB int) (blclient.MemoryGrowthResult, error) {
	var info blclient.MemoryGrowthResult
	var err error
	backoff := 25 * time.Millisecond
	for attempt := 0; attempt <= maxResizeBusyRetries; attempt++ {
		if s.guard.Blocked(boxID) {
			return info, errResizeBlacklisted
		}
		info, err = s.boxlite.GrowMemoryTo(ctx, boxID, targetMiB, info.RetryHostMiB)
		if errors.Is(err, blclient.ErrMemoryCeilingAdjusted) {
			continue
		}
		if err == nil || !strings.Contains(err.Error(), resizeDatabaseBusyMessage) || attempt == maxResizeBusyRetries {
			return info, err
		}
		timer := time.NewTimer(backoff)
		select {
		case <-ctx.Done():
			timer.Stop()
			return blclient.MemoryGrowthResult{}, ctx.Err()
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
	return encodeGuestResponse(conn, response)
}

// The caller holds session.mu for all writes on an established connection.
func encodeGuestResponse(conn net.Conn, response guestResponse) error {
	err := conn.SetWriteDeadline(time.Now().Add(resizeWriteTimeout))
	if err == nil {
		err = json.NewEncoder(conn).Encode(response)
	}
	if err != nil {
		_ = conn.Close()
	}
	return err
}

func (s *MemoryGrowthServer) drainAudits(event resizeAuditEvent) {
	boxID := event.boxID
	for {
		s.auditResize(event.ctx, event)
		s.auditMu.Lock()
		pending := s.audits[boxID]
		if len(pending) == 0 || event.ctx.Err() != nil {
			delete(s.audits, boxID)
			s.auditMu.Unlock()
			return
		}
		event = pending[0]
		pending[0] = resizeAuditEvent{}
		s.audits[boxID] = pending[1:]
		s.auditMu.Unlock()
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
	if event.operation == "shrink" && event.operationSucceeded && event.resultMemoryMiB > 0 {
		if info.MemoryMiB != event.resultMemoryMiB {
			// A later resize changed capacity. This sample cannot test the shrink result.
			return
		}
		denominatorMiB = event.resultMemoryMiB
	}
	usage := float64(metrics.MemoryBytes) / float64(denominatorMiB*1024*1024)
	mismatch := false
	switch event.operation {
	case "expand":
		mismatch = event.operationSucceeded && usage < minExpansionAuditUsage
	case "shrink":
		mismatch = (event.operationSucceeded || event.errorCode == "USAGE_TOO_HIGH") && usage > maxShrinkAuditUsage
	}
	// One metrics sample represents one audit observation, even when the
	// resize batch merged several guest request IDs.
	mismatches := 0
	if mismatch {
		mismatches = 1
	}
	if s.guard.recordAudit(event.boxID, mismatches) {
		s.log.WarnContext(ctx, "Automatic memory resize Box blacklisted",
			"event", "automatic_resize_blacklisted",
			"boxId", event.boxID,
			"slotId", event.slotID,
			"requestIds", event.requestIDs,
			"operation", event.operation,
			"usagePercent", usage*100,
			"reason", "repeated_unexpected_memory_resize_behavior",
			"permanent", true,
		)
		return
	}
	s.log.DebugContext(ctx, "Audited completed Guest memory resize", "boxId", event.boxID, "slotId", event.slotID, "requestIds", event.requestIDs, "operation", event.operation, "beforeMemoryMiB", event.beforeMemoryMiB, "resultMemoryMiB", event.resultMemoryMiB, "usagePercent", usage*100, "mismatch", mismatch, "errorCode", event.errorCode)
}
