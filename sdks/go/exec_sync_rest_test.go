//go:build boxlite_dev

package boxlite

import (
	"context"
	"encoding/json"
	"errors"
	"io"
	"net/http"
	"net/http/httptest"
	"reflect"
	"strings"
	"sync"
	"testing"
	"time"
)

const syncExecRestBoxID = "sync-box-1"

type syncExecRequest struct {
	method string
	path   string
	body   string
}

type syncExecReply struct {
	status int
	body   string
}

type syncExecServer struct {
	*httptest.Server
	mu          sync.Mutex
	configBody  string
	execReplies []syncExecReply
	requests    []syncExecRequest
	arrived     chan struct{}
	release     chan struct{}
}

func newSyncExecServer(t *testing.T, configBody string) *syncExecServer {
	t.Helper()
	s := &syncExecServer{configBody: configBody}
	s.Server = httptest.NewServer(http.HandlerFunc(s.serve))
	t.Cleanup(s.Close)
	return s
}

func (s *syncExecServer) serve(w http.ResponseWriter, r *http.Request) {
	w.Header().Set("Content-Type", "application/json")
	if r.Method == http.MethodGet && r.URL.Path == "/v1/boxes/"+syncExecRestBoxID {
		_, _ = io.WriteString(w, `{"box_id":"`+syncExecRestBoxID+`","name":"sync","status":"running",`+
			`"created_at":"2026-10-27T00:00:00Z","updated_at":"2026-10-27T00:00:00Z",`+
			`"pid":1,"image":"alpine:3.20","cpus":1,"memory_mib":256}`)
		return
	}
	if r.Method == http.MethodGet && r.URL.Path == "/v1/config" {
		s.mu.Lock()
		cfg := s.configBody
		s.mu.Unlock()
		_, _ = io.WriteString(w, cfg)
		return
	}
	body, _ := io.ReadAll(r.Body)
	s.mu.Lock()
	s.requests = append(s.requests, syncExecRequest{r.Method, r.URL.Path, string(body)})
	var reply syncExecReply
	if len(s.execReplies) > 0 {
		reply = s.execReplies[0]
		s.execReplies = s.execReplies[1:]
	} else {
		reply = syncExecReply{http.StatusNotFound, `{"error":{"code":"not_found","message":"no reply queued"}}`}
	}
	arrived, release := s.arrived, s.release
	s.mu.Unlock()

	if arrived != nil {
		arrived <- struct{}{}
		<-release
	}
	w.WriteHeader(reply.status)
	_, _ = io.WriteString(w, reply.body)
}

func (s *syncExecServer) queueExecReply(status int, body string) {
	s.mu.Lock()
	defer s.mu.Unlock()
	s.execReplies = append(s.execReplies, syncExecReply{status: status, body: body})
}

func (s *syncExecServer) hold(t *testing.T) (arrived <-chan struct{}, release func()) {
	t.Helper()
	s.mu.Lock()
	defer s.mu.Unlock()
	s.arrived = make(chan struct{}, 4)
	s.release = make(chan struct{})
	var once sync.Once
	releaseFn := func() { once.Do(func() { close(s.release) }) }
	t.Cleanup(releaseFn)
	return s.arrived, releaseFn
}

func (s *syncExecServer) received() []syncExecRequest {
	s.mu.Lock()
	defer s.mu.Unlock()
	return append([]syncExecRequest(nil), s.requests...)
}

func (s *syncExecServer) box(t *testing.T) *Box {
	t.Helper()
	rt, err := NewRest(BoxliteRestOptions{URL: s.URL})
	if err != nil {
		t.Fatalf("NewRest: %v", err)
	}
	t.Cleanup(func() { _ = rt.Close() })
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	box, err := rt.Get(ctx, syncExecRestBoxID)
	if err != nil {
		t.Fatalf("Get box: %v", err)
	}
	t.Cleanup(func() { _ = box.Close() })
	return box
}

func countSyncExecFrees(t *testing.T) <-chan struct{} {
	t.Helper()
	freed := make(chan struct{}, 16)
	hook := func() { freed <- struct{}{} }
	prev := syncExecFreeHook.Swap(&hook)
	t.Cleanup(func() { syncExecFreeHook.Store(prev) })
	return freed
}

func waitSyncExecSignal(t *testing.T, ch <-chan struct{}, what string) {
	t.Helper()
	select {
	case <-ch:
	case <-time.After(5 * time.Second):
		t.Fatalf("timed out waiting for %s", what)
	}
}

func TestRestExecSyncSuccessTruncationErrorMessageAndInteriorNULs(t *testing.T) {
	server := newSyncExecServer(t, `{"capabilities":{"sync_exec_enabled":true,"exec_user_enabled":true}}`)
	server.queueExecReply(http.StatusOK,
		`{"exit_code":0,"stdout":"hello\n","stderr":"","stdout_truncated":false,"stderr_truncated":false,"error_message":null}`)
	server.queueExecReply(http.StatusOK,
		`{"exit_code":7,"stdout":"part","stderr":"warn","stdout_truncated":true,"stderr_truncated":true,"error_message":"output truncated"}`)
	server.queueExecReply(http.StatusOK,
		`{"exit_code":0,"stdout":"a\u0000b","stderr":"c\u0000d","stdout_truncated":false,"stderr_truncated":false,"error_message":null}`)

	box := server.box(t)
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()

	// 1. Normal exit with options.
	res, err := box.ExecSync(ctx, "sh", []string{"-c", "echo hello"}, &SyncExecOptions{
		Env:            map[string]string{"FOO": "bar"},
		WorkingDir:     "/workspace",
		User:           "alice",
		Timeout:        5 * time.Second,
		MaxOutputBytes: 4096,
	})
	if err != nil {
		t.Fatalf("ExecSync normal: %v", err)
	}
	want := &SyncExecResult{ExitCode: 0, Stdout: "hello\n"}
	if !reflect.DeepEqual(res, want) {
		t.Fatalf("normal result = %+v, want %+v", res, want)
	}

	reqs := server.received()
	if len(reqs) != 1 || reqs[0].method != http.MethodPost || reqs[0].path != "/v1/boxes/"+syncExecRestBoxID+"/exec" {
		t.Fatalf("unexpected requests: %+v", reqs)
	}
	var payload map[string]any
	if err := json.Unmarshal([]byte(reqs[0].body), &payload); err != nil {
		t.Fatalf("unmarshal request body: %v", err)
	}
	if payload["command"] != "sh" || payload["sync"] != true || payload["working_dir"] != "/workspace" || payload["user"] != "alice" {
		t.Fatalf("unexpected request payload: %v", payload)
	}
	if payload["max_output_bytes"] != float64(4096) {
		t.Fatalf("max_output_bytes = %v, want 4096", payload["max_output_bytes"])
	}

	// 2. Non-zero exit + truncation + error_message.
	res, err = box.ExecSync(ctx, "false", nil, nil)
	if err != nil {
		t.Fatalf("ExecSync truncated: %v", err)
	}
	want = &SyncExecResult{
		ExitCode:        7,
		Stdout:          "part",
		Stderr:          "warn",
		StdoutTruncated: true,
		StderrTruncated: true,
		ErrorMessage:    "output truncated",
	}
	if !reflect.DeepEqual(res, want) {
		t.Fatalf("truncated result = %+v, want %+v", res, want)
	}

	// 3. Interior NUL bytes preserved losslessly.
	res, err = box.ExecSync(ctx, "printf", nil, nil)
	if err != nil {
		t.Fatalf("ExecSync interior NUL: %v", err)
	}
	if res.Stdout != "a\x00b" || res.Stderr != "c\x00d" {
		t.Fatalf("NUL preservation failed: stdout=%q stderr=%q", res.Stdout, res.Stderr)
	}
}

func TestRestExecSyncParameterBounds(t *testing.T) {
	server := newSyncExecServer(t, `{"capabilities":{"sync_exec_enabled":true}}`)
	box := server.box(t)
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()

	cases := []struct {
		name string
		opts *SyncExecOptions
	}{
		{"timeout below 0.1s", &SyncExecOptions{Timeout: 50 * time.Millisecond}},
		{"timeout above 300s", &SyncExecOptions{Timeout: 301 * time.Second}},
		{"max_output_bytes below 1024", &SyncExecOptions{MaxOutputBytes: 512}},
		{"max_output_bytes above 10MiB", &SyncExecOptions{MaxOutputBytes: 11 * 1024 * 1024}},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			res, err := box.ExecSync(ctx, "true", nil, tc.opts)
			if res != nil {
				t.Fatalf("got result %+v, want nil", res)
			}
			requireErrorCode(t, err, ErrInvalidArgument, "")
		})
	}
	if got := server.received(); len(got) != 0 {
		t.Fatalf("expected no /exec HTTP requests for invalid bounds, got %+v", got)
	}
}

func TestRestExecSyncUnsupportedAndHTTPErrors(t *testing.T) {
	t.Run("sync_exec_enabled false returns ErrUnsupported", func(t *testing.T) {
		server := newSyncExecServer(t, `{"capabilities":{"sync_exec_enabled":false}}`)
		box := server.box(t)
		ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		defer cancel()

		res, err := box.ExecSync(ctx, "true", nil, nil)
		if res != nil {
			t.Fatalf("got result %+v, want nil", res)
		}
		requireErrorCode(t, err, ErrUnsupported, "")
		if got := server.received(); len(got) != 0 {
			t.Fatalf("expected no /exec HTTP requests when capability disabled, got %+v", got)
		}
	})

	t.Run("HTTP 408 timeout error", func(t *testing.T) {
		server := newSyncExecServer(t, `{"capabilities":{"sync_exec_enabled":true}}`)
		server.queueExecReply(http.StatusRequestTimeout,
			`{"error":{"message":"command timed out","type":"TimeoutError","code":"timeout"}}`)
		box := server.box(t)
		ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		defer cancel()

		res, err := box.ExecSync(ctx, "sleep", []string{"60"}, nil)
		if res != nil || err == nil {
			t.Fatalf("got (%+v, %v), want error", res, err)
		}
		if !strings.Contains(err.Error(), "timed out") {
			t.Fatalf("unexpected error: %v", err)
		}
	})

	t.Run("HTTP 201 Created rejected for sync exec", func(t *testing.T) {
		server := newSyncExecServer(t, `{"capabilities":{"sync_exec_enabled":true}}`)
		server.queueExecReply(http.StatusCreated, `{"execution_id":"exec-201"}`)
		box := server.box(t)
		ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		defer cancel()

		res, err := box.ExecSync(ctx, "true", nil, nil)
		if res != nil || err == nil {
			t.Fatalf("got (%+v, %v), want error", res, err)
		}
	})
}

func TestRestExecSyncContextCancelFreesResultWithoutLeak(t *testing.T) {
	freed := countSyncExecFrees(t)
	server := newSyncExecServer(t, `{"capabilities":{"sync_exec_enabled":true}}`)
	server.queueExecReply(http.StatusOK,
		`{"exit_code":0,"stdout":"late","stderr":"","stdout_truncated":false,"stderr_truncated":false,"error_message":null}`)
	arrived, release := server.hold(t)
	box := server.box(t)

	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()

	errCh := make(chan error, 1)
	go func() {
		_, err := box.ExecSync(ctx, "echo", []string{"late"}, nil)
		errCh <- err
	}()

	waitSyncExecSignal(t, arrived, "exec request to reach server")
	cancel()
	select {
	case err := <-errCh:
		if !errors.Is(err, context.Canceled) {
			t.Fatalf("got %v, want context.Canceled", err)
		}
	case <-time.After(5 * time.Second):
		t.Fatal("timed out waiting for canceled ExecSync")
	}

	release()
	waitSyncExecSignal(t, freed, "late CSyncExecResult to be freed")
	select {
	case <-freed:
		t.Fatal("unexpected duplicate free")
	case <-time.After(50 * time.Millisecond):
	}
}

func TestRestExecSyncRuntimeCloseReturnsErrRuntimeClosed(t *testing.T) {
	freed := countSyncExecFrees(t)
	server := newSyncExecServer(t, `{"capabilities":{"sync_exec_enabled":true}}`)
	server.queueExecReply(http.StatusOK,
		`{"exit_code":0,"stdout":"late","stderr":"","stdout_truncated":false,"stderr_truncated":false,"error_message":null}`)
	arrived, release := server.hold(t)
	box := server.box(t)

	errCh := make(chan error, 1)
	go func() {
		_, err := box.ExecSync(context.Background(), "echo", []string{"late"}, nil)
		errCh <- err
	}()

	waitSyncExecSignal(t, arrived, "exec request to reach server")
	if err := box.runtime.Close(); err != nil {
		t.Fatalf("Close runtime: %v", err)
	}
	select {
	case err := <-errCh:
		if !errors.Is(err, ErrRuntimeClosed) {
			t.Fatalf("pending ExecSync: got %v, want ErrRuntimeClosed", err)
		}
	case <-time.After(5 * time.Second):
		t.Fatal("timed out waiting for ExecSync on Runtime.Close")
	}

	sent := len(server.received())
	if _, err := box.ExecSync(context.Background(), "true", nil, nil); !errors.Is(err, ErrRuntimeClosed) {
		t.Fatalf("ExecSync after close: got %v, want ErrRuntimeClosed", err)
	}
	if got := len(server.received()); got != sent {
		t.Fatalf("ExecSync after close sent %d request(s)", got-sent)
	}

	release()
	select {
	case <-freed:
	case <-time.After(200 * time.Millisecond):
		// Runtime.Close already stopped the drain loop, so the late Rust future
		// may be dropped before delivering a CSyncExecResult.
	}
}

func TestRestExecSyncInvalidUTF8ReturnsInvalidArgument(t *testing.T) {
	server := newSyncExecServer(t, `{"capabilities":{"sync_exec_enabled":true}}`)
	box := server.box(t)
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()

	invalid := string([]byte{0xff, 0xfe})
	cases := []struct {
		name    string
		command string
		opts    *SyncExecOptions
	}{
		{name: "invalid UTF-8 command", command: invalid},
		{name: "invalid UTF-8 working dir", command: "true", opts: &SyncExecOptions{WorkingDir: invalid}},
		{name: "invalid UTF-8 user", command: "true", opts: &SyncExecOptions{User: invalid}},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			res, err := box.ExecSync(ctx, tc.command, nil, tc.opts)
			if res != nil {
				t.Fatalf("got result %+v, want nil", res)
			}
			requireErrorCode(t, err, ErrInvalidArgument, "")
		})
	}
	if got := server.received(); len(got) != 0 {
		t.Fatalf("expected no /exec HTTP requests for invalid UTF-8 inputs, got %+v", got)
	}
}

func TestRestExecSyncConcurrentCloseBoundary(t *testing.T) {
	server := newSyncExecServer(t, `{"capabilities":{"sync_exec_enabled":true}}`)
	box := server.box(t)

	const workers = 16
	var wg sync.WaitGroup
	errs := make(chan error, workers)
	for i := 0; i < workers; i++ {
		wg.Add(1)
		go func() {
			defer wg.Done()
			_, err := box.ExecSync(context.Background(), "true", nil, nil)
			errs <- err
		}()
	}

	if err := box.runtime.Close(); err != nil {
		t.Fatalf("Close runtime: %v", err)
	}
	wg.Wait()
	close(errs)

	for err := range errs {
		if err == nil {
			continue
		}
		var e *Error
		if errors.Is(err, ErrRuntimeClosed) || (errors.As(err, &e) && (e.Code == ErrStopped || e.Code == ErrInvalidState || e.Code == ErrNotFound)) {
			continue
		}
		t.Fatalf("unexpected error during concurrent Close: %v", err)
	}

	sent := len(server.received())
	if _, err := box.ExecSync(context.Background(), "true", nil, nil); !errors.Is(err, ErrRuntimeClosed) {
		t.Fatalf("ExecSync after Close: got %v, want ErrRuntimeClosed", err)
	}
	if got := len(server.received()); got != sent {
		t.Fatalf("ExecSync after Close sent %d request(s)", got-sent)
	}
}
