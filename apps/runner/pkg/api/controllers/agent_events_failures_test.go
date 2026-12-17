// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package controllers

import (
	"context"
	"encoding/json"
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/gin-gonic/gin"
)

type agentOpeningWriter struct {
	*httptest.ResponseRecorder
	deadlines   atomic.Int32
	beforeWrite func() error
}

func (w *agentOpeningWriter) SetWriteDeadline(time.Time) error {
	// The handler probes deadline support before setting the first frame's deadline.
	if w.deadlines.Add(1) == 2 {
		return w.beforeWrite()
	}
	return nil
}

func TestAgentEventsStoppedBeforeFirstFrame(t *testing.T) {
	for _, tc := range []struct {
		name                        string
		cancelOnOpen, cancelOnWrite bool
	}{
		{name: "client disconnected during open", cancelOnOpen: true},
		{name: "client disconnected while setting deadline", cancelOnWrite: true},
		{name: "deadline failed after probe"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			ctx, cancel := context.WithCancel(t.Context())
			defer cancel()
			stream := &testAgentStream{failures: make(chan error, 1), closed: make(chan struct{})}
			stream.failures <- io.EOF
			open := func(context.Context, string, string, agentEventQuery) (*agentEvents, error) {
				if tc.cancelOnOpen {
					cancel()
				}
				return &agentEvents{stream: stream}, nil
			}
			out := &agentOpeningWriter{ResponseRecorder: httptest.NewRecorder()}
			out.beforeWrite = func() error {
				if tc.cancelOnWrite {
					cancel()
					return nil
				}
				return io.ErrClosedPipe
			}
			router := gin.New()
			router.GET("/events", agentEventsHandler(t.Context(), open, time.Second, time.Second))
			router.ServeHTTP(out, httptest.NewRequestWithContext(ctx, http.MethodGet, "/events", nil))
			if stream.closes.Load() != 1 || len(stream.failures) != 1 || out.Flushed {
				t.Fatalf("closes=%d unread=%d flushed=%t", stream.closes.Load(), len(stream.failures), out.Flushed)
			}
			if tc.cancelOnOpen || tc.cancelOnWrite {
				if out.Body.Len() != 0 {
					t.Fatalf("wrote to disconnected client: %q", out.Body)
				}
				return
			}
			if out.Code != http.StatusInternalServerError || !strings.HasPrefix(out.Header().Get("Content-Type"), "application/json") || out.Header().Get("Cache-Control") != "" {
				t.Fatalf("status=%d headers=%v body=%s", out.Code, out.Header(), out.Body)
			}
			checkAgentJSON(t, out.Body.String(), `{"error":{"type":"InternalError","code":"internal","message":"internal error"}}`)
		})
	}
}

func TestAgentEventsMalformedPayloadTerminatesStream(t *testing.T) {
	stream := &testAgentStream{events: make(chan *boxlite.AgentEventWithPresence, 2), closed: make(chan struct{})}
	stream.events <- &boxlite.AgentEventWithPresence{Kind: "delta", Data: json.RawMessage(`{"text":`)}
	stream.events <- &boxlite.AgentEventWithPresence{Kind: "delta", Data: json.RawMessage(`"next"`)}
	open := func(context.Context, string, string, agentEventQuery) (*agentEvents, error) {
		return &agentEvents{stream: stream}, nil
	}
	router := gin.New()
	router.GET("/events", agentEventsHandler(t.Context(), open, time.Second, time.Second))
	reader := openAgentTestReader(t, router, "/events")
	checkAgentTerminalError(t, reader, "internal")
	if stream.closes.Load() != 1 || len(stream.events) != 1 {
		t.Fatalf("closes=%d unread events=%d", stream.closes.Load(), len(stream.events))
	}
}
