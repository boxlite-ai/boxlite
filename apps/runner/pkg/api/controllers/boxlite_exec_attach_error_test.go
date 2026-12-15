package controllers

import (
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"sync"
	"testing"
	"time"

	sdkboxlite "github.com/boxlite-ai/boxlite/sdks/go"
	common_errors "github.com/boxlite-ai/common-go/pkg/errors"
	"github.com/boxlite-ai/runner/pkg/boxlite"
	"github.com/gin-gonic/gin"
)

func assertAttachRefusal(t *testing.T, response *http.Response, status int, code string) {
	t.Helper()
	if response == nil {
		t.Fatal("expected HTTP refusal")
	}
	defer response.Body.Close()
	if response.StatusCode != status {
		t.Errorf("expected HTTP %d, got %d", status, response.StatusCode)
	}
	if got := response.Header.Get("X-BoxLite-Error-Code"); got != code {
		t.Errorf("expected handshake code %q, got %q", code, got)
	}
	var body testErrorEnvelope
	if err := json.NewDecoder(response.Body).Decode(&body); err != nil {
		t.Fatalf("decode attach refusal: %v", err)
	}
	if body.Error.Code != code || body.Error.Type == "" || body.Error.Message == "" {
		t.Fatalf("expected error envelope with code %q, got %+v", code, body.Error)
	}
}

func dialRefusedAttach(t *testing.T, srv *httptest.Server) *http.Response {
	t.Helper()
	conn, response, err := dialAttach(t, srv, "execution")
	if err == nil {
		conn.Close()
		t.Fatal("expected handshake refusal")
	}
	return response
}

func TestAttachHandshakeErrorClassification(t *testing.T) {
	previous := resolveAttachExec
	defer func() { resolveAttachExec = previous }()
	for _, tc := range []struct {
		err    error
		status int
		code   string
	}{
		{boxlite.ErrExecNotFound, 404, "not_found"},
		{boxlite.ErrExecClosed, 404, "not_found"},
		{&sdkboxlite.Error{Code: sdkboxlite.ErrSessionReaped, Message: "session reaped"}, 410, "session_reaped"},
		{&sdkboxlite.Error{Code: sdkboxlite.ErrDatabase, Message: "sqlite busy"}, 503, "database_error"},
	} {
		t.Run(tc.err.Error(), func(t *testing.T) {
			resolveAttachExec = func(*gin.Context, string, string) (attachExec, error) { return nil, tc.err }
			srv := newAttachServer(t)
			defer srv.Close()
			assertAttachRefusal(t, dialRefusedAttach(t, srv), tc.status, tc.code)
		})
	}
}

func TestAttachPanicBeforeUpgrade(t *testing.T) {
	previous := resolveAttachExec
	resolveAttachExec = func(*gin.Context, string, string) (attachExec, error) { panic("attach failed") }
	defer func() { resolveAttachExec = previous }()
	router := gin.New()
	router.GET(executionRoute+"/attach", common_errors.Recovery(), BoxliteExecAttach)
	w := httptest.NewRecorder()
	router.ServeHTTP(w, httptest.NewRequest(http.MethodGet, executionPath+"/attach", nil))
	if w.Code != 500 || w.Header().Get("X-BoxLite-Error-Code") != "internal" {
		t.Fatalf("expected HTTP 500 with internal handshake code, got %d %v", w.Code, w.Header())
	}
}

type gatedAttachStream struct {
	stubStream
	entered chan struct{}
	resume  chan struct{}
}

func (s *gatedAttachStream) Chan() <-chan []byte {
	close(s.entered)
	<-s.resume
	return s.stubStream.Chan()
}

type gatedAttachPump struct {
	managedExecAttach
	stdout       *gatedAttachStream
	unsubscribed chan struct{}
	cleaning     chan struct{}
	release      chan struct{}
	disconnected chan struct{}
}

func (e gatedAttachPump) Subscribe(int) (attachStream, attachStream, func()) {
	return e.stdout, &stubStream{}, func() { close(e.unsubscribed) }
}

func (e gatedAttachPump) MarkDisconnected() {
	close(e.cleaning)
	<-e.release
	e.managedExecAttach.MarkDisconnected()
	close(e.disconnected)
}

func TestAttachDoesNotReleaseSlotBeforePumpsExit(t *testing.T) {
	execution := gatedAttachPump{
		managedExecAttach: managedExecAttach{me: &boxlite.ManagedExec{Done: make(chan struct{})}},
		stdout:            &gatedAttachStream{entered: make(chan struct{}), resume: make(chan struct{})},
		unsubscribed:      make(chan struct{}),
		cleaning:          make(chan struct{}),
		release:           make(chan struct{}),
		disconnected:      make(chan struct{}),
	}
	t.Cleanup(withStubExec(t, "execution", execution))
	srv := newAttachServer(t)
	t.Cleanup(srv.Close)
	release := sync.OnceFunc(func() { close(execution.release) })
	t.Cleanup(release)
	resume := sync.OnceFunc(func() { close(execution.stdout.resume) })
	t.Cleanup(resume)

	first, _, err := dialAttach(t, srv, "execution")
	if err != nil {
		t.Fatalf("initial attach: %v", err)
	}
	t.Cleanup(func() { first.Close() })
	await := func(event <-chan struct{}, failure string) {
		t.Helper()
		select {
		case <-event:
		case <-time.After(2 * time.Second):
			t.Fatal(failure)
		}
	}
	await(execution.stdout.entered, "stdout pump did not start")
	first.Close()
	await(execution.unsubscribed, "attach did not begin teardown")
	select {
	case <-execution.cleaning:
		t.Fatal("attach began releasing its slot while the stdout pump was still running")
	case <-time.After(50 * time.Millisecond):
	}
	assertAttachRefusal(t, dialRefusedAttach(t, srv), http.StatusServiceUnavailable, "upstream_unavailable")
	resume()
	await(execution.cleaning, "attach did not reach MarkDisconnected after the stdout pump exited")
	assertAttachRefusal(t, dialRefusedAttach(t, srv), http.StatusServiceUnavailable, "upstream_unavailable")
	release()
	await(execution.disconnected, "attach did not release its slot")
}
