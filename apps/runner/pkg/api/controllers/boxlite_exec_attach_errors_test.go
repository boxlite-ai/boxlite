// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI

package controllers

import (
	"bufio"
	"context"
	"encoding/json"
	"errors"
	"io"
	"net"
	"net/http"
	"net/http/httptest"
	"os"
	"strings"
	"sync"
	"testing"
	"testing/synctest"
	"time"

	"github.com/boxlite-ai/runner/pkg/boxlite"
	"github.com/boxlite-ai/runner/pkg/common"
	"github.com/gorilla/websocket"
)

func TestBoxliteAttachReapingRefusal(t *testing.T) {
	exec := seedManagedExec(withFreshExecManager(t), "reaping", &signalCapturingExec{})
	exec.ReapingKill = true
	counter := common.ExecAttachRefusals.WithLabelValues("reaping")
	before := counterValue(t, counter)
	w := runHandler(http.MethodGet, "/v1/boxes/:boxId/executions/:execId/attach",
		"/v1/boxes/box/executions/reaping/attach", nil, BoxliteExecAttach)
	assertErrorEnvelope(t, w, http.StatusConflict, "InvalidStateError", "invalid_state")
	if counterValue(t, counter) != before+1 || exec.AttachState().Sessions != 0 {
		t.Fatal("reaping refusal must count once without claiming the slot")
	}
}

// Use an unbuffered pipe so synctest can stop at a blocked WebSocket write
// and advance through the real controller deadlines without wall-clock waits.
type attachPipeWriter struct {
	*httptest.ResponseRecorder
	conn net.Conn
}

func (w attachPipeWriter) Hijack() (net.Conn, *bufio.ReadWriter, error) {
	return w.conn, bufio.NewReadWriter(bufio.NewReader(w.conn), bufio.NewWriter(w.conn)), nil
}

func attachSocketPair(t *testing.T) (server, client *websocket.Conn) {
	t.Helper()
	a, b := net.Pipe()
	t.Cleanup(func() { a.Close(); b.Close() })
	ready := make(chan *websocket.Conn, 1)
	go func() {
		dialer := websocket.Dialer{NetDialContext: func(context.Context, string, string) (net.Conn, error) { return b, nil }}
		conn, _, err := dialer.Dial("ws://box/attach", nil)
		if err != nil {
			t.Errorf("dial attach: %v", err)
		}
		ready <- conn
	}()
	req, err := http.ReadRequest(bufio.NewReader(a))
	if err != nil {
		t.Fatal(err)
	}
	server, err = attachUpgrader.Upgrade(attachPipeWriter{httptest.NewRecorder(), a}, req, nil)
	if err != nil {
		t.Fatal(err)
	}
	client = <-ready
	if client == nil {
		t.Fatal("attach handshake failed")
	}
	return server, client
}

// A registered test execution has no SDK output buses. Substitute just the
// subscription so stdin, controls, exit and slot state use managedExecAttach.
type pipeAttachExec struct {
	managedExecAttach
	stallDrain bool
}

func (e pipeAttachExec) Subscribe(int) (attachStream, attachStream, func()) {
	out, errOut := &stubStream{ch: make(chan []byte)}, &stubStream{ch: make(chan []byte)}
	return out, errOut, sync.OnceFunc(func() {
		if !e.stallDrain {
			close(out.ch)
		}
		close(errOut.ch)
	})
}

func TestBoxliteAttachRecoverableFrameErrors(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		server, client := attachSocketPair(t)
		handle := &signalCapturingExec{signalErr: errors.New("signal refused")}
		me := &boxlite.ManagedExec{ID: "live", Done: make(chan struct{}), ExitCode: 17}
		me.SetExecHandle(handle)
		me.MarkConnected()
		go runAttachLoop(t.Context(), server, pipeAttachExec{managedExecAttach{me}, false}, "box", me.ID, false)

		for _, tc := range []struct {
			kind          int
			data, message string
		}{
			{websocket.BinaryMessage, "input", "stdin write failed: execution live stdin is closed"},
			{websocket.TextMessage, `{`, "invalid control frame:"},
			{websocket.TextMessage, `{"type":"other"}`, `unknown control type "other"`},
			{websocket.TextMessage, `{"type":"resize","rows":12,"cols":80}`, "resize failed: execution live is not a TTY"},
			{websocket.TextMessage, `{"type":"signal","sig":2}`, "signal delivery failed: signal refused"},
			{websocket.TextMessage, `{"type":"stdin_eof"}`, "stdin close failed: execution live has no stdin"},
		} {
			if err := client.WriteMessage(tc.kind, []byte(tc.data)); err != nil {
				t.Fatal(err)
			}
			kind, data, err := client.ReadMessage()
			var frame struct{ Type, Message string }
			if err != nil || kind != websocket.TextMessage || json.Unmarshal(data, &frame) != nil || frame.Type != "error" || !strings.HasPrefix(frame.Message, tc.message) {
				t.Fatalf("after %q: frame=%d %s err=%v, want %q", tc.data, kind, data, err, tc.message)
			}
		}
		close(me.Done)
		_, data, err := client.ReadMessage()
		if err != nil || !jsonEqual(t, string(data), `{"type":"exit","exit_code":17}`) {
			t.Fatalf("exit: %s err=%v", data, err)
		}
		if _, _, err := client.ReadMessage(); !websocket.IsCloseError(err, websocket.CloseNormalClosure) {
			t.Fatalf("expected normal close: %v", err)
		}
		synctest.Wait()
		if me.AttachState().Connected || len(handle.signals) != 1 || handle.signals[0] != 2 {
			t.Errorf("slot=%+v signals=%v", me.AttachState(), handle.signals)
		}
	})
}

func TestBoxliteAttachStalledDrain(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		server, client := attachSocketPair(t)
		me := &boxlite.ManagedExec{ID: "stalled", Done: make(chan struct{})}
		me.MarkConnected()
		close(me.Done)
		go runAttachLoop(t.Context(), server, pipeAttachExec{managedExecAttach{me}, true}, "box", me.ID, false)
		_, data, err := client.ReadMessage()
		var closeErr *websocket.CloseError
		if !errors.As(err, &closeErr) || closeErr.Code != websocket.CloseInternalServerErr || closeErr.Text != "pump drain timed out" {
			t.Fatalf("expected close instead of exit: data=%s err=%v", data, err)
		}
		synctest.Wait()
		if me.AttachState().Connected {
			t.Fatal("drain timeout leaked slot")
		}
	})
}

func TestBoxliteAttachLostExitFrame(t *testing.T) {
	logs := captureAttachLogs(t)
	synctest.Test(t, func(t *testing.T) {
		server, client := attachSocketPair(t)
		me := &boxlite.ManagedExec{ID: "lost-exit", Done: make(chan struct{})}
		me.MarkConnected()
		close(me.Done)
		go runAttachLoop(t.Context(), server, pipeAttachExec{managedExecAttach{me}, false}, "box", me.ID, false)
		synctest.Wait() // The exit frame cannot finish until the client reads.
		client.Close()
	})
	if !containsAll(logs.String(), []string{`"execId":"lost-exit"`, `"reason":"exec_done"`, `"exitFrameSent":false`}) {
		t.Errorf("lost exit not recorded: %s", logs.String())
	}
}

func TestBoxliteAttachWriteFailures(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		server, client := attachSocketPair(t)
		var mu sync.Mutex
		var unsupported *json.UnsupportedTypeError
		if err := writeJSONFrame(server, &mu, make(chan int)); !errors.As(err, &unsupported) {
			t.Fatalf("marshal error: %v", err)
		}
		client.Close()
		stream := &stubStream{ch: make(chan []byte, 1)}
		stream.ch <- []byte("lost")
		close(stream.ch)
		output := &attachOutput{stream: stream, channel: chanStderr}
		var failure error
		output.pump(t.Context(), server, &mu, func(err error) { failure = err })
		if classifyAttachEnd(failure) != attachEndWriteFailed || !errors.Is(failure, io.ErrClosedPipe) || !strings.Contains(failure.Error(), "write stderr frame") || output.sent.Load() != 0 {
			t.Fatalf("stderr write: failure=%v sent=%d", failure, output.sent.Load())
		}
		failure = nil
		runKeepalive(t.Context(), server, &mu, func(err error) { failure = err })
		if classifyAttachEnd(failure) != attachEndWriteFailed || !strings.Contains(failure.Error(), "ping write") {
			t.Fatalf("keepalive failure=%v", failure)
		}
	})
}

func TestBoxliteAttachCanceledPing(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		server, client := attachSocketPair(t)
		ctx, cancel := context.WithCancel(t.Context())
		defer cancel()
		// No client reads: the first ping is blocked when teardown begins.
		time.AfterFunc(keepaliveInterval()+time.Second, func() {
			cancel()
			client.Close()
		})
		runKeepalive(ctx, server, &sync.Mutex{}, func(err error) {
			t.Errorf("teardown should suppress ping failure: %v", err)
		})
	})
}

// A transport can identify a deadline via errors.Is without implementing net.Error.
type attachDeadlineError struct{}

func (attachDeadlineError) Error() string        { return "transport deadline" }
func (attachDeadlineError) Is(target error) bool { return target == os.ErrDeadlineExceeded }

func TestBoxliteAttachTransportDeadline(t *testing.T) {
	if got := classifyAttachEnd(attachDeadlineError{}); got != attachEndPongTimeout {
		t.Errorf("deadline classified as %s", got)
	}
}
