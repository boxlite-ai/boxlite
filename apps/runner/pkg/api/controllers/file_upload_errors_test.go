// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package controllers

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"
	"unicode/utf8"

	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/gin-gonic/gin"
)

func TestUploadErrorDetailsAndRespondUploadError(t *testing.T) {
	cases := []struct {
		name       string
		err        error
		status     int
		errorType  string
		code       string
		retryAfter string
	}{
		{"box_stopped", errUploadBoxStopped, http.StatusConflict, "StoppedError", "box_stopped", ""},
		{"offset", errUploadOffset, http.StatusConflict, "ConflictError", "upload_offset_mismatch", ""},
		{"append_busy", errUploadAppendBusy, http.StatusConflict, "ConflictError", "upload_append_in_progress", ""},
		{"finishing", errUploadFinishing, http.StatusConflict, "ConflictError", "completion_in_progress", "1"},
		{"total", errUploadTotal, http.StatusConflict, "ConflictError", "upload_total_mismatch", ""},
		{"state", errUploadState, http.StatusConflict, "ConflictError", "upload_state_conflict", ""},
		{"cancelled", errUploadCancelled, http.StatusConflict, "ConflictError", "upload_state_conflict", ""},
		{"timeout", errUploadTimeout, http.StatusGatewayTimeout, "TimeoutError", "upload_timeout", ""},
		{"deadline", context.DeadlineExceeded, http.StatusGatewayTimeout, "TimeoutError", "upload_timeout", ""},
		{
			"runtime_unsupported",
			&boxlite.Error{Code: boxlite.ErrUnsupported, Message: "upgrade guest"},
			http.StatusBadRequest,
			"UnsupportedError",
			"unsupported",
			"",
		},
	}

	gin.SetMode(gin.TestMode)
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			recorder := httptest.NewRecorder()
			ctx, _ := gin.CreateTestContext(recorder)
			ctx.Request = httptest.NewRequest(http.MethodPost, "/v1/boxes/b/file-uploads", nil)

			respondUploadError(ctx, tc.err)

			if recorder.Code != tc.status {
				t.Fatalf("status = %d, want %d (body: %s)", recorder.Code, tc.status, recorder.Body.String())
			}
			if got := recorder.Header().Get("Retry-After"); got != tc.retryAfter {
				t.Fatalf("Retry-After = %q, want %q", got, tc.retryAfter)
			}
			var body map[string]any
			if err := json.Unmarshal(recorder.Body.Bytes(), &body); err != nil {
				t.Fatalf("unmarshal response: %v", err)
			}
			_, errorType, code, ok := errorEnvelope(body)
			if !ok {
				t.Fatalf("missing error envelope: %v", body)
			}
			if errorType != tc.errorType || code != tc.code {
				t.Fatalf("got (%q, %q), want (%q, %q)", errorType, code, tc.errorType, tc.code)
			}
		})
	}
}

func TestRetainUploadErrorTruncatesAndPreservesClass(t *testing.T) {
	if got := retainUploadError(nil); got != nil {
		t.Fatalf("retainUploadError(nil) = %v, want nil", got)
	}

	// Place a 3-byte rune across the 2048-byte boundary.
	oversized := strings.Repeat("a", maxRetainedErrorBytes-1) + "中" + strings.Repeat("b", 64)
	retained := retainUploadError(&boxlite.Error{
		Code:    boxlite.ErrAlreadyExists,
		Message: oversized,
	})
	if retained == nil {
		t.Fatal("expected non-nil retained error")
	}
	if len(retained.Error()) > maxRetainedErrorBytes {
		t.Fatalf("retained error length = %d, want <= %d", len(retained.Error()), maxRetainedErrorBytes)
	}
	if !utf8.ValidString(retained.Error()) {
		t.Fatalf("retained error is not valid UTF-8: %q", retained.Error())
	}

	class, msg := uploadErrorDetails(fmt.Errorf("wrapped: %w", retained))
	if class.status != http.StatusConflict || class.code != "already_exists" {
		t.Fatalf("retained class lost: %+v", class)
	}
	if msg != retained.Error() {
		t.Fatalf("retained message mismatch: got %q, want %q", msg, retained.Error())
	}

	invalidOnly := retainUploadError(&boxlite.Error{
		Code:    boxlite.ErrInvalidArgument,
		Message: "\xff\xfe\xfd",
	})
	if invalidOnly.Error() != "invalid_argument" {
		t.Fatalf("invalid-only message = %q, want fallback code %q", invalidOnly.Error(), "invalid_argument")
	}
}

type stubUploadBox struct {
	info            func(context.Context) (*boxlite.BoxInfo, error)
	copyIn          func(context.Context, string, io.Reader, ...boxlite.CopyInOption) error
	copiedPath      string
	copiedBytes     string
	copiedOptionCnt int
}

func (s *stubUploadBox) Info(ctx context.Context) (*boxlite.BoxInfo, error) {
	return s.info(ctx)
}

func (s *stubUploadBox) CopyInStream(ctx context.Context, guestDst string, r io.Reader, options ...boxlite.CopyInOption) error {
	if s.copyIn != nil {
		return s.copyIn(ctx, guestDst, r, options...)
	}
	data, err := io.ReadAll(r)
	if err != nil {
		return err
	}
	s.copiedPath = guestDst
	s.copiedBytes = string(data)
	s.copiedOptionCnt = len(options)
	return nil
}

func TestBindBoxUploadTargetChecksLiveIncarnation(t *testing.T) {
	startedAt := time.Date(2026, 12, 1, 10, 0, 0, 0, time.UTC)

	t.Run("rejects non-running box or canceled incarnation", func(t *testing.T) {
		stoppedBox := &stubUploadBox{
			info: func(context.Context) (*boxlite.BoxInfo, error) {
				return &boxlite.BoxInfo{State: boxlite.StateStopped}, nil
			},
		}
		if _, err := bindBoxUploadTarget(context.Background(), stoppedBox, context.Background(), nil, "/tmp/x", true); !errors.Is(err, errUploadBoxStopped) {
			t.Fatalf("stopped box: got %v, want errUploadBoxStopped", err)
		}

		runningBox := &stubUploadBox{
			info: func(context.Context) (*boxlite.BoxInfo, error) {
				return &boxlite.BoxInfo{State: boxlite.StateRunning, PID: 100, StartedAt: startedAt}, nil
			},
		}
		canceledCtx, cancel := context.WithCancel(context.Background())
		cancel()
		if _, err := bindBoxUploadTarget(context.Background(), runningBox, canceledCtx, nil, "/tmp/x", true); !errors.Is(err, errUploadBoxStopped) {
			t.Fatalf("canceled incarnation: got %v, want errUploadBoxStopped", err)
		}
	})

	t.Run("checkLive detects state, PID, StartedAt, and stopped/not-found errors", func(t *testing.T) {
		currentInfo := &boxlite.BoxInfo{State: boxlite.StateRunning, PID: 42, StartedAt: startedAt}
		var currentErr error
		box := &stubUploadBox{
			info: func(context.Context) (*boxlite.BoxInfo, error) {
				return currentInfo, currentErr
			},
		}

		target, err := bindBoxUploadTarget(context.Background(), box, context.Background(), func() func() { return func() {} }, "/workspace/out", false)
		if err != nil {
			t.Fatalf("bindBoxUploadTarget: %v", err)
		}
		if err := target.checkLive(context.Background()); err != nil {
			t.Fatalf("matching live info should pass, got %v", err)
		}

		currentInfo = &boxlite.BoxInfo{State: boxlite.StateRunning, PID: 99, StartedAt: startedAt}
		if err := target.checkLive(context.Background()); !errors.Is(err, errUploadBoxStopped) {
			t.Fatalf("PID change: got %v, want errUploadBoxStopped", err)
		}

		currentInfo = &boxlite.BoxInfo{State: boxlite.StateRunning, PID: 42, StartedAt: startedAt.Add(time.Second)}
		if err := target.checkLive(context.Background()); !errors.Is(err, errUploadBoxStopped) {
			t.Fatalf("StartedAt change: got %v, want errUploadBoxStopped", err)
		}

		currentInfo = &boxlite.BoxInfo{State: boxlite.StatePaused, PID: 42, StartedAt: startedAt}
		if err := target.checkLive(context.Background()); !errors.Is(err, errUploadBoxStopped) {
			t.Fatalf("state change: got %v, want errUploadBoxStopped", err)
		}

		currentInfo = nil
		currentErr = &boxlite.Error{Code: boxlite.ErrNotFound, Message: "gone"}
		if err := target.checkLive(context.Background()); !errors.Is(err, errUploadBoxStopped) {
			t.Fatalf("not found: got %v, want errUploadBoxStopped", err)
		}

		currentErr = &boxlite.Error{Code: boxlite.ErrStopped, Message: "stopped"}
		if err := target.checkLive(context.Background()); !errors.Is(err, errUploadBoxStopped) {
			t.Fatalf("stopped: got %v, want errUploadBoxStopped", err)
		}

		rpcErr := &boxlite.Error{Code: boxlite.ErrRpc, Message: "transient"}
		currentErr = rpcErr
		if err := target.checkLive(context.Background()); !errors.Is(err, rpcErr) {
			t.Fatalf("transient rpc error: got %v, want %v", err, rpcErr)
		}

		if err := target.copy(context.Background(), strings.NewReader("payload")); err != nil {
			t.Fatalf("copy: %v", err)
		}
		if box.copiedPath != "/workspace/out" || box.copiedBytes != "payload" || box.copiedOptionCnt != 1 {
			t.Fatalf("copy forwarded (%q, %q, opts=%d), want (%q, %q, opts=1)", box.copiedPath, box.copiedBytes, box.copiedOptionCnt, "/workspace/out", "payload")
		}
	})

	t.Run("checkLive rejects canceled lifetime even when box Info matches", func(t *testing.T) {
		box := &stubUploadBox{
			info: func(context.Context) (*boxlite.BoxInfo, error) {
				return &boxlite.BoxInfo{State: boxlite.StateRunning, PID: 42, StartedAt: startedAt}, nil
			},
		}
		lifetime, cancelLifetime := context.WithCancel(context.Background())
		target, err := bindBoxUploadTarget(context.Background(), box, lifetime, nil, "/workspace/out", true)
		if err != nil {
			t.Fatalf("bindBoxUploadTarget: %v", err)
		}
		cancelLifetime()

		if err := target.checkLive(context.Background()); !errors.Is(err, errUploadBoxStopped) {
			t.Fatalf("checkLive after lifetime cancel: got %v, want errUploadBoxStopped", err)
		}
	})

	t.Run("copy rejects canceled lifetime without calling CopyInStream", func(t *testing.T) {
		var copyCalls int
		box := &stubUploadBox{
			info: func(context.Context) (*boxlite.BoxInfo, error) {
				return &boxlite.BoxInfo{State: boxlite.StateRunning, PID: 42, StartedAt: startedAt}, nil
			},
			copyIn: func(context.Context, string, io.Reader, ...boxlite.CopyInOption) error {
				copyCalls++
				return nil
			},
		}
		lifetime, cancelLifetime := context.WithCancel(context.Background())
		target, err := bindBoxUploadTarget(context.Background(), box, lifetime, nil, "/workspace/out", true)
		if err != nil {
			t.Fatalf("bindBoxUploadTarget: %v", err)
		}
		cancelLifetime()

		if err := target.copy(context.Background(), strings.NewReader("payload")); !errors.Is(err, errUploadBoxStopped) {
			t.Fatalf("copy after lifetime cancel: got %v, want errUploadBoxStopped", err)
		}
		if copyCalls != 0 {
			t.Fatalf("CopyInStream called %d times after lifetime cancel, want 0", copyCalls)
		}
	})

	t.Run("canceling lifetime mid-copy cancels CopyInStream context", func(t *testing.T) {
		copyStarted := make(chan struct{})
		copyCtxDone := make(chan error, 1)
		box := &stubUploadBox{
			info: func(context.Context) (*boxlite.BoxInfo, error) {
				return &boxlite.BoxInfo{State: boxlite.StateRunning, PID: 42, StartedAt: startedAt}, nil
			},
			copyIn: func(ctx context.Context, _ string, _ io.Reader, _ ...boxlite.CopyInOption) error {
				close(copyStarted)
				<-ctx.Done()
				copyCtxDone <- ctx.Err()
				return ctx.Err()
			},
		}
		lifetime, cancelLifetime := context.WithCancel(context.Background())
		target, err := bindBoxUploadTarget(context.Background(), box, lifetime, nil, "/workspace/out", true)
		if err != nil {
			t.Fatalf("bindBoxUploadTarget: %v", err)
		}

		copyErrCh := make(chan error, 1)
		go func() {
			copyErrCh <- target.copy(context.Background(), strings.NewReader("payload"))
		}()

		select {
		case <-copyStarted:
		case <-time.After(time.Second):
			t.Fatal("CopyInStream did not start")
		}

		cancelLifetime()

		select {
		case ctxErr := <-copyCtxDone:
			if !errors.Is(ctxErr, context.Canceled) {
				t.Fatalf("CopyInStream ctx.Err() = %v, want context.Canceled", ctxErr)
			}
		case <-time.After(time.Second):
			t.Fatal("CopyInStream context was not canceled when lifetime was canceled mid-copy")
		}

		select {
		case err := <-copyErrCh:
			if !errors.Is(err, context.Canceled) {
				t.Fatalf("target.copy returned %v, want context.Canceled", err)
			}
		case <-time.After(time.Second):
			t.Fatal("target.copy did not return after lifetime cancel")
		}
	})
}
