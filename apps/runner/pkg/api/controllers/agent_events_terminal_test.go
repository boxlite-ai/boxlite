// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package controllers

import (
	"bufio"
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
)

type pausedAgentReader struct {
	boxlite.AgentEventStreamWithPresence
	resume <-chan struct{}
}

func (s pausedAgentReader) Next(ctx context.Context) (*boxlite.AgentEventWithPresence, error) {
	select {
	case <-s.resume:
		return s.AgentEventStreamWithPresence.Next(ctx)
	case <-ctx.Done():
		return nil, ctx.Err()
	}
}

func TestAgentEventsBufferOverflowThroughSDK(t *testing.T) {
	const box = "/v1/boxes/box1"
	const agent = box + "/agents/session"
	const capacity = 64 // Published Go SDK event count limit.
	publish := make(chan struct{})
	upstreamClosed := make(chan struct{})

	router, group, lookup, _ := agentSDKTestGroup(t, func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		switch r.URL.Path {
		case box:
			io.WriteString(w, sdkBoxRecord)
		case agent:
			io.WriteString(w, sdkAgentRecord)
		case agent + "/events":
			defer close(upstreamClosed)
			w.Header().Set("Content-Type", "text/event-stream")
			writer := http.NewResponseController(w)
			if err := writer.Flush(); err != nil {
				t.Error(err)
				return
			}
			select {
			case <-publish:
			case <-r.Context().Done():
				return
			}
			for seq := range capacity + 1 {
				fmt.Fprintf(w, "event: agent\ndata: "+`{"cursor":null,"agent_id":"session","turn_id":null,"kind":"delta","data":%d}`+"\n\n", seq)
			}
			if err := writer.Flush(); err != nil {
				t.Error(err)
				return
			}
			<-r.Context().Done()
		default:
			t.Errorf("unexpected upstream path %s", r.URL)
			http.NotFound(w, r)
		}
	})

	open := func(ctx context.Context, boxID, agentID string, query agentEventQuery) (*agentEvents, error) {
		observer, err := lookup.openEvents(ctx, boxID, agentID, query)
		if err == nil {
			// Let the native callbacks fill the Go buffer. Resume reads when the
			// SDK itself releases the upstream subscription on overflow.
			observer.stream = pausedAgentReader{observer.stream, upstreamClosed}
		}
		return observer, err
	}
	group.GET("/:boxId/agents/:agentId/events", agentEventsHandler(t.Context(), open, agentHeartbeatInterval, agentWriteTimeout))
	reader := openAgentTestReader(t, router, agent+"/events")
	close(publish)
	for want := range capacity {
		frame := readAgentTestFrame(t, reader)
		payload, ok := strings.CutPrefix(frame, "event: agent\ndata: ")
		if !ok {
			t.Fatalf("expected queued event %d, got %q", want, frame)
		}
		checkAgentJSON(t, payload, fmt.Sprintf(`{"cursor":null,"agent_id":"session","turn_id":null,"kind":"delta","data":%d}`, want))
	}
	checkAgentTerminalError(t, reader, "resource_exhausted")
}

func TestAgentEventsRuntimeCloseThroughSDK(t *testing.T) {
	const box = "/v1/boxes/box1"
	const agent = box + "/agents/session"
	upstreamClosed := make(chan struct{})
	router, group, lookup, rt := agentSDKTestGroup(t, func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		switch r.URL.Path {
		case box:
			io.WriteString(w, sdkBoxRecord)
		case agent:
			io.WriteString(w, sdkAgentRecord)
		case agent + "/events":
			defer close(upstreamClosed)
			w.Header().Set("Content-Type", "text/event-stream")
			if err := http.NewResponseController(w).Flush(); err != nil {
				t.Error(err)
				return
			}
			<-r.Context().Done()
		default:
			http.NotFound(w, r)
		}
	})
	registerAgentRoutes(group, t.Context(), lookup)
	reader := openAgentTestReader(t, router, agent+"/events")
	if err := rt.Close(); err != nil {
		t.Fatal(err)
	}
	checkAgentTerminalError(t, reader, "upstream_unavailable")
	select {
	case <-upstreamClosed:
	case <-time.After(5 * time.Second):
		t.Fatal("SDK retained the upstream subscription after runtime close")
	}
}

func openAgentTestReader(t *testing.T, router http.Handler, path string) *bufio.Reader {
	t.Helper()
	server := httptest.NewServer(router)
	t.Cleanup(server.Close)
	ctx, cancel := context.WithTimeout(t.Context(), 10*time.Second)
	t.Cleanup(cancel)
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, server.URL+path, nil)
	if err != nil {
		t.Fatal(err)
	}
	req.Header.Set("Authorization", "Bearer secret")
	req.Header.Set("X-Request-Id", "stream-test")
	res, err := server.Client().Do(req)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { res.Body.Close() })
	reader := bufio.NewReader(res.Body)
	if res.StatusCode != http.StatusOK || readAgentTestFrame(t, reader) != ": connected\n\n" {
		t.Fatalf("subscription did not open: %s", res.Status)
	}
	return reader
}

func checkAgentTerminalError(t *testing.T, reader *bufio.Reader, code string) {
	t.Helper()
	frame := readAgentTestFrame(t, reader)
	payload, ok := strings.CutPrefix(frame, "event: error\ndata: ")
	var envelope agentErrorResponse
	if !ok || json.Unmarshal([]byte(payload), &envelope) != nil || envelope.Error.Code != code || envelope.Error.RequestID == nil || *envelope.Error.RequestID != "stream-test" {
		t.Fatalf("terminal frame %q", frame)
	}
	if extra, err := reader.ReadByte(); err != io.EOF {
		t.Fatalf("expected stream to end, got %q, %v", extra, err)
	}
}
