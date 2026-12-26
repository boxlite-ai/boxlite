// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI

package boxlite

import (
	"context"
	"errors"
	"io"
	"slices"
	"syscall"
	"testing"
	"testing/synctest"
	"time"
)

// All producers have finished synchronously. An open channel is a failure, not a wait.
func requireExecStream(t *testing.T, sub *streamSub, chunks ...string) {
	t.Helper()
	for _, want := range chunks {
		select {
		case got, ok := <-sub.Chan():
			if !ok || string(got) != want {
				t.Fatalf("stream chunk = %q, open=%t, want %q", got, ok, want)
			}
		default:
			t.Fatalf("missing chunk %q", want)
		}
	}
	select {
	case extra, ok := <-sub.Chan():
		if ok {
			t.Fatalf("unexpected chunk %q after final output", extra)
		}
	default:
		t.Fatal("stream did not close")
	}
}

func TestExecManagerBackpressureIsPerSubscriber(t *testing.T) {
	bus := newStreamBus(0)
	slow, cancel := bus.Subscribe(1)
	fast, stop := bus.Subscribe(0)
	defer stop()
	for _, text := range []string{"", "a", "bc", "def"} {
		buf := []byte(text)
		if n, err := bus.Write(buf); n != len(buf) || err != nil {
			t.Fatalf("write %q = %d, %v", text, n, err)
		}
		clear(buf) // The SDK may reuse its buffer immediately.
	}
	cancel()
	cancel()
	bus.close()
	bus.close()
	if slow.Dropped() != 5 || fast.Dropped() != 0 {
		t.Fatalf("dropped bytes: slow=%d fast=%d", slow.Dropped(), fast.Dropped())
	}
	requireExecStream(t, slow, "a")
	requireExecStream(t, fast, "a", "bc", "def")
	late, release := bus.Subscribe(1)
	defer release()
	if late.Replayed() != 6 || late.Dropped() != 0 {
		t.Fatalf("late replayed=%d dropped=%d", late.Replayed(), late.Dropped())
	}
	requireExecStream(t, late, "abcdef")
}

type ttyRecorder struct {
	stubExecHandle
	sizes [][2]int
}

func (h *ttyRecorder) ResizeTTY(_ context.Context, rows, cols int) error {
	h.sizes = append(h.sizes, [2]int{rows, cols})
	return io.ErrClosedPipe
}

func TestExecManagerControlGuardsAndForwarding(t *testing.T) {
	m := newQuietManager(t)
	const sig = int(syscall.SIGINT)
	for _, err := range []error{m.Signal("missing", sig), m.ResizeTTY("missing", 24, 80), m.Kill("missing")} {
		if !errors.Is(err, ErrExecNotFound) {
			t.Errorf("unknown execution: %v, want ErrExecNotFound", err)
		}
	}
	h := &ttyRecorder{}
	h.signalFn = func(int) error { return io.ErrClosedPipe }
	e := &ManagedExec{}
	e.SetExecHandle(h)
	m.Register("shell", e)
	if err := e.AttachCloseStdin(); err == nil {
		t.Error("closed absent stdin without error")
	}
	if err := m.ResizeTTY(e.ID, 24, 80); !errors.Is(err, ErrExecNotTTY) || e.AttachResize(24, 80) == nil {
		t.Fatal("non-TTY execution accepted resize")
	}
	e.TTY = true
	first, _ := e.MarkConnected()
	second, occupied := e.MarkConnected()
	if !first || second || occupied != e.AttachState() {
		t.Fatal("attach slot was not exclusive")
	}
	if state := e.AttachState(); !state.Connected || state.ConnectedAt.IsZero() || state.Sessions != 1 || state.Reaping {
		t.Fatalf("attach state = %+v", state)
	}
	for _, err := range []error{m.ResizeTTY(e.ID, 24, 80), e.AttachResize(40, 120), e.AttachSignal(sig)} {
		if !errors.Is(err, io.ErrClosedPipe) {
			t.Errorf("lost handle error: %v", err)
		}
	}
	e.stdinW = io.Discard
	e.Done = make(chan struct{})
	close(e.Done)
	for _, err := range []error{m.ResizeTTY(e.ID, 1, 2), m.Signal(e.ID, sig)} {
		if !errors.Is(err, ErrExecClosed) {
			t.Errorf("completed execution: %v, want ErrExecClosed", err)
		}
	}
	if n, err := e.AttachWriteStdin([]byte("x")); n != 0 || err == nil {
		t.Errorf("write after exit = %d, %v", n, err)
	}
	if e.AttachResize(1, 2) == nil || e.AttachSignal(sig) == nil {
		t.Error("completed execution accepted attach controls")
	}
	if signals, _ := h.snapshot(); !slices.Equal(signals, []int{sig}) || !slices.Equal(h.sizes, [][2]int{{24, 80}, {40, 120}}) {
		t.Fatalf("forwarded signals=%v sizes=%v", signals, h.sizes)
	}
}

func TestExecManagerRetryKillUntilSuccessful(t *testing.T) {
	for _, kind := range []string{"started", "recovered"} {
		t.Run(kind, func(t *testing.T) {
			m := newQuietManager(t)
			m.SetReapingForTest(time.Hour, time.Hour, time.Hour)
			h := &stubExecHandle{killFn: func() error { return io.ErrClosedPipe }}
			e := registerStub(t, m, "main", h)
			e.recovered = kind == "recovered"
			out, stderr, cancel := e.Subscribe(1)
			defer cancel()
			if err := m.Kill(e.ID); !errors.Is(err, io.ErrClosedPipe) {
				t.Fatalf("Kill = %v", err)
			}
			if connected, state := e.MarkConnected(); connected || !state.Reaping {
				t.Fatal("failed kill reopened the attach slot")
			}
			if err := m.Signal(e.ID, 1); !errors.Is(err, ErrExecReaping) {
				t.Fatalf("signal during reap = %v", err)
			}
			if err := m.ResizeTTY(e.ID, 24, 80); !errors.Is(err, ErrExecReaping) {
				t.Fatalf("resize during reap = %v", err)
			}
			m.runCleanupOnce(e.created.Add(time.Second))
			if current, _ := m.Get(e.ID); current != e {
				t.Fatal("failed retry evicted the execution")
			}
			_, _ = e.stdoutBus.Write([]byte("last"))
			h.killFn = nil
			m.runCleanupOnce(e.created.Add(2 * time.Second))
			if _, ok := m.Get(e.ID); ok {
				t.Fatal("successful retry did not evict")
			}
			if signals, kills := h.snapshot(); len(signals) != 0 || kills != 3 {
				t.Fatalf("signals=%v kills=%d, want only three kill attempts", signals, kills)
			}
			requireExecStream(t, out, "last")
			requireExecStream(t, stderr)
		})
	}
}

func TestExecManagerKillDoesNotEvictReplacement(t *testing.T) {
	m := newQuietManager(t)
	next := &ManagedExec{}
	h := &stubExecHandle{killFn: func() error {
		m.Register("main", next)
		return nil
	}}
	e := registerStub(t, m, "main", h)
	out, stderr, cancel := e.Subscribe(1)
	defer cancel()
	if err := m.Kill(e.ID); err != nil {
		t.Fatal(err)
	}
	if got, _ := m.Get(e.ID); got != next || next.AttachState().Reaping {
		t.Fatal("kill affected the replacement")
	}
	requireExecStream(t, out)
	requireExecStream(t, stderr)
}

func TestExecManagerClosedHandleEviction(t *testing.T) {
	for _, path := range []string{"kill", "orphan"} {
		t.Run(path, func(t *testing.T) {
			m := newQuietManager(t)
			m.SetReapingForTest(0, 0, time.Hour)
			h := &stubExecHandle{}
			e := registerStub(t, m, "shell", h)
			e.closed = true // Wait has released the handle but hasn't published Done yet.
			if path == "orphan" {
				m.runCleanupOnce(e.created.Add(time.Second))
			} else if err := m.Kill(e.ID); err != nil {
				t.Fatal(err)
			}
			if _, ok := m.Get(e.ID); ok || e.SignaledHUP || !e.ReapingKill || e.Escalating {
				t.Fatal("closed handle not evicted or escalation state left pending")
			}
			if signals, kills := h.snapshot(); len(signals) != 0 || kills != 0 {
				t.Fatalf("closed handle received signals=%v kills=%d", signals, kills)
			}
		})
	}
}

func TestExecManagerExitRetentionStartsAtFirstObservation(t *testing.T) {
	m := newQuietManager(t)
	m.SetReapingForTest(0, 0, time.Hour)
	h := &stubExecHandle{}
	e := registerStub(t, m, "long-running", h)
	out, stderr, cancel := e.Subscribe(1)
	defer cancel()
	close(e.Done)
	now := e.created.Add(2 * time.Hour)
	m.runCleanupOnce(now)
	m.runCleanupOnce(now.Add(5 * time.Minute))
	if current, _ := m.Get(e.ID); current != e || e.AttachState().Reaping {
		t.Fatal("retention expired early for a completed execution over the lifetime cap")
	}
	m.runCleanupOnce(now.Add(5*time.Minute + time.Nanosecond))
	connected, _ := e.MarkConnected()
	if _, ok := m.Get(e.ID); ok || connected {
		t.Fatal("expired execution still available for attach")
	}
	if signals, kills := h.snapshot(); len(signals) != 0 || kills != 0 {
		t.Fatalf("completed execution received signals=%v kills=%d", signals, kills)
	}
	requireExecStream(t, out)
	requireExecStream(t, stderr)
}

func TestExecManagerCleanupTickBoundaries(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		m := NewExecManager()
		defer m.Stop()
		m.SetReapingForTest(defaultCleanupTick, defaultCleanupTick, time.Hour)
		h := &stubExecHandle{}
		e := registerStub(t, m, "orphan", h)
		idle := registerStub(t, m, "no-clock", &stubExecHandle{})
		idle.LastDisconnectAt = time.Time{}
		connected := registerStub(t, m, "connected", &stubExecHandle{})
		connected.MarkConnected()
		synctest.Wait()
		// Each grace period lasts one full tick. Escalation requires strictly more.
		hup := []int{int(syscall.SIGHUP)}
		term := []int{int(syscall.SIGHUP), int(syscall.SIGTERM)}
		for tick, want := range []struct {
			signals []int
			kills   int
		}{
			{nil, 0}, {hup, 0},
			{hup, 0}, {term, 0},
			{term, 0}, {term, 1},
		} {
			time.Sleep(defaultCleanupTick) // Advance virtual time by one ticker interval.
			synctest.Wait()
			if signals, kills := h.snapshot(); !slices.Equal(signals, want.signals) || kills != want.kills {
				t.Fatalf("tick %d: signals=%v kills=%d, want %+v", tick+1, signals, kills, want)
			}
		}
		if _, ok := m.Get(e.ID); ok || idle.SignaledHUP || connected.SignaledHUP {
			t.Fatal("cleanup must reap only the orphan with a running disconnect clock")
		}
	})
}
