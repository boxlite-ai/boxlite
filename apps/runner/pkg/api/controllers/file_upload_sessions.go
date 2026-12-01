package controllers

import (
	"context"
	"errors"
	"io"
	"net/http"
	"strings"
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

var (
	errUploadOffset     = errors.New("upload offset does not match the committed offset")
	errUploadAppendBusy = errors.New("an upload append is already in progress")
	errUploadFinishing  = errors.New("upload completion is in progress")
	errUploadState      = errors.New("upload is not receiving chunks")
	errUploadTotal      = errors.New("upload total does not match the committed offset")
	errUploadTimeout    = errors.New("upload session timed out")
	errUploadCancelled  = errors.New("upload cancelled")
	errUploadBoxStopped = errors.New("upload box stopped or was replaced")
)

type uploadOwner struct {
	organization string
	principal    string
	box          string
}

type fileUploadSession struct {
	owner  uploadOwner
	copy   func(context.Context, io.Reader) error
	ctx    context.Context
	cancel context.CancelCauseFunc
	box    fileUploadTarget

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
	ctx, cancel := context.WithCancelCause(ctx)
	now := time.Now()
	return &fileUploadSession{
		owner: owner, copy: copyIn, ctx: ctx, cancel: cancel,
		changed: make(chan struct{}), state: uploadReceiving,
		hardExpiry: now.Add(fileUploadLifetime), nextExpiry: now.Add(fileUploadIdle),
	}
}

func (s *fileUploadSession) notifyLocked() {
	close(s.changed)
	s.changed = make(chan struct{})
}

func (s *fileUploadSession) bindTarget(target fileUploadTarget) {
	s.box = target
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
	s.expireLocked(time.Now())
	active := s.state == uploadReceiving || s.state == uploadCompleting
	s.mu.Unlock()
	if !active || s.box.checkLive == nil {
		return nil
	}
	err := s.box.checkLive(ctx)
	if errors.Is(err, errUploadBoxStopped) {
		s.invalidateBox()
		return nil
	}
	return err
}

func (s *fileUploadSession) lockBoxCommit() func() {
	if s.box.lockCommit != nil {
		return s.box.lockCommit()
	}
	return func() {}
}

func (s *fileUploadSession) terminalLocked(state uploadState, err error) {
	if s.state != uploadReceiving && s.state != uploadCompleting {
		return
	}
	s.state, s.err, s.terminalAt = state, retainUploadError(err), time.Now()
	clear(s.queue)
	s.queue = nil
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
	s.expireLocked(time.Now())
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
		s.expireLocked(time.Now())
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
	s.expireLocked(time.Now())
	if s.state != uploadReceiving {
		return s.offset, errUploadState
	}
	if err := ctx.Err(); err != nil {
		return s.offset, err
	}
	if len(chunk) == 0 {
		return s.offset, nil
	}
	s.queue = append(s.queue, chunk)
	s.offset += uint64(len(chunk))
	s.nextExpiry = time.Now().Add(fileUploadIdle)
	if !s.worker {
		s.worker = true
		go s.runCopy()
	}
	s.notifyLocked()
	return s.offset, nil
}

func (s *fileUploadSession) runCopy() {
	err := s.copy(s.ctx, s)
	unlock := s.lockBoxCommit()
	defer unlock()
	s.mu.Lock()
	defer s.mu.Unlock()
	s.worker = false
	s.expireLocked(time.Now())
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
	s.expireLocked(time.Now())
	s.terminalLocked(uploadFailed, err)
}

func (s *fileUploadSession) Read(dst []byte) (int, error) {
	if len(dst) == 0 {
		return 0, nil
	}
	for {
		s.mu.Lock()
		s.expireLocked(time.Now())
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
	s.expireLocked(time.Now())
	if total == 0 || total != s.offset {
		return false, errUploadTotal
	}
	switch s.state {
	case uploadReceiving:
		if s.appending {
			return false, errUploadAppendBusy
		}
		s.state = uploadCompleting
		s.nextExpiry = time.Now().Add(fileUploadFinalizing)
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
		s.expireLocked(time.Now())
		return s.err
	case <-ctx.Done():
		return ctx.Err()
	}
}

func (s *fileUploadSession) abort() error {
	s.mu.Lock()
	defer s.mu.Unlock()
	s.expireLocked(time.Now())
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

type fileUploadTarget struct {
	copy       func(context.Context, io.Reader) error
	lifetime   context.Context
	checkLive  func(context.Context) error
	lockCommit func() func()
}

type uploadFailure struct {
	class   copyErrorClass
	message string
}

func (e uploadFailure) Error() string { return e.message }

func retainUploadError(err error) error {
	if err == nil {
		return nil
	}
	class, message := uploadErrorDetails(err)
	const maxRetainedErrorBytes = 2048
	message = strings.ToValidUTF8(message[:min(len(message), maxRetainedErrorBytes)], "")
	if message == "" {
		message = class.code
	}
	return uploadFailure{class: class, message: strings.Clone(message)}
}

func uploadErrorDetails(err error) (copyErrorClass, string) {
	if retained, ok := err.(uploadFailure); ok {
		return retained.class, retained.message
	}
	switch {
	case errors.Is(err, errUploadBoxStopped):
		return copyErrorClass{http.StatusConflict, "StoppedError", "box_stopped"}, err.Error()
	case errors.Is(err, errUploadOffset):
		return copyErrorClass{http.StatusConflict, "ConflictError", "upload_offset_mismatch"}, err.Error()
	case errors.Is(err, errUploadAppendBusy):
		return copyErrorClass{http.StatusConflict, "ConflictError", "upload_append_in_progress"}, err.Error()
	case errors.Is(err, errUploadFinishing):
		return copyErrorClass{http.StatusConflict, "ConflictError", "completion_in_progress"}, err.Error()
	case errors.Is(err, errUploadTotal):
		return copyErrorClass{http.StatusConflict, "ConflictError", "upload_total_mismatch"}, err.Error()
	case errors.Is(err, errUploadState), errors.Is(err, errUploadCancelled):
		return copyErrorClass{http.StatusConflict, "ConflictError", "upload_state_conflict"}, err.Error()
	case errors.Is(err, errUploadTimeout), errors.Is(err, context.DeadlineExceeded):
		return copyErrorClass{http.StatusGatewayTimeout, "TimeoutError", "upload_timeout"}, err.Error()
	default:
		return copyErrorDetails(err)
	}
}
