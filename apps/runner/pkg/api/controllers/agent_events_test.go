// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package controllers

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"io"
	"log/slog"
	"net"
	"net/http"
	"net/http/httptest"
	"reflect"
	"runtime"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
	commonerrors "github.com/boxlite-ai/common-go/pkg/errors"
	"github.com/boxlite-ai/runner/pkg/api/middlewares"
	"github.com/boxlite-ai/runner/pkg/common"
	"github.com/gin-gonic/gin"
	sloggin "github.com/samber/slog-gin"
	"go.opentelemetry.io/contrib/instrumentation/github.com/gin-gonic/gin/otelgin"
)

type testAgentStream struct {
	events   chan *boxlite.AgentEventWithPresence
	failures chan error
	closed   chan struct{}
	closes   atomic.Int32
}

func (s *testAgentStream) Next(ctx context.Context) (*boxlite.AgentEventWithPresence, error) {
	select {
	case event := <-s.events:
		return event, nil
	case err := <-s.failures:
		return nil, err
	case <-ctx.Done():
		return nil, ctx.Err()
	}
}

func (s *testAgentStream) Close() error {
	if s.closes.Add(1) == 1 {
		close(s.closed)
	}
	return nil
}

func agentEventServer(t *testing.T, shutdown context.Context, stream *testAgentStream) (*httptest.Server, <-chan agentEventQuery) {
	t.Helper()
	options := make(chan agentEventQuery, 1)
	open := func(_ context.Context, boxID, agentID string, query agentEventQuery) (*agentEvents, error) {
		if boxID != "box" || agentID != "agent" || query.turnID != nil {
			return nil, errors.New("unexpected resource")
		}
		options <- query
		return &agentEvents{stream: stream}, nil
	}
	router := gin.New()
	router.Use(PreserveAgentResponseWriter, sloggin.New(slog.New(slog.DiscardHandler)))
	router.GET("/v1/boxes/:boxId/agents/:agentId/events", agentEventsHandler(shutdown, open, agentHeartbeatInterval, agentWriteTimeout))
	server := httptest.NewServer(router)
	t.Cleanup(server.Close)
	return server, options
}

type agentFlushFailure struct {
	*httptest.ResponseRecorder
	flushes int
}

func (w *agentFlushFailure) SetWriteDeadline(time.Time) error { return nil }
func (w *agentFlushFailure) Flush()                           { _ = w.FlushError() }
func (w *agentFlushFailure) FlushError() error {
	w.flushes++
	return io.ErrClosedPipe
}

func TestAgentEventsOpeningFlushFailureClosesWithoutReading(t *testing.T) {
	stream := &testAgentStream{failures: make(chan error, 1), closed: make(chan struct{})}
	stream.failures <- io.EOF
	open := func(context.Context, string, string, agentEventQuery) (*agentEvents, error) {
		return &agentEvents{stream: stream}, nil
	}
	router := gin.New()
	var logs bytes.Buffer
	router.Use(PreserveAgentResponseWriter, sloggin.New(slog.New(slog.NewJSONHandler(&logs, nil))))
	const path = "/v1/boxes/box/agents/session/events"
	router.GET("/v1/boxes/:boxId/agents/:agentId/events", agentEventsHandler(context.Background(), open, time.Second, time.Second))
	writer := &agentFlushFailure{ResponseRecorder: httptest.NewRecorder()}
	router.ServeHTTP(writer, httptest.NewRequest(http.MethodGet, path, nil))
	if writer.flushes != 1 || stream.closes.Load() != 1 {
		t.Fatalf("flushes=%d closes=%d", writer.flushes, stream.closes.Load())
	}
	if len(stream.failures) == 0 {
		t.Fatal("runner read the subscription after the opening comment failed to flush")
	}
	const opening = ": connected\n\n"
	if writer.Body.String() != opening {
		t.Fatalf("body=%q want=%q", writer.Body, opening)
	}
	var entry struct{ Response struct{ Length int } }
	if err := json.NewDecoder(&logs).Decode(&entry); err != nil || entry.Response.Length != len(opening) {
		t.Fatalf("logged response length=%d want=%d decode=%v", entry.Response.Length, len(opening), err)
	}
}

func TestAgentEventsRejectsUnfinishedRequestBody(t *testing.T) {
	open := func(context.Context, string, string, agentEventQuery) (*agentEvents, error) {
		stream := &testAgentStream{closed: make(chan struct{})}
		return &agentEvents{stream: stream}, nil
	}
	router := gin.New()
	router.GET("/events", agentEventsHandler(context.Background(), open, time.Second, time.Second))
	checkAgentHTTPRejectionCloses(t, router, "GET /events HTTP/1.1\r\nHost: localhost\r\nContent-Length: 3\r\n\r\n",
		http.StatusBadRequest, "invalid_argument", "event subscriptions accept no request body")
}

func checkAgentHTTPRejectionCloses(t *testing.T, router http.Handler, request string, status int, code, message string) {
	t.Helper()
	server := httptest.NewServer(router)
	t.Cleanup(server.Close)
	conn, err := net.DialTimeout("tcp", server.Listener.Addr().String(), time.Second)
	if err != nil {
		t.Fatal(err)
	}
	defer conn.Close()
	if err := conn.SetDeadline(time.Now().Add(2 * time.Second)); err != nil {
		t.Fatal(err)
	}
	if _, err := io.WriteString(conn, request); err != nil {
		t.Fatal(err)
	}
	reader := bufio.NewReader(conn)
	response, err := http.ReadResponse(reader, nil)
	if err != nil {
		t.Fatal(err)
	}
	defer response.Body.Close()
	if response.StatusCode != status || !response.Close {
		t.Fatalf("status=%d closes=%t", response.StatusCode, response.Close)
	}
	var payload agentErrorResponse
	if err := json.NewDecoder(response.Body).Decode(&payload); err != nil || payload.Error.Code != code || payload.Error.Message != message {
		t.Fatalf("body=%+v err=%v", payload, err)
	}
	if _, err := reader.Peek(1); err != io.EOF {
		t.Fatalf("connection must close promptly, got %v", err)
	}
}

func TestAgentEventsLargeFrameThroughRESTSDK(t *testing.T) {
	const boxPath = "/v1/boxes/box1"
	const agentPath = boxPath + "/agents/session"
	value := strings.Repeat("<>&", 68*1024)
	event := &boxlite.AgentEventWithPresence{
		AgentID: "session", Kind: "message", Data: json.RawMessage(`{"text":"` + value + `"}`),
	}
	stream := &testAgentStream{events: make(chan *boxlite.AgentEventWithPresence, 1), closed: make(chan struct{})}
	stream.events <- event
	router := gin.New()
	router.GET(boxPath, func(c *gin.Context) { c.Data(http.StatusOK, "application/json", []byte(sdkBoxRecord)) })
	router.GET(agentPath, func(c *gin.Context) { c.Data(http.StatusOK, "application/json", []byte(sdkAgentRecord)) })
	router.GET(agentPath+"/events", agentEventsHandler(context.Background(), func(context.Context, string, string, agentEventQuery) (*agentEvents, error) {
		return &agentEvents{stream: stream}, nil
	}, time.Second, time.Second))
	server := httptest.NewServer(router)
	t.Cleanup(server.Close)
	ctx, cancel := context.WithTimeout(t.Context(), 5*time.Second)
	defer cancel()
	client, err := boxlite.NewRest(boxlite.BoxliteRestOptions{URL: server.URL})
	if err != nil {
		t.Fatal(err)
	}
	defer client.Close()
	box, err := client.Get(ctx, "box1")
	if err != nil {
		t.Fatal(err)
	}
	defer box.Close()
	agent, err := box.Agents().Get(ctx, "session")
	if err != nil {
		t.Fatal(err)
	}
	observer, err := agent.EventsWithPresence(ctx, boxlite.AgentEventsOptionsWithPresence{})
	if err != nil {
		t.Fatal(err)
	}
	defer observer.Close()
	got, err := observer.Next(ctx)
	if err != nil {
		t.Fatal(err)
	}
	var data struct{ Text string }
	if err := json.Unmarshal(got.Data, &data); err != nil || data.Text != value {
		t.Fatalf("decoded %d text bytes, want %d, error=%v", len(data.Text), len(value), err)
	}
}

func TestAgentEventsReadyAndShutdown(t *testing.T) {
	shutdown, cancel := context.WithCancel(context.Background())
	defer cancel()
	stream := &testAgentStream{events: make(chan *boxlite.AgentEventWithPresence, 1), closed: make(chan struct{})}
	server, options := agentEventServer(t, shutdown, stream)
	request, err := http.NewRequest(http.MethodGet, server.URL+"/v1/boxes/box/agents/agent/events?after=query", nil)
	if err != nil {
		t.Fatal(err)
	}
	request.Header.Set("Last-Event-ID", "header")
	response, err := server.Client().Do(request)
	if err != nil {
		t.Fatal(err)
	}
	defer response.Body.Close()
	if response.StatusCode != http.StatusOK || response.Header.Get("Content-Type") != "text/event-stream" {
		t.Fatalf("status=%d content-type=%q", response.StatusCode, response.Header.Get("Content-Type"))
	}
	if got := <-options; got.after == nil || *got.after != "header" {
		t.Fatal("Last-Event-ID did not override the query cursor")
	}
	reader := bufio.NewReader(response.Body)
	line, err := reader.ReadString('\n')
	if err != nil || line != ": connected\n" {
		t.Fatalf("opening=%q err=%v", line, err)
	}
	if line, err = reader.ReadString('\n'); err != nil || line != "\n" {
		t.Fatalf("opening separator=%q err=%v", line, err)
	}
	stream.events <- &boxlite.AgentEventWithPresence{AgentID: "agent", TurnID: agentTestString("turn"), Kind: "message", Data: json.RawMessage(`{"text":"hello"}`)}
	if line, err = reader.ReadString('\n'); err != nil || line != "event: agent\n" {
		t.Fatalf("event=%q err=%v", line, err)
	}
	line, err = reader.ReadString('\n')
	if err != nil || !strings.Contains(line, `"agent_id":"agent"`) || !strings.Contains(line, `"turn_id":"turn"`) {
		t.Fatalf("event data=%q err=%v", line, err)
	}
	cancel()
	select {
	case <-stream.closed:
	case <-time.After(3 * time.Second):
		t.Fatal("stream not closed after shutdown")
	}
	if stream.closes.Load() != 1 {
		t.Fatalf("close count=%d", stream.closes.Load())
	}
	remaining, err := io.ReadAll(reader)
	if err != nil || !strings.Contains(string(remaining), "event: error\n") {
		t.Fatalf("shutdown event=%q err=%v", remaining, err)
	}
}

func TestAgentEventsRejectsUnsupportedWriteDeadlines(t *testing.T) {
	stream := &testAgentStream{events: make(chan *boxlite.AgentEventWithPresence), closed: make(chan struct{})}
	open := func(context.Context, string, string, agentEventQuery) (*agentEvents, error) {
		return &agentEvents{stream: stream}, nil
	}
	router := gin.New()
	router.GET("/events", agentEventsHandler(context.Background(), open, agentHeartbeatInterval, agentWriteTimeout))
	recorder := httptest.NewRecorder()
	router.ServeHTTP(recorder, httptest.NewRequest(http.MethodGet, "/events", nil))
	if recorder.Code != http.StatusInternalServerError || !strings.Contains(recorder.Body.String(), `"code":"internal"`) {
		t.Fatalf("response=%d %s", recorder.Code, recorder.Body.String())
	}
	if stream.closes.Load() != 1 {
		t.Fatalf("close count=%d", stream.closes.Load())
	}
}

func TestAgentEventsOpenFailureReturnsJSON(t *testing.T) {
	open := func(context.Context, string, string, agentEventQuery) (*agentEvents, error) {
		return nil, &boxlite.Error{Code: boxlite.ErrUnsupported, Message: "cursor unsupported"}
	}
	router := gin.New()
	router.GET("/events", agentEventsHandler(context.Background(), open, agentHeartbeatInterval, agentWriteTimeout))
	recorder := httptest.NewRecorder()
	router.ServeHTTP(recorder, httptest.NewRequest(http.MethodGet, "/events", nil))
	if recorder.Code != http.StatusBadRequest || !strings.Contains(recorder.Body.String(), `"code":"unsupported"`) {
		t.Fatalf("response=%d %s", recorder.Code, recorder.Body.String())
	}
	if strings.HasPrefix(recorder.Header().Get("Content-Type"), "text/event-stream") {
		t.Fatal("opening failure committed an event stream")
	}
}

func TestAgentEventsReportsUpstreamCancellation(t *testing.T) {
	stream := &testAgentStream{events: make(chan *boxlite.AgentEventWithPresence), failures: make(chan error, 1), closed: make(chan struct{})}
	server, _ := agentEventServer(t, context.Background(), stream)
	response, err := server.Client().Get(server.URL + "/v1/boxes/box/agents/agent/events")
	if err != nil {
		t.Fatal(err)
	}
	defer response.Body.Close()
	stream.failures <- context.Canceled
	data, err := io.ReadAll(response.Body)
	if err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(string(data), "event: error\n") || !strings.Contains(string(data), `"code":"upstream_unavailable"`) {
		t.Fatalf("stream=%q", data)
	}
	if stream.closes.Load() != 1 {
		t.Fatalf("close count=%d", stream.closes.Load())
	}
}

func TestAgentEventsReportsUpstreamDeadline(t *testing.T) {
	stream := &testAgentStream{events: make(chan *boxlite.AgentEventWithPresence), failures: make(chan error, 1), closed: make(chan struct{})}
	server, _ := agentEventServer(t, context.Background(), stream)
	client := server.Client()
	client.Timeout = 3 * time.Second
	response, err := client.Get(server.URL + "/v1/boxes/box/agents/agent/events")
	if err != nil {
		t.Fatal(err)
	}
	defer response.Body.Close()
	stream.failures <- context.DeadlineExceeded
	data, err := io.ReadAll(response.Body)
	if err != nil || !strings.Contains(string(data), "event: error\n") || !strings.Contains(string(data), `"code":"upstream_unavailable"`) {
		t.Fatalf("stream=%q error=%v", data, err)
	}
}

func TestAgentEventsHeartbeatDuringQuietRead(t *testing.T) {
	stream := &testAgentStream{events: make(chan *boxlite.AgentEventWithPresence), closed: make(chan struct{})}
	open := func(context.Context, string, string, agentEventQuery) (*agentEvents, error) {
		return &agentEvents{stream: stream}, nil
	}
	router := gin.New()
	router.GET("/events", agentEventsHandler(context.Background(), open, 20*time.Millisecond, time.Second))
	server := httptest.NewServer(router)
	t.Cleanup(server.Close)
	client := server.Client()
	client.Timeout = 3 * time.Second
	response, err := client.Get(server.URL + "/events")
	if err != nil {
		t.Fatal(err)
	}
	defer response.Body.Close()
	reader := bufio.NewReader(response.Body)
	for _, want := range []string{": connected\n", "\n", ": heartbeat\n"} {
		got, err := reader.ReadString('\n')
		if err != nil || got != want {
			t.Fatalf("got=%q want=%q err=%v", got, want, err)
		}
	}
	response.Body.Close()
	select {
	case <-stream.closed:
	case <-time.After(3 * time.Second):
		t.Fatal("stream not closed after disconnect")
	}
}

type floodingAgentStream struct {
	event  *boxlite.AgentEventWithPresence
	closed chan struct{}
	closes atomic.Int32
}

func (s *floodingAgentStream) Next(context.Context) (*boxlite.AgentEventWithPresence, error) {
	return s.event, nil
}
func (s *floodingAgentStream) Close() error {
	if s.closes.Add(1) == 1 {
		close(s.closed)
	}
	return nil
}

type agentWriteNotice struct {
	http.ResponseWriter
	onEvent func()
}

func (w *agentWriteNotice) Unwrap() http.ResponseWriter { return w.ResponseWriter }
func (w *agentWriteNotice) Write(data []byte) (int, error) {
	if len(data) >= 1024*1024 {
		w.onEvent()
	}
	return w.ResponseWriter.Write(data)
}

// Gin flushes its wrapped writer via http.Flusher.
func (w *agentWriteNotice) Flush() { w.ResponseWriter.(http.Flusher).Flush() }

func TestAgentEventsStalledClientHasBoundedWrite(t *testing.T) {
	t.Run("write deadline", func(t *testing.T) { checkStalledAgentWriter(t, false) })
	t.Run("runner shutdown", func(t *testing.T) { checkStalledAgentWriter(t, true) })
}

func checkStalledAgentWriter(t *testing.T, shutdown bool) {
	t.Helper()
	payload, err := json.Marshal(strings.Repeat("x", 1024*1024))
	if err != nil {
		t.Fatal(err)
	}
	stream := &floodingAgentStream{event: &boxlite.AgentEventWithPresence{AgentID: "agent", Kind: "delta", Data: payload}, closed: make(chan struct{})}
	open := func(context.Context, string, string, agentEventQuery) (*agentEvents, error) {
		return &agentEvents{stream: stream}, nil
	}
	router := gin.New()
	router.Use(commonerrors.Recovery(), otelgin.Middleware("boxlite-runner"))
	router.Use(commonerrors.NewErrorMiddleware(common.HandlePossibleDockerError))
	router.Use(middlewares.RecoverableErrorsMiddleware(), AgentAuthentication("token"))
	lifetime, stop := context.WithCancel(context.Background())
	defer stop()
	writeBudget := 100 * time.Millisecond
	if shutdown {
		writeBudget = 20 * time.Second
	}
	router.GET("/events", agentEventsHandler(lifetime, open, time.Second, writeBudget))
	writing := make(chan struct{})
	notify := sync.OnceFunc(func() { close(writing) })
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		router.ServeHTTP(&agentWriteNotice{ResponseWriter: w, onEvent: notify}, r)
	}))
	t.Cleanup(server.Close)
	conn, err := net.Dial("tcp", server.Listener.Addr().String())
	if err != nil {
		t.Fatal(err)
	}
	defer conn.Close()
	if tcp, ok := conn.(*net.TCPConn); ok {
		_ = tcp.SetReadBuffer(1024)
	}
	_, err = io.WriteString(conn, "GET /events HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer token\r\n\r\n")
	if err != nil {
		t.Fatal(err)
	}
	if shutdown {
		select {
		case <-writing:
			stop()
		case <-time.After(5 * time.Second):
			t.Fatal("client did not reach a large event write")
		}
	}
	select {
	case <-stream.closed:
	case <-time.After(5 * time.Second):
		t.Fatal("stalled client did not release subscription")
	}
	if stream.closes.Load() != 1 {
		t.Fatalf("close count=%d", stream.closes.Load())
	}
}

func TestAgentEventFrameRejectsInvalidCursor(t *testing.T) {
	if _, err := agentEventFrame(&boxlite.AgentEventWithPresence{Cursor: agentTestString("bad\nid")}); err == nil {
		t.Fatal("cursor can inject SSE fields")
	}
	frame, err := agentEventFrame(&boxlite.AgentEventWithPresence{AgentID: "a", Cursor: agentTestString("cursor"), Kind: "done", Data: json.RawMessage(`null`)})
	if err != nil || !bytes.HasPrefix(frame, []byte("id: cursor\nevent: agent\n")) {
		t.Fatalf("frame=%q err=%v", frame, err)
	}
}

var _ io.Closer = (*testAgentStream)(nil)

// The upstream event is published by the send request after the runner's
// opening comment. The upstream connection must close before the next lookup.
func TestAgentEventsDisconnectThroughSDK(t *testing.T) {
	const box = "/v1/boxes/box1"
	const agent = box + "/agents/session"
	const turn = agent + "/turns/t1"
	const running = `{"id":"t1","agent_id":"session","status":"running","cursor":null,"result":null,"requests":[],"steering":[]}`
	const event = `{"cursor":"c1","agent_id":"session","turn_id":"t1","kind":"message","data":{"text":"first"}}`
	submitted := make(chan struct{})
	disconnected := make(chan struct{})
	var lock sync.Mutex
	var calls []string
	router := newAgentSDKRouter(t, func(w http.ResponseWriter, r *http.Request) {
		lock.Lock()
		calls = append(calls, r.Method+" "+r.URL.Path)
		lock.Unlock()
		w.Header().Set("Content-Type", "application/json")
		switch r.Method + " " + r.URL.Path {
		case "GET " + box:
			io.WriteString(w, sdkBoxRecord)
		case "GET " + agent:
			io.WriteString(w, sdkAgentRecord)
		case "GET " + agent + "/events":
			if r.Header.Get("Accept") != "text/event-stream" || r.URL.Query().Get("after") != "header mark" || r.URL.Query().Has("turn_id") {
				t.Errorf("upstream subscription %s %v", r.URL, r.Header)
			}
			w.Header().Set("Content-Type", "text/event-stream")
			w.WriteHeader(http.StatusOK)
			controller := http.NewResponseController(w)
			if err := controller.Flush(); err != nil {
				t.Error(err)
				return
			}
			defer close(disconnected)
			select {
			case <-submitted:
			case <-r.Context().Done():
				return
			}
			io.WriteString(w, "event: agent\ndata: "+event+"\n\n")
			if err := controller.Flush(); err != nil {
				t.Error(err)
				return
			}
			<-r.Context().Done()
		case "POST " + agent + "/turns":
			close(submitted)
			w.WriteHeader(http.StatusCreated)
			io.WriteString(w, running)
		case "GET " + turn:
			io.WriteString(w, running)
		default:
			t.Errorf("unexpected upstream call %s %s", r.Method, r.URL)
			http.NotFound(w, r)
		}
	})
	server := httptest.NewServer(router)
	t.Cleanup(server.Close)
	client := server.Client()
	client.Timeout = 10 * time.Second
	req, err := http.NewRequest(http.MethodGet, server.URL+agent+"/events?after=query", nil)
	if err != nil {
		t.Fatal(err)
	}
	req.Header.Set("Authorization", "Bearer secret")
	req.Header.Set("Last-Event-ID", "header mark")
	response, err := client.Do(req)
	if err != nil {
		t.Fatal(err)
	}
	defer response.Body.Close()
	if response.StatusCode != http.StatusOK || response.Header.Get("Content-Type") != "text/event-stream" {
		t.Fatalf("open: %s %v", response.Status, response.Header)
	}
	reader := bufio.NewReader(response.Body)
	if got := readAgentTestFrame(t, reader); got != ": connected\n\n" {
		t.Fatalf("opening frame %q", got)
	}
	send := httptest.NewRequest(http.MethodPost, agent+"/turns", strings.NewReader(`{"text":"begin"}`))
	send.Header.Set("Authorization", "Bearer secret")
	out := httptest.NewRecorder()
	router.ServeHTTP(out, send)
	if out.Code != http.StatusCreated || out.Header().Get("Location") != turn {
		t.Fatalf("send: %d %s %s", out.Code, out.Header().Get("Location"), out.Body)
	}
	frame := readAgentTestFrame(t, reader)
	data, ok := strings.CutPrefix(frame, "id: c1\nevent: agent\ndata: ")
	if !ok {
		t.Fatalf("first turn event %q", frame)
	}
	checkAgentJSON(t, data, event)
	response.Body.Close()
	select {
	case <-disconnected:
	case <-time.After(3 * time.Second):
		t.Fatal("upstream subscription remained open after client disconnect")
	}
	runtime.GC()
	get := httptest.NewRequest(http.MethodGet, turn, nil)
	get.Header.Set("Authorization", "Bearer secret")
	out = httptest.NewRecorder()
	router.ServeHTTP(out, get)
	if out.Code != http.StatusOK {
		t.Fatalf("get after disconnect: %d %s", out.Code, out.Body)
	}
	checkAgentJSON(t, out.Body.String(), running)
	want := []string{"GET " + box, "GET " + agent, "GET " + agent + "/events",
		"GET " + box, "GET " + agent, "POST " + agent + "/turns",
		"GET " + box, "GET " + agent, "GET " + turn}
	lock.Lock()
	defer lock.Unlock()
	if !reflect.DeepEqual(calls, want) {
		t.Errorf("SDK calls %v, want %v", calls, want)
	}
}

func readAgentTestFrame(t *testing.T, r *bufio.Reader) string {
	t.Helper()
	var frame strings.Builder
	for {
		line, err := r.ReadString('\n')
		if err != nil {
			t.Fatal(err)
		}
		frame.WriteString(line)
		if line == "\n" {
			return frame.String()
		}
	}
}

func TestAgentEventsValidateSubscriptionBeforeLookup(t *testing.T) {
	for _, tc := range []struct{ name, query, header, field string }{
		{"two cursors", "after=a&after=b", "", "after"},
		{"malformed turn selector", "turn_id=%ZZ", "", "query"},
		{"malformed second cursor", "after=first&after=%ZZ", "", "query"},
		{"two turns", "turn_id=t1&turn_id=t2", "", "turn_id"},
		{"two cursors with header", "after=a&after=b", "c7", "after"},
		{"invalid cursor header", "after=valid", "\xff", "Last-Event-ID"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			var lookups atomic.Int32
			router := newAgentSDKRouter(t, func(w http.ResponseWriter, r *http.Request) {
				lookups.Add(1)
				w.Header().Set("Content-Type", "application/json")
				w.WriteHeader(http.StatusNotFound)
				io.WriteString(w, `{"error":{"type":"NotFoundError","code":"not_found","message":"no box"}}`)
			})
			req := httptest.NewRequest(http.MethodGet, "/v1/boxes/box1/agents/session/events?"+tc.query, nil)
			req.Header.Set("Authorization", "Bearer secret")
			if tc.header != "" {
				req.Header.Set("Last-Event-ID", tc.header)
			}
			out := httptest.NewRecorder()
			router.ServeHTTP(out, req)
			var body agentErrorResponse
			err := json.Unmarshal(out.Body.Bytes(), &body)
			if err != nil || out.Code != http.StatusBadRequest || body.Error.Code != "invalid_argument" || !strings.Contains(body.Error.Message, tc.field) || lookups.Load() != 0 {
				t.Fatalf("status=%d body=%q upstream lookups=%d", out.Code, out.Body, lookups.Load())
			}
		})
	}
}

func TestAgentEventQueryPreservesCursorAndScope(t *testing.T) {
	empty, cursor, turn := "", "c7", "turn/1"
	for _, tc := range []struct {
		name, query string
		header      *string
		want        agentEventQuery
	}{
		{"live", "", nil, agentEventQuery{}},
		{"empty cursor", "after=", nil, agentEventQuery{after: &empty}},
		{"empty header overrides query", "after=c7", &empty, agentEventQuery{after: &empty}},
		{"empty turn", "turn_id=&after=c7", nil, agentEventQuery{turnID: &empty, after: &cursor}},
		{"encoded turn and header", "turn_id=turn%2F1&after=query", &cursor, agentEventQuery{turnID: &turn, after: &cursor}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			req := httptest.NewRequest(http.MethodGet, "/events?"+tc.query, nil)
			if tc.header != nil {
				req.Header.Set("Last-Event-ID", *tc.header)
			}
			got, err := readAgentEventQuery(req)
			if err != nil || !reflect.DeepEqual(got, tc.want) {
				t.Fatalf("turn_id or after differs for %q: got %+v want %+v err=%v", tc.query, got, tc.want, err)
			}
		})
	}
}

func TestAgentTurnStreamErrorsThroughSDK(t *testing.T) {
	const box = "/v1/boxes/box1"
	const agent = box + "/agents/session"
	const turn = agent + "/turns/t%2B%2F1"
	const snapshot = `{"id":"t+/1","agent_id":"session","status":"running","cursor":null,"result":null,"requests":[],"steering":[]}`
	const foreign = `{"cursor":null,"agent_id":"session","turn_id":"other","kind":"message","data":{"text":"foreign turn"}}`
	const unavailable = `{"error":{"code":"unsupported","type":"UnsupportedError","message":"replay unavailable"}}`
	for _, tc := range []struct {
		name, queryAfter, wantAfter, contentType, upstreamBody string
		emptyHeader                                            bool
		upstreamStatus                                         int
	}{
		{"unsupported replay", "resume", "resume", "application/json", unavailable, false, 400},
		{"explicit empty replay cursor", "", "", "application/json", unavailable, false, 400},
		{"empty header overrides query", "resume", "", "application/json", unavailable, true, 400},
		{"wrong parent after open", "resume", "resume", "text/event-stream", "event: agent\ndata: " + foreign + "\n\n", false, 200},
	} {
		t.Run(tc.name, func(t *testing.T) {
			router := newAgentSDKRouter(t, func(w http.ResponseWriter, r *http.Request) {
				w.Header().Set("Content-Type", "application/json")
				switch r.URL.EscapedPath() {
				case box:
					io.WriteString(w, sdkBoxRecord)
				case agent:
					io.WriteString(w, sdkAgentRecord)
				case turn:
					io.WriteString(w, snapshot)
				case agent + "/events":
					if q := r.URL.Query(); q.Get("turn_id") != "t+/1" || !q.Has("after") || q.Get("after") != tc.wantAfter {
						t.Errorf("upstream query %v, want explicit after=%q", q, tc.wantAfter)
					}
					w.Header().Set("Content-Type", tc.contentType)
					w.WriteHeader(tc.upstreamStatus)
					io.WriteString(w, tc.upstreamBody)
				default:
					t.Errorf("unexpected path %s", r.URL)
					http.NotFound(w, r)
				}
			})
			server := httptest.NewServer(router)
			t.Cleanup(server.Close)
			client := server.Client()
			client.Timeout = 10 * time.Second
			req, err := http.NewRequest(http.MethodGet, server.URL+agent+"/events?turn_id=t%2B%2F1&after="+tc.queryAfter, nil)
			if err != nil {
				t.Fatal(err)
			}
			if tc.emptyHeader {
				req.Header.Set("Last-Event-ID", "")
			}
			req.Header.Set("Authorization", "Bearer secret")
			req.Header.Set("X-Request-Id", "trace")
			response, err := client.Do(req)
			if err != nil {
				t.Fatal(err)
			}
			defer response.Body.Close()
			body, err := io.ReadAll(response.Body)
			if err != nil || response.StatusCode != tc.upstreamStatus {
				t.Fatalf("status %d body %q error %v", response.StatusCode, body, err)
			}
			contentType := response.Header.Get("Content-Type")
			if tc.upstreamStatus == 400 {
				if !strings.HasPrefix(contentType, "application/json") {
					t.Fatalf("replay error content type %q", contentType)
				}
				checkAgentJSON(t, string(body), `{"error":{"code":"unsupported","type":"UnsupportedError","message":"unsupported: replay unavailable","request_id":"trace"}}`)
				return
			}
			data, ok := strings.CutPrefix(string(body), ": connected\n\nevent: error\ndata: ")
			if !ok || contentType != "text/event-stream" || strings.Contains(data, "foreign turn") {
				t.Fatalf("stream %q %q", contentType, body)
			}
			var envelope agentErrorResponse
			if err := json.Unmarshal([]byte(data), &envelope); err != nil || envelope.Error.Code != "internal" || envelope.Error.RequestID == nil || *envelope.Error.RequestID != "trace" {
				t.Fatalf("terminal error %q: %v", data, err)
			}
		})
	}
}

// A native stream may end or deliver an already buffered event as its lifetime is canceled.
type shutdownAgentStream struct {
	finishRead func() (*boxlite.AgentEventWithPresence, error)
	reading    chan struct{}
	closes     atomic.Int32
}

func (s *shutdownAgentStream) Next(ctx context.Context) (*boxlite.AgentEventWithPresence, error) {
	close(s.reading)
	<-ctx.Done()
	return s.finishRead()
}

func (s *shutdownAgentStream) Close() error {
	s.closes.Add(1)
	return nil
}

func TestAgentEventsShutdownDuringRead(t *testing.T) {
	for _, tc := range []struct {
		name string
		next func() (*boxlite.AgentEventWithPresence, error)
	}{
		{"end of stream", func() (*boxlite.AgentEventWithPresence, error) { return nil, io.EOF }},
		{"buffered event", func() (*boxlite.AgentEventWithPresence, error) {
			return &boxlite.AgentEventWithPresence{Kind: "message"}, nil
		}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			lifetime, stop := context.WithCancel(t.Context())
			defer stop()
			stream := &shutdownAgentStream{finishRead: tc.next, reading: make(chan struct{})}
			open := func(context.Context, string, string, agentEventQuery) (*agentEvents, error) {
				return &agentEvents{stream: stream}, nil
			}
			router := gin.New()
			router.GET("/events", agentEventsHandler(lifetime, open, agentHeartbeatInterval, agentWriteTimeout))
			server := httptest.NewServer(router)
			defer server.Close()
			client := server.Client()
			client.Timeout = 5 * time.Second
			res, err := client.Get(server.URL + "/events")
			if err != nil {
				t.Fatal(err)
			}
			defer res.Body.Close()
			select {
			case <-stream.reading:
			case <-time.After(3 * time.Second):
				t.Fatal("runner did not enter the subscription read")
			}
			stop()
			body, err := io.ReadAll(res.Body)
			if err != nil || !strings.HasPrefix(string(body), ": connected\n\n") || strings.Count(string(body), "event: error\n") != 1 || !strings.Contains(string(body), `"code":"upstream_unavailable"`) || stream.closes.Load() != 1 {
				t.Fatalf("shutdown frames %q, closes=%d, err=%v", body, stream.closes.Load(), err)
			}
		})
	}
}

func TestAgentEventsCanceledDuringOpen(t *testing.T) {
	for _, source := range []string{"client", "runner shutdown", "SDK"} {
		t.Run(source, func(t *testing.T) {
			request, disconnect := context.WithCancel(t.Context())
			defer disconnect()
			shutdown, stop := context.WithCancel(t.Context())
			defer stop()
			record := httptest.NewRecorder()
			g, _ := gin.CreateTestContext(record)
			g.Request = httptest.NewRequestWithContext(request, http.MethodGet, "/events", nil)
			g.Request.Header.Set("X-Request-Id", "opening")
			open := func(ctx context.Context, _, _ string, _ agentEventQuery) (*agentEvents, error) {
				if g.Writer.Written() || record.Flushed {
					t.Fatal("runner committed a response before the SDK subscription opened")
				}
				switch source {
				case "client":
					disconnect()
				case "runner shutdown":
					stop()
				case "SDK":
					return nil, context.Canceled
				}
				select {
				case <-ctx.Done():
					return nil, ctx.Err()
				case <-time.After(3 * time.Second):
					t.Fatal("subscription open did not observe cancellation")
					return nil, nil
				}
			}
			agentEventsHandler(shutdown, open, agentHeartbeatInterval, agentWriteTimeout)(g)
			if source == "client" {
				if g.Writer.Written() || record.Body.Len() != 0 {
					t.Fatalf("wrote to disconnected client: %q", record.Body)
				}
				return
			}
			if record.Code != 503 || !strings.HasPrefix(record.Header().Get("Content-Type"), "application/json") {
				t.Fatalf("response %d %q", record.Code, record.Body)
			}
			var envelope agentErrorResponse
			if err := json.Unmarshal(record.Body.Bytes(), &envelope); err != nil || envelope.Error.Code != "upstream_unavailable" || envelope.Error.RequestID == nil || *envelope.Error.RequestID != "opening" {
				t.Fatalf("opening error %q", record.Body)
			}
		})
	}
}

func TestAgentEventsCleanEOF(t *testing.T) {
	stream := &testAgentStream{failures: make(chan error, 1), closed: make(chan struct{})}
	server, _ := agentEventServer(t, t.Context(), stream)
	client := server.Client()
	client.Timeout = 3 * time.Second
	res, err := client.Get(server.URL + "/v1/boxes/box/agents/agent/events")
	if err != nil {
		t.Fatal(err)
	}
	defer res.Body.Close()
	stream.failures <- io.EOF
	body, err := io.ReadAll(res.Body)
	if err != nil || res.StatusCode != 200 || string(body) != ": connected\n\n" || stream.closes.Load() != 1 {
		t.Fatalf("status=%d stream=%q closes=%d error=%v", res.StatusCode, body, stream.closes.Load(), err)
	}
}

func TestAgentEventsCursorResetThroughSDK(t *testing.T) {
	const box = "/v1/boxes/box1"
	const agent = box + "/agents/session"
	const first = `{"agent_id":"session","cursor":"c7","turn_id":"turn","kind":"message","data":1}`
	const keep = `{"agent_id":"session","cursor":null,"turn_id":"","kind":"message","data":2}`
	const reset = `{"agent_id":"session","cursor":"","turn_id":null,"kind":"message","data":3}`
	router := newAgentSDKRouter(t, func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		switch r.URL.Path {
		case box:
			io.WriteString(w, sdkBoxRecord)
		case agent:
			io.WriteString(w, sdkAgentRecord)
		case agent + "/events":
			if r.URL.Query().Has("after") {
				t.Error("live subscription sent a replay cursor")
			}
			w.Header().Set("Content-Type", "text/event-stream")
			for _, data := range []string{first, keep, reset} {
				io.WriteString(w, "event: agent\ndata: "+data+"\n\n")
			}
			if err := http.NewResponseController(w).Flush(); err != nil {
				t.Error(err)
				return
			}
			<-r.Context().Done()
		default:
			http.NotFound(w, r)
		}
	})

	reader := openAgentTestReader(t, router, agent+"/events")
	for _, want := range []struct{ id, data string }{{"id: c7", first}, {"", keep}, {"id:", reset}} {
		frame := readAgentTestFrame(t, reader)
		var id string
		if strings.HasPrefix(frame, "id:") {
			id, frame, _ = strings.Cut(frame, "\n")
			if id == "id: " {
				id = "id:"
			}
		}
		data, ok := strings.CutPrefix(frame, "event: agent\ndata: ")
		if !ok || id != want.id {
			t.Errorf("SSE id %q, want %q, frame %q", id, want.id, frame)
		}
		checkAgentJSON(t, data, want.data)
	}
}

func agentTestString(value string) *string { return &value }
