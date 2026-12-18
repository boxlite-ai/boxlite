// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI

package boxlite

import (
	"bytes"
	"context"
	"errors"
	"io"
	"syscall"
	"testing"

	sdk "github.com/boxlite-ai/boxlite/sdks/go"
)

func TestExecManagerCanceledSDKCallsPreserveCache(t *testing.T) {
	// The SDK checks cancellation before acquiring a native handle.
	ctx, cancel := context.WithCancel(t.Context())
	cancel()
	box := &sdk.Box{}
	m := newQuietManager(t)
	if id, err := m.Start(ctx, box, "box", StartOptions{Command: "true"}); id != "" || !errors.Is(err, context.Canceled) {
		t.Fatalf("canceled start = %q, %v", id, err)
	}
	if got, err := m.Resolve(ctx, box, "main", "box"); got != nil || !errors.Is(err, context.Canceled) {
		t.Fatalf("uncached lookup = %p, %v", got, err)
	}
	if h, err := (sdkExecutionSource{box: box}).get(ctx, "main"); h != nil || !errors.Is(err, context.Canceled) {
		t.Fatalf("canceled get = %v, %v", h, err)
	}
	if len(m.execs) != 0 {
		t.Fatal("canceled operations registered a session")
	}

	e := registerStub(t, m, "main", &stubExecHandle{})
	e.BoxID = "box"
	if got, err := m.Attach(ctx, box, e.ID, "other"); got != nil || !errors.Is(err, ErrBoxMismatch) {
		t.Fatalf("cross-box attach = %p, %v", got, err)
	}
	if got, err := m.Attach(ctx, box, e.ID, e.BoxID); got != e || err != nil {
		t.Fatalf("cached broadcaster was not reused: %p, %v", got, err)
	}
	e.recovered = true
	if got, err := m.Attach(ctx, box, e.ID, e.BoxID); got != nil || !errors.Is(err, context.Canceled) {
		t.Fatalf("canceled output acquisition = %p, %v", got, err)
	}
	if e.streamExecution != nil || e.StdinWriter() != nil {
		t.Fatal("failed attach installed streams")
	}
	m.watchRecovered(e)
	if got, err := m.Resolve(ctx, box, e.ID, e.BoxID); got != e || err != nil {
		t.Fatalf("inventory failure lost retained status: %p, %v", got, err)
	}
	if got, err := m.Attach(ctx, box, e.ID, e.BoxID); got != nil || !errors.Is(err, ErrExecClosed) {
		t.Fatalf("attach after exit = %p, %v", got, err)
	}
}

func TestExecManagerClosedSDKHandle(t *testing.T) {
	h := sdkExec{inner: &sdk.Execution{}}
	if err := h.Close(); err != nil {
		t.Fatal(err)
	}
	ctx := t.Context()
	_, waitErr := h.Wait(ctx)
	for op, err := range map[string]error{
		"wait":   waitErr,
		"kill":   h.Kill(ctx),
		"signal": h.Signal(ctx, int(syscall.SIGTERM)),
		"resize": h.ResizeTTY(ctx, 24, 80),
	} {
		if !sdk.IsInvalidState(err) {
			t.Errorf("%s on closed execution = %v, want SDK invalid state", op, err)
		}
	}
}

type recoverySource struct {
	inventoryExecutionSource
	getHandle func(string) (execHandle, error)
}

func (s *recoverySource) get(_ context.Context, id string) (execHandle, error) {
	return s.getHandle(id)
}

type recoveryHandle struct {
	stubExecHandle
	code, waits, closes int
	waitErr             error
}

func (h *recoveryHandle) Wait(context.Context) (int, error) {
	h.waits++
	return h.code, h.waitErr
}

func (h *recoveryHandle) Close() error {
	h.closes++
	return nil
}

func TestExecManagerInventoryMissAndFailedGet(t *testing.T) {
	m := newQuietManager(t)
	s := &recoverySource{}
	s.entries = []sdk.ExecutionInfo{{ExecutionID: "other"}}
	if got, err := m.resolve(t.Context(), s, "main", "box"); got != nil || !errors.Is(err, ErrExecNotFound) {
		t.Fatalf("missing inventory entry = %p, %v", got, err)
	}
	s.entries = append(s.entries, sdk.ExecutionInfo{ExecutionID: "main"})
	s.getHandle = func(id string) (execHandle, error) {
		if id != "main" {
			t.Fatalf("get requested %q instead of main", id)
		}
		return nil, io.ErrUnexpectedEOF
	}
	if got, err := m.resolve(t.Context(), s, "main", "box"); got != nil || !errors.Is(err, io.ErrUnexpectedEOF) {
		t.Fatalf("failed recovery = %p, %v", got, err)
	}
	if _, ok := m.Get("main"); ok {
		t.Fatal("failed get left a cached execution")
	}
}

func TestExecManagerResolveLosesRegistrationRace(t *testing.T) {
	for _, owner := range []string{"box", "other"} {
		t.Run(owner, func(t *testing.T) {
			m := newQuietManager(t)
			winner := &ManagedExec{BoxID: owner}
			loser := &recoveryHandle{}
			s := &recoverySource{}
			s.entries = []sdk.ExecutionInfo{{ExecutionID: "main"}}
			s.getHandle = func(id string) (execHandle, error) {
				// Publish the competing execution while resolve is outside the registry lock.
				m.Register(id, winner)
				return loser, nil
			}
			got, err := m.resolve(t.Context(), s, "main", "box")
			if owner == "box" {
				if got != winner || err != nil {
					t.Fatalf("did not reuse winner: %p, %v", got, err)
				}
			} else if got != nil || !errors.Is(err, ErrBoxMismatch) {
				t.Fatalf("cross-box race = %p, %v", got, err)
			}
			if current, _ := m.Get("main"); current != winner || loser.closes != 1 || loser.waits != 0 {
				t.Fatalf("cached=%p want %p, losing handle closes=%d waits=%d", current, winner, loser.closes, loser.waits)
			}
		})
	}
}

type recoveredOutput struct {
	inventoryExecutionSource
	stream recoveryHandle
	stdin  bytes.Buffer
	claims int
}

func (s *recoveredOutput) attach(_ context.Context, _ string, stdout, stderr io.Writer) (execHandle, io.Writer, error) {
	s.claims++
	_, _ = io.WriteString(stdout, "out")
	_, _ = io.WriteString(stderr, "err")
	return &s.stream, &s.stdin, nil
}

func TestAttachMainInventory(t *testing.T) {
	m := newQuietManager(t)
	s := &recoveredOutput{}
	s.entries = []sdk.ExecutionInfo{{ExecutionID: "other"}}
	if _, id, err := m.attachMain(t.Context(), s, "box"); id != "" || !errors.Is(err, ErrExecNotFound) {
		t.Fatalf("missing main: id=%q, err=%v", id, err)
	}
	e := registerStub(t, m, "guest-id", &stubExecHandle{})
	e.BoxID = "box"
	e.recovered = true
	s.entries = append(s.entries, sdk.ExecutionInfo{ExecutionID: e.ID, IsMainSession: true})
	if _, _, err := m.attachMain(t.Context(), s, "another"); !errors.Is(err, ErrBoxMismatch) {
		t.Fatalf("cross-box attach: %v", err)
	}
	for range 2 {
		got, _, err := m.attachMain(t.Context(), s, "box")
		if err != nil || got != e || s.claims != 1 {
			t.Fatalf("main = %p, want %p with one reader, claims=%d, err=%v", got, e, s.claims, err)
		}
	}
}

func TestExecManagerRecoveredOutputDrainsOnce(t *testing.T) {
	for _, tc := range []struct {
		name                string
		controlErr, wantErr error
	}{
		{"drain failure", nil, io.ErrUnexpectedEOF},
		{"control failure takes precedence", context.Canceled, context.Canceled},
	} {
		t.Run(tc.name, func(t *testing.T) {
			m := newQuietManager(t)
			control := &recoveryHandle{code: 42, waitErr: tc.controlErr}
			e := registerStub(t, m, "main", &control.stubExecHandle)
			e.SetExecHandle(control)
			e.recovered = true
			s := &recoveredOutput{}
			s.stream.waitErr = io.ErrUnexpectedEOF
			for range 2 {
				if got, err := m.attach(t.Context(), s, e); got != e || err != nil {
					t.Fatalf("attach = %p, %v", got, err)
				}
			}
			if s.claims != 1 || e.StdinWriter() != &s.stdin {
				t.Fatalf("output claims=%d, stdin=%p", s.claims, e.StdinWriter())
			}
			if n, err := e.AttachWriteStdin([]byte("in")); n != 2 || err != nil || s.stdin.String() != "in" {
				t.Fatalf("stdin write = %d, %v, delivered %q", n, err, s.stdin.String())
			}
			out, stderr, cancel := e.Subscribe(0)
			defer cancel()
			m.watchRecovered(e)
			if !e.isDone() || e.ExitCode != 42 || !errors.Is(e.Err, tc.wantErr) {
				t.Fatalf("done=%t, exit=%d, err=%v", e.isDone(), e.ExitCode, e.Err)
			}
			for _, h := range []*recoveryHandle{control, &s.stream} {
				if h.waits != 1 || h.closes != 1 {
					t.Fatalf("waits=%d closes=%d, want one each", h.waits, h.closes)
				}
			}
			requireExecStream(t, out, "out")
			requireExecStream(t, stderr, "err")
		})
	}
}
