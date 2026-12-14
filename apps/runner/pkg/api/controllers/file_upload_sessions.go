// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package controllers

import (
	"context"
	"errors"
	"io"
	"sync"
	"time"
)

const (
	fileUploadChunkBytes = 1 << 20
	fileUploadSlots      = 4
	fileUploadIdle       = time.Minute
	fileUploadLifetime   = 15 * time.Minute
	fileUploadFinalizing = 2 * time.Minute
	fileUploadRetention  = 10 * time.Minute
)

type uploadState string

const (
	uploadReceiving  uploadState = "receiving"
	uploadCompleting uploadState = "completing"
	uploadCompleted  uploadState = "completed"
	uploadFailed     uploadState = "failed"
	uploadCancelled  uploadState = "cancelled"
)

var errUploadChunkTooLarge = errors.New("upload chunk exceeds maximum size")

type uploadOwner struct {
	organization string
	principal    string
	box          string
}

// fileUploadSession owns one ordered chunked upload stream, bounding buffered
// memory to fileUploadSlots chunks of at most fileUploadChunkBytes each.
type fileUploadSession struct {
	owner  uploadOwner
	copy   func(context.Context, io.Reader) error
	ctx    context.Context
	cancel context.CancelCauseFunc
	box    fileUploadTarget
	clock  func() time.Time

	mu         sync.Mutex
	changed    chan struct{}
	state      uploadState
	offset     uint64
	queue      [][]byte
	appending  bool
	worker     bool
	err        error
	hardExpiry time.Time
	nextExpiry time.Time
	terminalAt time.Time
}

func newFileUploadSession(ctx context.Context, owner uploadOwner, copyIn func(context.Context, io.Reader) error) *fileUploadSession {
	return newFileUploadSessionWithClock(ctx, owner, copyIn, time.Now)
}

func newFileUploadSessionWithClock(
	ctx context.Context,
	owner uploadOwner,
	copyIn func(context.Context, io.Reader) error,
	clock func() time.Time,
) *fileUploadSession {
	if clock == nil {
		clock = time.Now
	}
	ctx, cancel := context.WithCancelCause(ctx)
	now := clock()
	return &fileUploadSession{
		owner: owner, copy: copyIn, ctx: ctx, cancel: cancel, clock: clock,
		changed: make(chan struct{}), state: uploadReceiving,
		hardExpiry: now.Add(fileUploadLifetime), nextExpiry: now.Add(fileUploadIdle),
	}
}

func (s *fileUploadSession) now() time.Time {
	if s.clock != nil {
		return s.clock()
	}
	return time.Now()
}

func (s *fileUploadSession) notifyLocked() {
	close(s.changed)
	s.changed = make(chan struct{})
}

func (s *fileUploadSession) refreshExpiryLocked(now time.Time) {
	var window time.Duration
	switch s.state {
	case uploadReceiving:
		window = fileUploadIdle
	case uploadCompleting:
		window = fileUploadFinalizing
	default:
		return
	}
	candidate := now.Add(window)
	if candidate.After(s.hardExpiry) {
		candidate = s.hardExpiry
	}
	if candidate.After(s.nextExpiry) {
		s.nextExpiry = candidate
	}
}

func (s *fileUploadSession) bindTarget(target fileUploadTarget) {
	s.mu.Lock()
	s.box = target
	if target.lifetime != nil && target.lifetime.Err() != nil {
		s.invalidateBoxLocked()
		s.mu.Unlock()
		return
	}
	s.mu.Unlock()
	if target.lifetime == nil {
		return
	}
	stop := context.AfterFunc(target.lifetime, s.invalidateBox)
	context.AfterFunc(s.ctx, func() { stop() })
}

func (s *fileUploadSession) invalidateBox() {
	s.mu.Lock()
	defer s.mu.Unlock()
	s.invalidateBoxLocked()
}

func (s *fileUploadSession) invalidateBoxLocked() {
	if s.state == uploadReceiving {
		s.terminalLocked(uploadCancelled, errUploadBoxStopped)
		return
	}
	s.terminalLocked(uploadFailed, errUploadBoxStopped)
}

func (s *fileUploadSession) checkBox(ctx context.Context) error {
	s.mu.Lock()
	s.expireLocked(s.now())
	active := s.state == uploadReceiving || s.state == uploadCompleting
	checkLive := s.box.checkLive
	s.mu.Unlock()
	if !active || checkLive == nil {
		return nil
	}
	err := checkLive(ctx)
	if errors.Is(err, errUploadBoxStopped) {
		s.invalidateBox()
		return nil
	}
	return err
}

func (s *fileUploadSession) lockBoxCommit() func() {
	s.mu.Lock()
	lockCommit := s.box.lockCommit
	s.mu.Unlock()
	if lockCommit != nil {
		return lockCommit()
	}
	return func() {}
}

func (s *fileUploadSession) terminalLocked(state uploadState, err error) {
	if s.state != uploadReceiving && s.state != uploadCompleting {
		return
	}
	s.state, s.err, s.terminalAt = state, retainUploadError(err), s.now()
	clear(s.queue)
	s.queue = nil
	s.copy, s.box = nil, fileUploadTarget{}
	cause := s.err
	if errors.Is(err, errUploadCancelled) {
		cause = errUploadCancelled
	}
	s.cancel(cause)
	s.notifyLocked()
}

func (s *fileUploadSession) expireLocked(now time.Time) {
	if s.box.lifetime != nil && s.box.lifetime.Err() != nil {
		s.invalidateBoxLocked()
		return
	}
	state := uploadFailed
	if s.state == uploadReceiving && now.Before(s.hardExpiry) {
		state = uploadCancelled
	}
	if cause := context.Cause(s.ctx); cause != nil {
		s.terminalLocked(state, cause)
		return
	}
	if !now.Before(s.nextExpiry) || !now.Before(s.hardExpiry) {
		s.terminalLocked(state, errUploadTimeout)
	}
}

func (s *fileUploadSession) beginAppend(ctx context.Context, offset uint64) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	s.expireLocked(s.now())
	if err := ctx.Err(); err != nil {
		return err
	}
	if s.state != uploadReceiving {
		return errUploadState
	}
	if s.appending {
		return errUploadAppendBusy
	}
	if offset != s.offset {
		return errUploadOffset
	}
	s.appending = true
	for len(s.queue) == fileUploadSlots {
		changed := s.changed
		s.mu.Unlock()
		select {
		case <-changed:
		case <-s.ctx.Done():
		case <-ctx.Done():
		}
		s.mu.Lock()
		s.expireLocked(s.now())
		if s.state != uploadReceiving || ctx.Err() != nil || s.ctx.Err() != nil {
			s.appending = false
			if err := ctx.Err(); err != nil {
				return err
			}
			return errUploadState
		}
	}
	return nil
}

func (s *fileUploadSession) finishAppend(ctx context.Context, chunk []byte) (uint64, error) {
	unlock := s.lockBoxCommit()
	defer unlock()
	s.mu.Lock()
	defer s.mu.Unlock()
	s.appending = false
	now := s.now()
	s.expireLocked(now)
	if s.state != uploadReceiving {
		return s.offset, errUploadState
	}
	if err := ctx.Err(); err != nil {
		return s.offset, err
	}
	if len(chunk) == 0 {
		return s.offset, nil
	}
	if len(chunk) > fileUploadChunkBytes {
		return s.offset, errUploadChunkTooLarge
	}
	s.queue = append(s.queue, chunk)
	s.offset += uint64(len(chunk))
	s.refreshExpiryLocked(now)
	if !s.worker {
		s.worker = true
		go s.runCopy(s.copy)
	}
	s.notifyLocked()
	return s.offset, nil
}

func (s *fileUploadSession) runCopy(copyIn func(context.Context, io.Reader) error) {
	err := copyIn(s.ctx, s)
	unlock := s.lockBoxCommit()
	defer unlock()
	s.mu.Lock()
	defer s.mu.Unlock()
	s.worker = false
	s.expireLocked(s.now())
	switch {
	case err != nil:
		s.terminalLocked(uploadFailed, err)
	case s.state == uploadCompleting && len(s.queue) == 0:
		s.terminalLocked(uploadCompleted, nil)
	default:
		s.terminalLocked(uploadFailed, io.ErrUnexpectedEOF)
	}
}

func (s *fileUploadSession) ReportCopyInFailure(err error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	s.expireLocked(s.now())
	s.terminalLocked(uploadFailed, err)
}

func (s *fileUploadSession) Read(dst []byte) (int, error) {
	if len(dst) == 0 {
		return 0, nil
	}
	for {
		s.mu.Lock()
		now := s.now()
		s.expireLocked(now)
		if cause := context.Cause(s.ctx); cause != nil {
			s.mu.Unlock()
			return 0, cause
		}
		if len(s.queue) > 0 {
			first := s.queue[0]
			n := copy(dst, first)
			if n == len(first) {
				s.queue[0] = nil
				s.queue = s.queue[1:]
				s.notifyLocked()
			} else {
				s.queue[0] = first[n:]
			}
			if n > 0 {
				s.refreshExpiryLocked(now)
			}
			s.mu.Unlock()
			return n, nil
		}
		if s.state == uploadCompleting {
			s.mu.Unlock()
			return 0, io.EOF
		}
		changed := s.changed
		s.mu.Unlock()
		select {
		case <-changed:
		case <-s.ctx.Done():
		}
	}
}

func (s *fileUploadSession) startCompletion(total uint64) (bool, error) {
	unlock := s.lockBoxCommit()
	defer unlock()
	s.mu.Lock()
	defer s.mu.Unlock()
	now := s.now()
	s.expireLocked(now)
	if total == 0 || total != s.offset {
		return false, errUploadTotal
	}
	switch s.state {
	case uploadReceiving:
		if s.appending {
			return false, errUploadAppendBusy
		}
		s.state = uploadCompleting
		s.refreshExpiryLocked(now)
		s.notifyLocked()
		return true, nil
	case uploadCompleting:
		return false, errUploadFinishing
	default:
		return false, s.err
	}
}

func (s *fileUploadSession) complete(ctx context.Context, total uint64) error {
	wait, err := s.startCompletion(total)
	if !wait {
		return err
	}
	select {
	case <-s.ctx.Done():
		s.mu.Lock()
		defer s.mu.Unlock()
		s.expireLocked(s.now())
		return s.err
	case <-ctx.Done():
		return ctx.Err()
	}
}

func (s *fileUploadSession) abort() error {
	s.mu.Lock()
	defer s.mu.Unlock()
	s.expireLocked(s.now())
	switch s.state {
	case uploadReceiving:
		s.terminalLocked(uploadCancelled, errUploadCancelled)
	case uploadCancelled:
		return nil
	default:
		return errUploadState
	}
	return nil
}
