// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package controllers

import (
	"bytes"
	"context"
	"errors"
	"io"
	"net/http"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"testing/synctest"
	"time"
	"unicode/utf8"

	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
)

type fakeUploadClock struct {
	mu  sync.Mutex
	now time.Time
}

func newFakeUploadClock(start time.Time) *fakeUploadClock {
	return &fakeUploadClock{now: start}
}

func (c *fakeUploadClock) Now() time.Time {
	c.mu.Lock()
	defer c.mu.Unlock()
	return c.now
}

func (c *fakeUploadClock) Advance(d time.Duration) time.Time {
	c.mu.Lock()
	defer c.mu.Unlock()
	c.now = c.now.Add(d)
	return c.now
}

func appendUploadChunk(t *testing.T, s *fileUploadSession, offset uint64, chunk []byte) uint64 {
	t.Helper()
	if err := s.beginAppend(t.Context(), offset); err != nil {
		t.Fatalf("beginAppend(%d): %v", offset, err)
	}
	next, err := s.finishAppend(t.Context(), chunk)
	if err != nil {
		t.Fatalf("finishAppend(%d): %v", offset, err)
	}
	return next
}

func TestUploadCancelledAppendCanRetryAtSameOffset(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		var copied bytes.Buffer
		s := newFileUploadSessionWithClock(t.Context(), uploadOwner{}, func(_ context.Context, src io.Reader) error {
			_, err := copied.ReadFrom(src)
			return err
		}, nil)
		offset := appendUploadChunk(t, s, 0, []byte("first"))
		synctest.Wait() // The copy worker is waiting for the next chunk.
		ctx, cancel := context.WithCancel(t.Context())
		if err := s.beginAppend(ctx, offset); err != nil {
			t.Fatal(err)
		}
		cancel()
		if got, err := s.finishAppend(ctx, []byte("discard")); !errors.Is(err, context.Canceled) || got != offset {
			t.Fatalf("cancelled append advanced offset: %d, %v", got, err)
		}
		if err := s.beginAppend(ctx, offset); !errors.Is(err, context.Canceled) {
			t.Fatalf("already cancelled append: %v", err)
		}
		total := appendUploadChunk(t, s, offset, []byte("second"))
		if err := s.complete(t.Context(), total); err != nil || copied.String() != "firstsecond" {
			t.Fatalf("retry copied %q: %v", copied.String(), err)
		}
	})
}

func TestUploadBoxStopsDuringAppend(t *testing.T) {
	box, stop := context.WithCancel(t.Context())
	defer stop()
	s := newFileUploadSession(t.Context(), uploadOwner{}, nil)
	// Model the interval before bindTarget's asynchronous callback runs.
	s.box = fileUploadTarget{lifetime: box}
	if err := s.beginAppend(t.Context(), 0); err != nil {
		t.Fatal(err)
	}
	stop()
	if offset, err := s.finishAppend(t.Context(), []byte("late")); !errors.Is(err, errUploadState) || offset != 0 {
		t.Fatalf("append to stopped Box: %d, %v", offset, err)
	}
	class, _ := uploadErrorDetails(context.Cause(s.ctx))
	if s.state != uploadCancelled || class.status != http.StatusConflict || class.code != "box_stopped" {
		t.Fatalf("unexpected cancellation: %s, %+v", s.state, class)
	}
}

func TestUploadCancelledCompletionWaitDoesNotCancelCopy(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		release := make(chan struct{})
		s := newFileUploadSession(t.Context(), uploadOwner{}, func(_ context.Context, src io.Reader) error {
			<-release
			_, err := io.Copy(io.Discard, src)
			return err
		})
		total := appendUploadChunk(t, s, 0, []byte("chunk"))
		ctx, cancel := context.WithCancel(t.Context())
		cancel()
		err := s.complete(ctx, total)
		close(release)
		if !errors.Is(err, context.Canceled) {
			t.Fatalf("completion wait: %v", err)
		}
		synctest.Wait()
		if err := s.complete(t.Context(), total); err != nil || s.state != uploadCompleted {
			t.Fatalf("retry after completed copy: %s, %v", s.state, err)
		}
	})
}

func waitForSessionCondition(t *testing.T, s *fileUploadSession, timeout time.Duration, pred func() bool) {
	t.Helper()
	deadline := time.Now().Add(timeout)
	for {
		s.mu.Lock()
		ok := pred()
		s.mu.Unlock()
		if ok {
			return
		}
		if time.Now().After(deadline) {
			t.Fatal("timed out waiting for session condition")
		}
		time.Sleep(2 * time.Millisecond)
	}
}

func TestFileUploadSessionBackpressureBlocksAndWakesAtFourMiB(t *testing.T) {
	startRead := make(chan struct{})
	partialDone := make(chan struct{})
	drainRest := make(chan struct{})
	received := make(chan []byte, 1)

	s := newFileUploadSession(t.Context(), uploadOwner{organization: "org", principal: "user", box: "box"}, func(_ context.Context, r io.Reader) error {
		<-startRead
		// Read only part of the first 1 MiB chunk; slot 0 must stay occupied.
		part := make([]byte, 4096)
		if _, err := io.ReadFull(r, part); err != nil {
			return err
		}
		close(partialDone)
		<-drainRest
		rest, err := io.ReadAll(r)
		if err != nil {
			return err
		}
		all := append(part, rest...)
		received <- all
		return nil
	})

	var offset uint64
	var expected bytes.Buffer
	for i := range fileUploadSlots {
		chunk := bytes.Repeat([]byte{byte('a' + i)}, fileUploadChunkBytes)
		expected.Write(chunk)
		offset = appendUploadChunk(t, s, offset, chunk)
	}

	// Fifth append must block because all 4 x 1 MiB slots are occupied.
	fifthReady := make(chan error, 1)
	go func() {
		fifthReady <- s.beginAppend(t.Context(), offset)
	}()

	waitForSessionCondition(t, s, time.Second, func() bool {
		return s.appending && len(s.queue) == fileUploadSlots
	})

	// A concurrent sixth append sees errUploadAppendBusy while fifth is blocked.
	if err := s.beginAppend(t.Context(), offset); !errors.Is(err, errUploadAppendBusy) {
		t.Fatalf("concurrent beginAppend = %v, want errUploadAppendBusy", err)
	}

	// Partial read of slot 0 must NOT wake the fifth append.
	close(startRead)
	<-partialDone
	select {
	case err := <-fifthReady:
		t.Fatalf("fifth beginAppend woke after partial read: %v", err)
	case <-time.After(30 * time.Millisecond):
	}

	// Draining the rest of slot 0 frees a slot and wakes the fifth append.
	close(drainRest)
	select {
	case err := <-fifthReady:
		if err != nil {
			t.Fatalf("fifth beginAppend: %v", err)
		}
	case <-time.After(time.Second):
		t.Fatal("fifth beginAppend did not wake after slot drained")
	}

	fifthChunk := bytes.Repeat([]byte{'e'}, 128)
	expected.Write(fifthChunk)
	next, err := s.finishAppend(t.Context(), fifthChunk)
	if err != nil {
		t.Fatalf("finishAppend fifth chunk: %v", err)
	}
	if next != uint64(expected.Len()) {
		t.Fatalf("offset = %d, want %d", next, expected.Len())
	}

	if err := s.complete(t.Context(), next); err != nil {
		t.Fatalf("complete: %v", err)
	}
	got := <-received
	if !bytes.Equal(got, expected.Bytes()) {
		t.Fatalf("received %d bytes, want %d exact bytes", len(got), expected.Len())
	}
}

func TestFileUploadSessionBackpressureRequestCancelReleasesAppend(t *testing.T) {
	release := make(chan struct{})
	defer close(release)

	s := newFileUploadSession(t.Context(), uploadOwner{}, func(ctx context.Context, r io.Reader) error {
		select {
		case <-release:
			_, err := io.Copy(io.Discard, r)
			return err
		case <-ctx.Done():
			return context.Cause(ctx)
		}
	})

	var offset uint64
	for range fileUploadSlots {
		offset = appendUploadChunk(t, s, offset, []byte("slot"))
	}

	reqCtx, cancelReq := context.WithCancel(t.Context())
	done := make(chan error, 1)
	go func() {
		done <- s.beginAppend(reqCtx, offset)
	}()
	waitForSessionCondition(t, s, time.Second, func() bool { return s.appending })

	cancelReq()
	select {
	case err := <-done:
		if !errors.Is(err, context.Canceled) {
			t.Fatalf("canceled beginAppend = %v, want context.Canceled", err)
		}
	case <-time.After(time.Second):
		t.Fatal("canceled beginAppend did not return")
	}

	s.mu.Lock()
	state, appending := s.state, s.appending
	s.mu.Unlock()
	if state != uploadReceiving || appending {
		t.Fatalf("after request cancel: state=%q appending=%t, want receiving/false", state, appending)
	}
	_ = s.abort()
}

func TestFileUploadSessionIdleExpiryReleasesTargetAndBlockedAppend(t *testing.T) {
	clock := newFakeUploadClock(time.Now())
	target := fileUploadTarget{
		lifetime:  t.Context(),
		checkLive: func(context.Context) error { return nil },
		copy: func(ctx context.Context, _ io.Reader) error {
			<-ctx.Done()
			return context.Cause(ctx)
		},
	}
	s := newFileUploadSessionWithClock(t.Context(), uploadOwner{}, target.copy, clock.Now)
	s.bindTarget(target)
	var offset uint64
	for range fileUploadSlots {
		offset = appendUploadChunk(t, s, offset, []byte("slot"))
	}
	blocked := make(chan error, 1)
	go func() { blocked <- s.beginAppend(t.Context(), offset) }()
	waitForSessionCondition(t, s, time.Second, func() bool { return s.appending })

	s.mu.Lock()
	s.expireLocked(clock.Advance(fileUploadIdle))
	s.mu.Unlock()
	select {
	case err := <-blocked:
		if !errors.Is(err, errUploadState) {
			t.Fatalf("blocked append = %v, want errUploadState", err)
		}
	case <-time.After(time.Second):
		t.Fatal("idle expiry did not wake blocked append")
	}
	waitForSessionCondition(t, s, time.Second, func() bool { return !s.worker && !s.appending })

	err := s.complete(t.Context(), offset)
	if err == nil {
		t.Fatal("completion succeeded after idle expiry")
	}
	if class, _ := uploadErrorDetails(err); class.code != "upload_timeout" {
		t.Fatalf("replayed completion = %q, want upload_timeout", class.code)
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.queue != nil {
		t.Error("expired session retained queued data")
	}
	if s.copy != nil || s.box.copy != nil || s.box.lifetime != nil || s.box.checkLive != nil {
		t.Error("expired session retained the upload target")
	}
}

func TestFileUploadSessionSlowReadRefreshesNextExpiryWhileReceiving(t *testing.T) {
	t0 := time.Date(2026, 12, 9, 12, 0, 0, 0, time.UTC)
	clock := newFakeUploadClock(t0)

	readStep := make(chan int)
	readResult := make(chan error, 1)
	drainAll := make(chan struct{})

	s := newFileUploadSessionWithClock(t.Context(), uploadOwner{}, func(_ context.Context, r io.Reader) error {
		for size := range readStep {
			buf := make([]byte, size)
			_, err := r.Read(buf)
			readResult <- err
			if err != nil {
				return err
			}
		}
		<-drainAll
		_, err := io.Copy(io.Discard, r)
		return err
	}, clock.Now)

	var offset uint64
	for range fileUploadSlots {
		offset = appendUploadChunk(t, s, offset, bytes.Repeat([]byte{'x'}, 1024))
	}

	// Fifth append blocks on the full 4-slot queue.
	fifthReady := make(chan error, 1)
	go func() {
		fifthReady <- s.beginAppend(t.Context(), offset)
	}()
	waitForSessionCondition(t, s, time.Second, func() bool { return s.appending })

	// Zero-length Read must not refresh nextExpiry.
	clock.Advance(30 * time.Second)
	n, err := s.Read(nil)
	if n != 0 || err != nil {
		t.Fatalf("Read(nil) = (%d, %v), want (0, nil)", n, err)
	}
	s.mu.Lock()
	if !s.nextExpiry.Equal(t0.Add(fileUploadIdle)) {
		s.mu.Unlock()
		t.Fatalf("Read(nil) changed nextExpiry to %v, want %v", s.nextExpiry, t0.Add(fileUploadIdle))
	}
	s.mu.Unlock()

	// Advance to t0 + 40s and perform a slow partial read of 256 bytes from slot 0.
	// This must refresh nextExpiry to t0 + 40s + 1m = t0 + 100s.
	tRead1 := clock.Advance(10 * time.Second)
	readStep <- 256
	if err := <-readResult; err != nil {
		t.Fatalf("partial read 1: %v", err)
	}

	s.mu.Lock()
	gotExpiry := s.nextExpiry
	s.mu.Unlock()
	if want := tRead1.Add(fileUploadIdle); !gotExpiry.Equal(want) {
		t.Fatalf("nextExpiry after slow Read = %v, want %v", gotExpiry, want)
	}

	// Advance to t0 + 80s (20s past the original idle timeout). The session must stay alive.
	clock.Advance(40 * time.Second)
	s.mu.Lock()
	s.expireLocked(clock.Now())
	state := s.state
	s.mu.Unlock()
	if state != uploadReceiving {
		t.Fatalf("session state at t0+80s = %q, want receiving (slow Read should prevent false idle timeout)", state)
	}

	// Finish draining slot 0 at t0 + 80s so the blocked fifth append wakes up and succeeds.
	readStep <- 768
	if err := <-readResult; err != nil {
		t.Fatalf("drain rest of slot 0: %v", err)
	}
	select {
	case err := <-fifthReady:
		if err != nil {
			t.Fatalf("fifth beginAppend after slow drain: %v", err)
		}
	case <-time.After(time.Second):
		t.Fatal("fifth beginAppend did not wake after slot 0 drained")
	}

	close(readStep)
	close(drainAll)
	offset, err = s.finishAppend(t.Context(), []byte("final"))
	if err != nil {
		t.Fatalf("finishAppend final: %v", err)
	}
	if err := s.complete(t.Context(), offset); err != nil {
		t.Fatalf("complete: %v", err)
	}
}

func TestFileUploadSessionSlowReadRefreshesFinalizingAndRespectsHardExpiryCap(t *testing.T) {
	t.Run("completing refreshes by finalizing window and caps at hardExpiry", func(t *testing.T) {
		t0 := time.Date(2026, 12, 9, 13, 0, 0, 0, time.UTC)
		clock := newFakeUploadClock(t0)

		readStep := make(chan int)
		readResult := make(chan error, 1)
		s := newFileUploadSessionWithClock(t.Context(), uploadOwner{}, func(_ context.Context, r io.Reader) error {
			for size := range readStep {
				buf := make([]byte, size)
				_, err := r.Read(buf)
				readResult <- err
				if err != nil {
					return err
				}
			}
			_, err := io.Copy(io.Discard, r)
			return err
		}, clock.Now)

		offset := appendUploadChunk(t, s, 0, bytes.Repeat([]byte{'z'}, 1024))
		completeDone := make(chan error, 1)
		go func() {
			completeDone <- s.complete(t.Context(), offset)
		}()
		waitForSessionCondition(t, s, time.Second, func() bool { return s.state == uploadCompleting })

		// Advance 90s into completing and read 256 bytes: nextExpiry becomes t0 + 90s + 2m = t0 + 210s.
		tRead := clock.Advance(90 * time.Second)
		readStep <- 256
		if err := <-readResult; err != nil {
			t.Fatalf("completing read 1: %v", err)
		}
		s.mu.Lock()
		gotExpiry := s.nextExpiry
		s.mu.Unlock()
		if want := tRead.Add(fileUploadFinalizing); !gotExpiry.Equal(want) {
			t.Fatalf("completing nextExpiry = %v, want %v", gotExpiry, want)
		}

		// Advance to t0 + 150s (past original t0 + 120s finalizing deadline): must remain completing.
		clock.Advance(60 * time.Second)
		s.mu.Lock()
		s.expireLocked(clock.Now())
		state := s.state
		s.mu.Unlock()
		if state != uploadCompleting {
			t.Fatalf("state at t0+150s = %q, want completing", state)
		}

		// Continue reading every 60s (within the 2m finalizing window) until t0 + 14m30s:
		// nextExpiry must clamp to hardExpiry (t0 + 15m).
		for clock.Now().Before(t0.Add(14*time.Minute + 30*time.Second)) {
			readStep <- 32
			if err := <-readResult; err != nil {
				t.Fatalf("completing read at %v: %v", clock.Now().Sub(t0), err)
			}
			clock.Advance(60 * time.Second)
		}
		readStep <- 32
		if err := <-readResult; err != nil {
			t.Fatalf("completing read near hardExpiry: %v", err)
		}
		hardExpiry := t0.Add(fileUploadLifetime)
		s.mu.Lock()
		clamped := s.nextExpiry
		s.mu.Unlock()
		if !clamped.Equal(hardExpiry) {
			t.Fatalf("nextExpiry near hardExpiry = %v, want clamped %v", clamped, hardExpiry)
		}

		// Crossing hardExpiry must fail the session with upload_timeout even while reads continue.
		clock.Advance(30 * time.Second)
		readStep <- 32
		err := <-readResult
		if err == nil {
			t.Fatal("expected Read error after hardExpiry")
		}
		close(readStep)
		compErr := <-completeDone
		if compErr == nil {
			t.Fatal("expected complete error after hardExpiry")
		}
		class, _ := uploadErrorDetails(compErr)
		if class.status != http.StatusGatewayTimeout || class.code != "upload_timeout" {
			t.Fatalf("hardExpiry error class = %+v, want 504 upload_timeout", class)
		}
		s.mu.Lock()
		finalState := s.state
		s.mu.Unlock()
		if finalState != uploadFailed {
			t.Fatalf("final state at hardExpiry = %q, want failed", finalState)
		}
	})

	t.Run("receiving slow reads cannot extend past hardExpiry", func(t *testing.T) {
		t0 := time.Date(2026, 12, 9, 14, 0, 0, 0, time.UTC)
		clock := newFakeUploadClock(t0)

		s := newFileUploadSessionWithClock(t.Context(), uploadOwner{}, func(context.Context, io.Reader) error {
			return nil
		}, clock.Now)

		// Enqueue directly without spawning runCopy so we drive Read synchronously.
		s.mu.Lock()
		s.queue = append(s.queue, bytes.Repeat([]byte{'a'}, 1024))
		s.offset = 1024
		s.mu.Unlock()

		hardExpiry := t0.Add(fileUploadLifetime)
		buf := make([]byte, 16)
		// Step by 40s until t0 + 14m40s (22 steps = 880s).
		for range 22 {
			clock.Advance(40 * time.Second)
			n, err := s.Read(buf)
			if err != nil || n != 16 {
				t.Fatalf("Read before hardExpiry = (%d, %v), want (16, nil)", n, err)
			}
		}

		s.mu.Lock()
		if !s.nextExpiry.Equal(hardExpiry) {
			s.mu.Unlock()
			t.Fatalf("nextExpiry at 14m40s = %v, want hardExpiry %v", s.nextExpiry, hardExpiry)
		}
		s.mu.Unlock()

		// Advance 20s to hit t0 + 15m00s exactly: Read must fail with hard timeout and state=failed.
		clock.Advance(20 * time.Second)
		if n, err := s.Read(buf); err == nil || n != 0 {
			t.Fatalf("Read at hardExpiry = (%d, %v), want (0, timeout error)", n, err)
		} else {
			class, _ := uploadErrorDetails(err)
			if class.status != http.StatusGatewayTimeout || class.code != "upload_timeout" {
				t.Fatalf("Read hardExpiry class = %+v, want 504 upload_timeout", class)
			}
		}
		s.mu.Lock()
		state := s.state
		s.mu.Unlock()
		if state != uploadFailed {
			t.Fatalf("receiving hardExpiry state = %q, want failed", state)
		}
	})
}

func TestFileUploadSessionOffsetAndChunkSizeValidation(t *testing.T) {
	var copyStarted atomic.Bool
	received := make(chan int, 1)
	s := newFileUploadSession(t.Context(), uploadOwner{}, func(_ context.Context, r io.Reader) error {
		copyStarted.Store(true)
		n, err := io.Copy(io.Discard, r)
		received <- int(n)
		return err
	})

	// Non-zero initial offset is rejected without holding the append slot.
	if err := s.beginAppend(t.Context(), 1); !errors.Is(err, errUploadOffset) {
		t.Fatalf("beginAppend(1) = %v, want errUploadOffset", err)
	}

	// Zero-byte finishAppend releases reservation without advancing offset or starting worker.
	if err := s.beginAppend(t.Context(), 0); err != nil {
		t.Fatalf("beginAppend(0) for zero release: %v", err)
	}
	if offset, err := s.finishAppend(t.Context(), nil); err != nil || offset != 0 {
		t.Fatalf("finishAppend(nil) = (%d, %v), want (0, nil)", offset, err)
	}
	if err := s.beginAppend(t.Context(), 0); err != nil {
		t.Fatalf("beginAppend(0) for empty slice: %v", err)
	}
	if offset, err := s.finishAppend(t.Context(), []byte{}); err != nil || offset != 0 {
		t.Fatalf("finishAppend(empty) = (%d, %v), want (0, nil)", offset, err)
	}
	if copyStarted.Load() {
		t.Fatal("zero-byte finishAppend must not start copy worker")
	}

	// Zero total completion is rejected.
	if err := s.complete(t.Context(), 0); !errors.Is(err, errUploadTotal) {
		t.Fatalf("complete(0) = %v, want errUploadTotal", err)
	}

	// Oversized chunk (> 1 MiB) is rejected without advancing offset or starting worker.
	if err := s.beginAppend(t.Context(), 0); err != nil {
		t.Fatalf("beginAppend(0) for oversized: %v", err)
	}
	oversized := make([]byte, fileUploadChunkBytes+1)
	if offset, err := s.finishAppend(t.Context(), oversized); !errors.Is(err, errUploadChunkTooLarge) || offset != 0 {
		t.Fatalf("finishAppend(1MiB+1) = (%d, %v), want (0, errUploadChunkTooLarge)", offset, err)
	}
	if copyStarted.Load() {
		t.Fatal("oversized chunk must not start copy worker")
	}

	// Exact 1 MiB chunk succeeds and starts copy worker.
	exact := bytes.Repeat([]byte{'m'}, fileUploadChunkBytes)
	offset := appendUploadChunk(t, s, 0, exact)
	if offset != fileUploadChunkBytes {
		t.Fatalf("offset after 1 MiB chunk = %d, want %d", offset, fileUploadChunkBytes)
	}

	// Stale and future offsets are rejected.
	if err := s.beginAppend(t.Context(), 0); !errors.Is(err, errUploadOffset) {
		t.Fatalf("stale offset = %v, want errUploadOffset", err)
	}
	if err := s.beginAppend(t.Context(), offset+1); !errors.Is(err, errUploadOffset) {
		t.Fatalf("future offset = %v, want errUploadOffset", err)
	}

	// Mismatched totals are rejected before completion.
	if err := s.complete(t.Context(), offset-1); !errors.Is(err, errUploadTotal) {
		t.Fatalf("short total = %v, want errUploadTotal", err)
	}
	if err := s.complete(t.Context(), offset+1); !errors.Is(err, errUploadTotal) {
		t.Fatalf("excess total = %v, want errUploadTotal", err)
	}

	if err := s.complete(t.Context(), offset); err != nil {
		t.Fatalf("complete exact total: %v", err)
	}
	if got := <-received; got != fileUploadChunkBytes {
		t.Fatalf("worker read %d bytes, want %d", got, fileUploadChunkBytes)
	}
}

func TestFileUploadSessionConcurrentAppendAndCompleteConflicts(t *testing.T) {
	eofReached := make(chan struct{})
	releaseFinish := make(chan struct{})

	s := newFileUploadSession(t.Context(), uploadOwner{}, func(_ context.Context, r io.Reader) error {
		if _, err := io.Copy(io.Discard, r); err != nil {
			return err
		}
		close(eofReached)
		<-releaseFinish
		return nil
	})

	offset := appendUploadChunk(t, s, 0, []byte("hello"))

	// Hold an active append reservation: concurrent append and complete must both report busy.
	if err := s.beginAppend(t.Context(), offset); err != nil {
		t.Fatalf("beginAppend: %v", err)
	}
	if err := s.beginAppend(t.Context(), offset); !errors.Is(err, errUploadAppendBusy) {
		t.Fatalf("duplicate beginAppend = %v, want errUploadAppendBusy", err)
	}
	if err := s.complete(t.Context(), offset); !errors.Is(err, errUploadAppendBusy) {
		t.Fatalf("complete during append = %v, want errUploadAppendBusy", err)
	}
	offset, err := s.finishAppend(t.Context(), []byte("world"))
	if err != nil {
		t.Fatalf("finishAppend: %v", err)
	}

	// Start completion and wait until the extractor hits EOF.
	firstComplete := make(chan error, 1)
	go func() {
		firstComplete <- s.complete(t.Context(), offset)
	}()
	select {
	case <-eofReached:
	case <-time.After(time.Second):
		t.Fatal("extractor did not reach EOF")
	}

	// While completing: second complete gets errUploadFinishing; append and abort get errUploadState.
	if err := s.complete(t.Context(), offset); !errors.Is(err, errUploadFinishing) {
		t.Fatalf("duplicate complete = %v, want errUploadFinishing", err)
	}
	if err := s.beginAppend(t.Context(), offset); !errors.Is(err, errUploadState) {
		t.Fatalf("append during completing = %v, want errUploadState", err)
	}
	if err := s.abort(); !errors.Is(err, errUploadState) {
		t.Fatalf("abort during completing = %v, want errUploadState", err)
	}

	// Let completion succeed, then verify idempotent complete replay and rejected abort/append.
	close(releaseFinish)
	if err := <-firstComplete; err != nil {
		t.Fatalf("first complete: %v", err)
	}
	if err := s.complete(t.Context(), offset); err != nil {
		t.Fatalf("replayed complete after success = %v, want nil", err)
	}
	if err := s.abort(); !errors.Is(err, errUploadState) {
		t.Fatalf("abort after completed = %v, want errUploadState", err)
	}
	if err := s.beginAppend(t.Context(), offset); !errors.Is(err, errUploadState) {
		t.Fatalf("append after completed = %v, want errUploadState", err)
	}
}

func TestFileUploadSessionCancelExpiryAndFailureRetention(t *testing.T) {
	t.Run("abort cancels idempotently and wakes blocked reader", func(t *testing.T) {
		firstReadDone := make(chan struct{})
		readErr := make(chan error, 1)
		s := newFileUploadSession(t.Context(), uploadOwner{}, func(_ context.Context, r io.Reader) error {
			buf := make([]byte, 16)
			if _, err := r.Read(buf); err != nil {
				return err
			}
			close(firstReadDone)
			// Second Read blocks waiting for more data until abort.
			_, err := r.Read(buf)
			readErr <- err
			return err
		})
		appendUploadChunk(t, s, 0, []byte("seed"))
		select {
		case <-firstReadDone:
		case <-time.After(time.Second):
			t.Fatal("worker did not complete initial Read")
		}

		if err := s.abort(); err != nil {
			t.Fatalf("first abort: %v", err)
		}
		if err := s.abort(); err != nil {
			t.Fatalf("second abort should be idempotent: %v", err)
		}
		select {
		case err := <-readErr:
			if !errors.Is(err, errUploadCancelled) {
				t.Fatalf("reader err after abort = %v, want errUploadCancelled", err)
			}
		case <-time.After(time.Second):
			t.Fatal("blocked reader did not wake on abort")
		}
		if err := s.beginAppend(t.Context(), 4); !errors.Is(err, errUploadState) {
			t.Fatalf("append after abort = %v, want errUploadState", err)
		}
	})

	t.Run("idle expiry during receiving cancels with timeout", func(t *testing.T) {
		t0 := time.Date(2026, 12, 9, 15, 0, 0, 0, time.UTC)
		clock := newFakeUploadClock(t0)
		s := newFileUploadSessionWithClock(t.Context(), uploadOwner{}, nil, clock.Now)

		clock.Advance(fileUploadIdle)
		if err := s.beginAppend(t.Context(), 0); !errors.Is(err, errUploadState) {
			t.Fatalf("beginAppend after idle expiry = %v, want errUploadState", err)
		}
		s.mu.Lock()
		state, retainedErr := s.state, s.err
		s.mu.Unlock()
		if state != uploadCancelled {
			t.Fatalf("idle expiry state = %q, want cancelled", state)
		}
		class, _ := uploadErrorDetails(retainedErr)
		if class.status != http.StatusGatewayTimeout || class.code != "upload_timeout" {
			t.Fatalf("idle expiry error class = %+v, want 504 upload_timeout", class)
		}
		if err := s.abort(); err != nil {
			t.Fatalf("abort after idle-cancelled session = %v, want nil", err)
		}

		// A queued session whose idle deadline already elapsed must not be revived by Read.
		queued := newFileUploadSessionWithClock(t.Context(), uploadOwner{}, nil, clock.Now)
		queued.mu.Lock()
		queued.queue = append(queued.queue, []byte("stale"))
		queued.offset = 5
		queued.mu.Unlock()
		clock.Advance(fileUploadIdle)
		if n, err := queued.Read(make([]byte, 5)); n != 0 || err == nil {
			t.Fatalf("Read after idle expiry = (%d, %v), want (0, timeout error)", n, err)
		} else {
			class, _ := uploadErrorDetails(err)
			if class.status != http.StatusGatewayTimeout || class.code != "upload_timeout" {
				t.Fatalf("Read idle expiry class = %+v, want 504 upload_timeout", class)
			}
		}
		queued.mu.Lock()
		queuedState := queued.state
		queued.mu.Unlock()
		if queuedState != uploadCancelled {
			t.Fatalf("queued idle expiry state = %q, want cancelled", queuedState)
		}
	})

	t.Run("parent shutdown during completing fails completion", func(t *testing.T) {
		parent, shutdown := context.WithCancel(t.Context())
		defer shutdown()
		drained := make(chan struct{})
		release := make(chan struct{})
		defer close(release)

		s := newFileUploadSession(parent, uploadOwner{}, func(_ context.Context, r io.Reader) error {
			if _, err := io.Copy(io.Discard, r); err != nil {
				return err
			}
			close(drained)
			<-release
			return nil
		})
		appendUploadChunk(t, s, 0, []byte("data"))

		result := make(chan error, 1)
		go func() { result <- s.complete(t.Context(), 4) }()
		select {
		case <-drained:
		case <-time.After(time.Second):
			t.Fatal("extractor did not reach EOF")
		}
		shutdown()
		select {
		case err := <-result:
			if err == nil {
				t.Fatal("complete returned nil on parent shutdown")
			}
		case <-time.After(time.Second):
			t.Fatal("complete did not wake on parent shutdown")
		}
		s.mu.Lock()
		state := s.state
		s.mu.Unlock()
		if state != uploadFailed {
			t.Fatalf("shutdown completing state = %q, want failed", state)
		}
	})

	t.Run("extractor failure and early EOF retain bounded typed errors", func(t *testing.T) {
		s := newFileUploadSession(t.Context(), uploadOwner{}, func(_ context.Context, r io.Reader) error {
			if _, err := io.Copy(io.Discard, r); err != nil {
				return err
			}
			return &boxlite.Error{Code: boxlite.ErrAlreadyExists, Message: strings.Repeat("é", 4096)}
		})
		appendUploadChunk(t, s, 0, []byte("data"))

		err1 := s.complete(t.Context(), 4)
		err2 := s.complete(t.Context(), 4)
		if err1 == nil || err2 == nil || err1.Error() != err2.Error() {
			t.Fatalf("retained error mismatch: err1=%v err2=%v", err1, err2)
		}
		class, msg := uploadErrorDetails(err1)
		if class.status != http.StatusConflict || class.code != "already_exists" ||
			len(msg) == 0 || len(msg) > maxRetainedErrorBytes || !utf8.ValidString(msg) {
			t.Fatalf("unexpected retained error: class=%+v len=%d valid=%t", class, len(msg), utf8.ValidString(msg))
		}
		if err := s.abort(); !errors.Is(err, errUploadState) {
			t.Fatalf("abort after failed = %v, want errUploadState", err)
		}

		// Early nil return from copy worker before completion becomes ErrUnexpectedEOF failure.
		earlyDone := make(chan struct{})
		early := newFileUploadSession(t.Context(), uploadOwner{}, func(_ context.Context, _ io.Reader) error {
			defer close(earlyDone)
			return nil
		})
		appendUploadChunk(t, early, 0, []byte("data"))
		<-earlyDone
		waitForSessionCondition(t, early, time.Second, func() bool { return early.state == uploadFailed })
		if err := early.complete(t.Context(), 4); err == nil {
			t.Fatal("expected retained error after premature worker exit")
		}
	})

	t.Run("ReportCopyInFailure marks session failed", func(t *testing.T) {
		s := newFileUploadSession(t.Context(), uploadOwner{}, nil)
		s.ReportCopyInFailure(&boxlite.Error{Code: boxlite.ErrStorage, Message: "disk full"})
		s.mu.Lock()
		state, retained := s.state, s.err
		s.mu.Unlock()
		if state != uploadFailed {
			t.Fatalf("state = %q, want failed", state)
		}
		class, msg := uploadErrorDetails(retained)
		if class.code != "storage_error" || msg != "disk full" {
			t.Fatalf("retained = (%+v, %q), want storage_error / disk full", class, msg)
		}
	})
}

func TestFileUploadSessionLifetimeCancellationAndCheckBox(t *testing.T) {
	t.Run("lifetime cancellation during receiving cancels with box_stopped", func(t *testing.T) {
		lifeCtx, revoke := context.WithCancel(t.Context())
		s := newFileUploadSession(t.Context(), uploadOwner{}, func(ctx context.Context, r io.Reader) error {
			_, err := io.Copy(io.Discard, r)
			return err
		})
		s.bindTarget(fileUploadTarget{
			lifetime: lifeCtx,
		})
		appendUploadChunk(t, s, 0, []byte("abc"))

		revoke()
		waitForSessionCondition(t, s, time.Second, func() bool { return s.state == uploadCancelled })
		s.mu.Lock()
		retained := s.err
		s.mu.Unlock()
		class, _ := uploadErrorDetails(retained)
		if class.status != http.StatusConflict || class.code != "box_stopped" {
			t.Fatalf("revoked receiving class = %+v, want 409 box_stopped", class)
		}
		if err := s.beginAppend(t.Context(), 3); !errors.Is(err, errUploadState) {
			t.Fatalf("beginAppend after revocation = %v, want errUploadState", err)
		}
	})

	t.Run("revocation during completing fails with box_stopped", func(t *testing.T) {
		lifeCtx, revoke := context.WithCancel(t.Context())
		drained := make(chan struct{})
		release := make(chan struct{})
		defer close(release)

		s := newFileUploadSession(t.Context(), uploadOwner{}, func(_ context.Context, r io.Reader) error {
			if _, err := io.Copy(io.Discard, r); err != nil {
				return err
			}
			close(drained)
			<-release
			return nil
		})
		s.bindTarget(fileUploadTarget{lifetime: lifeCtx})
		appendUploadChunk(t, s, 0, []byte("xyz"))

		done := make(chan error, 1)
		go func() { done <- s.complete(t.Context(), 3) }()
		<-drained
		revoke()

		select {
		case err := <-done:
			if err == nil {
				t.Fatal("expected error when lifetime canceled during completing")
			}
			class, _ := uploadErrorDetails(err)
			if class.status != http.StatusConflict || class.code != "box_stopped" {
				t.Fatalf("revoked completing class = %+v, want 409 box_stopped", class)
			}
		case <-time.After(time.Second):
			t.Fatal("complete did not wake on lifetime cancellation")
		}
		s.mu.Lock()
		state := s.state
		s.mu.Unlock()
		if state != uploadFailed {
			t.Fatalf("revoked completing state = %q, want failed", state)
		}
	})

	t.Run("already canceled lifetime invalidates immediately on bindTarget", func(t *testing.T) {
		canceledLife, cancel := context.WithCancel(t.Context())
		cancel()
		s := newFileUploadSession(t.Context(), uploadOwner{}, nil)
		s.bindTarget(fileUploadTarget{lifetime: canceledLife})
		s.mu.Lock()
		state, retained := s.state, s.err
		s.mu.Unlock()
		if state != uploadCancelled {
			t.Fatalf("state = %q, want cancelled", state)
		}
		class, _ := uploadErrorDetails(retained)
		if class.code != "box_stopped" {
			t.Fatalf("error code = %q, want box_stopped", class.code)
		}
	})

	t.Run("checkBox invalidates on box_stopped and propagates transient errors", func(t *testing.T) {
		transient := &boxlite.Error{Code: boxlite.ErrRpc, Message: "temporary"}
		var liveErr error = transient
		var checks atomic.Int32

		s := newFileUploadSession(t.Context(), uploadOwner{}, nil)
		s.bindTarget(fileUploadTarget{
			checkLive: func(context.Context) error {
				checks.Add(1)
				return liveErr
			},
		})

		if err := s.checkBox(t.Context()); !errors.Is(err, transient) {
			t.Fatalf("transient checkBox = %v, want %v", err, transient)
		}
		s.mu.Lock()
		if s.state != uploadReceiving {
			s.mu.Unlock()
			t.Fatalf("transient error changed state to %q", s.state)
		}
		s.mu.Unlock()

		liveErr = errUploadBoxStopped
		if err := s.checkBox(t.Context()); err != nil {
			t.Fatalf("stopped checkBox = %v, want nil (session invalidated)", err)
		}
		s.mu.Lock()
		state, retained := s.state, s.err
		s.mu.Unlock()
		if state != uploadCancelled {
			t.Fatalf("state after stopped checkBox = %q, want cancelled", state)
		}
		class, _ := uploadErrorDetails(retained)
		if class.code != "box_stopped" {
			t.Fatalf("code = %q, want box_stopped", class.code)
		}

		// Subsequent checkBox on terminal session skips checkLive.
		before := checks.Load()
		if err := s.checkBox(t.Context()); err != nil {
			t.Fatalf("terminal checkBox = %v, want nil", err)
		}
		if checks.Load() != before {
			t.Fatal("checkLive was called on terminal session")
		}
	})
}
