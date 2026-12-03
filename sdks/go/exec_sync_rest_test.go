//go:build boxlite_dev

package boxlite

import (
	"bytes"
	"context"
	"crypto/sha1"
	"encoding/base64"
	"encoding/json"
	"errors"
	"io"
	"net/http"
	"net/http/httptest"
	"reflect"
	"runtime"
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
	wsHandler   func(io.ReadWriteCloser)
}

func newSyncExecServer(t *testing.T, configBody string) *syncExecServer {
	t.Helper()
	s := &syncExecServer{configBody: configBody}
	s.Server = httptest.NewServer(http.HandlerFunc(s.serve))
	t.Cleanup(s.Close)
	return s
}

func (s *syncExecServer) serve(w http.ResponseWriter, r *http.Request) {
	if strings.HasSuffix(r.URL.Path, "/attach") && strings.EqualFold(r.Header.Get("Upgrade"), "websocket") {
		s.serveWS(w, r)
		return
	}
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

func recordSyncExecSubmissions(t *testing.T) func() []string {
	t.Helper()
	var mu sync.Mutex
	var cmds []string
	hook := func(cmd string) {
		mu.Lock()
		cmds = append(cmds, cmd)
		mu.Unlock()
	}
	prev := syncExecSubmitHook.Swap(&hook)
	t.Cleanup(func() { syncExecSubmitHook.Store(prev) })
	return func() []string {
		mu.Lock()
		defer mu.Unlock()
		return append([]string(nil), cmds...)
	}
}

func waitSyncExecSignal(t *testing.T, ch <-chan struct{}, what string) {
	t.Helper()
	select {
	case <-ch:
	case <-time.After(5 * time.Second):
		t.Fatalf("timed out waiting for %s", what)
	}
}

func TestRestCmdSyncExecSuccessTruncationErrorMessageAndInteriorNULs(t *testing.T) {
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

	// 1. Normal exit with options via Cmd.Exec.
	cmd := box.Command("sh", "-c", "echo hello")
	cmd.Env = map[string]string{"FOO": "bar"}
	cmd.Dir = "/workspace"
	cmd.User = "alice"
	cmd.Timeout = 5 * time.Second
	cmd.Sync = true
	cmd.MaxOutputBytes = 4096

	res, err := cmd.Exec(ctx)
	if err != nil {
		t.Fatalf("Cmd.Exec normal: %v", err)
	}
	want := &ExecResult{ExitCode: 0, Stdout: "hello\n"}
	if !reflect.DeepEqual(res, want) {
		t.Fatalf("normal result = %+v, want %+v", res, want)
	}
	if cmd.ExitCode() != 0 {
		t.Fatalf("cmd.ExitCode() = %d, want 0", cmd.ExitCode())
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
	cmd2 := box.Command("false")
	cmd2.Sync = true
	res, err = cmd2.Exec(ctx)
	if err != nil {
		t.Fatalf("Cmd.Exec truncated: %v", err)
	}
	want = &ExecResult{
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
	if cmd2.ExitCode() != 7 {
		t.Fatalf("cmd2.ExitCode() = %d, want 7", cmd2.ExitCode())
	}

	// 3. Interior NUL bytes preserved losslessly.
	cmd3 := box.Command("printf")
	cmd3.Sync = true
	res, err = cmd3.Exec(ctx)
	if err != nil {
		t.Fatalf("Cmd.Exec interior NUL: %v", err)
	}
	if res.Stdout != "a\x00b" || res.Stderr != "c\x00d" {
		t.Fatalf("NUL preservation failed: stdout=%q stderr=%q", res.Stdout, res.Stderr)
	}
}

func TestRestCmdSyncRunOutputCombinedOutput(t *testing.T) {
	server := newSyncExecServer(t, `{"capabilities":{"sync_exec_enabled":true}}`)
	server.queueExecReply(http.StatusOK,
		`{"exit_code":3,"stdout":"out\n","stderr":"err\n","stdout_truncated":false,"stderr_truncated":false,"error_message":null}`)
	server.queueExecReply(http.StatusOK,
		`{"exit_code":0,"stdout":"from-output\n","stderr":"","stdout_truncated":false,"stderr_truncated":false,"error_message":null}`)
	server.queueExecReply(http.StatusOK,
		`{"exit_code":0,"stdout":"o1","stderr":"e1","stdout_truncated":false,"stderr_truncated":false,"error_message":null}`)

	box := server.box(t)
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()

	// Run with Stdout/Stderr writers
	var outBuf, errBuf bytes.Buffer
	cmdRun := box.Command("sh", "-c", "echo out")
	cmdRun.Sync = true
	cmdRun.Stdout = &outBuf
	cmdRun.Stderr = &errBuf
	if err := cmdRun.Run(ctx); err != nil {
		t.Fatalf("Cmd.Run: %v", err)
	}
	if cmdRun.ExitCode() != 3 {
		t.Fatalf("cmdRun.ExitCode() = %d, want 3", cmdRun.ExitCode())
	}
	if outBuf.String() != "out\n" || errBuf.String() != "err\n" {
		t.Fatalf("Run writers: stdout=%q stderr=%q", outBuf.String(), errBuf.String())
	}

	// Output
	cmdOut := box.Command("echo", "from-output")
	cmdOut.Sync = true
	out, err := cmdOut.Output(ctx)
	if err != nil {
		t.Fatalf("Cmd.Output: %v", err)
	}
	if string(out) != "from-output\n" {
		t.Fatalf("Output = %q, want %q", string(out), "from-output\n")
	}

	// CombinedOutput
	cmdComb := box.Command("sh")
	cmdComb.Sync = true
	comb, err := cmdComb.CombinedOutput(ctx)
	if err != nil {
		t.Fatalf("Cmd.CombinedOutput: %v", err)
	}
	if string(comb) != "o1e1" {
		t.Fatalf("CombinedOutput = %q, want %q", string(comb), "o1e1")
	}
}

func TestRestCmdDefaultStreamingUnchanged(t *testing.T) {
	// Default Box.Exec and Cmd.Exec (Sync == false) must NOT send sync: true
	// and must not check sync_exec_enabled capability.
	server := newSyncExecServer(t, `{"capabilities":{"sync_exec_enabled":false}}`)
	// Streaming StartExecution sends POST /v1/boxes/{id}/exec without sync:true;
	// returning 404 from mock server proves it hit the streaming POST /exec path
	// rather than being blocked by sync_exec_enabled=false or sending sync:true.
	server.queueExecReply(http.StatusNotFound, `{"error":{"code":"not_found","message":"streaming mock"}}`)
	server.queueExecReply(http.StatusNotFound, `{"error":{"code":"not_found","message":"streaming mock"}}`)

	box := server.box(t)
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()

	_, _ = box.Exec(ctx, "echo", "hi")
	_, _ = box.Command("echo", "hi").Exec(ctx)

	reqs := server.received()
	if len(reqs) != 2 {
		t.Fatalf("expected 2 streaming POST requests, got %d: %+v", len(reqs), reqs)
	}
	for i, req := range reqs {
		var payload map[string]any
		if err := json.Unmarshal([]byte(req.body), &payload); err != nil {
			t.Fatalf("req %d unmarshal: %v", i, err)
		}
		if syncVal, ok := payload["sync"]; ok && syncVal == true {
			t.Fatalf("req %d unexpectedly set sync=true on default streaming path: %v", i, payload)
		}
	}
}

type syncExecFailWriter struct {
	err error
}

func (w syncExecFailWriter) Write([]byte) (int, error) {
	return 0, w.err
}

func TestRestCmdDefaultStreamingPreCanceledContextZeroRequests(t *testing.T) {
	server := newSyncExecServer(t, `{"capabilities":{"sync_exec_enabled":true}}`)
	box := server.box(t)

	ctx, cancel := context.WithCancel(context.Background())
	cancel()

	res, err := box.Command("echo", "hi").Exec(ctx)
	if res != nil {
		t.Fatalf("got result %+v, want nil", res)
	}
	if !errors.Is(err, context.Canceled) {
		t.Fatalf("got %v, want context.Canceled", err)
	}
	if got := server.received(); len(got) != 0 {
		t.Fatalf("expected 0 /exec HTTP requests for pre-canceled ctx, got %+v", got)
	}
}

func TestRestCmdSyncWriterErrorPropagated(t *testing.T) {
	server := newSyncExecServer(t, `{"capabilities":{"sync_exec_enabled":true}}`)
	server.queueExecReply(http.StatusOK,
		`{"exit_code":5,"stdout":"out-bytes","stderr":"err-bytes","stdout_truncated":false,"stderr_truncated":false,"error_message":null}`)
	server.queueExecReply(http.StatusOK,
		`{"exit_code":6,"stdout":"","stderr":"err-bytes","stdout_truncated":false,"stderr_truncated":false,"error_message":null}`)

	box := server.box(t)
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()

	stdoutBoom := errors.New("stdout write failed")
	cmdOut := box.Command("sh")
	cmdOut.Sync = true
	cmdOut.Stdout = syncExecFailWriter{err: stdoutBoom}
	res, err := cmdOut.Exec(ctx)
	if !errors.Is(err, stdoutBoom) {
		t.Fatalf("stdout write error: got %v, want %v", err, stdoutBoom)
	}
	if res == nil || res.ExitCode != 5 || res.Stdout != "out-bytes" {
		t.Fatalf("stdout write error result = %+v, want exit 5 with captured stdout", res)
	}
	if cmdOut.ExitCode() != 5 {
		t.Fatalf("cmdOut.ExitCode() = %d, want 5", cmdOut.ExitCode())
	}

	stderrBoom := errors.New("stderr write failed")
	cmdErr := box.Command("sh")
	cmdErr.Sync = true
	cmdErr.Stderr = syncExecFailWriter{err: stderrBoom}
	res, err = cmdErr.Exec(ctx)
	if !errors.Is(err, stderrBoom) {
		t.Fatalf("stderr write error: got %v, want %v", err, stderrBoom)
	}
	if res == nil || res.ExitCode != 6 || res.Stderr != "err-bytes" {
		t.Fatalf("stderr write error result = %+v, want exit 6 with captured stderr", res)
	}
	if cmdErr.ExitCode() != 6 {
		t.Fatalf("cmdErr.ExitCode() = %d, want 6", cmdErr.ExitCode())
	}
}

func TestRestCmdSyncExecParameterBounds(t *testing.T) {
	server := newSyncExecServer(t, `{"capabilities":{"sync_exec_enabled":true}}`)
	box := server.box(t)
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()

	cases := []struct {
		name      string
		configure func(*Cmd)
	}{
		{"timeout below 0.1s", func(c *Cmd) { c.Timeout = 50 * time.Millisecond }},
		{"timeout above 300s", func(c *Cmd) { c.Timeout = 301 * time.Second }},
		{"max_output_bytes below 1024", func(c *Cmd) { c.MaxOutputBytes = 512 }},
		{"max_output_bytes above 10MiB", func(c *Cmd) { c.MaxOutputBytes = 11 * 1024 * 1024 }},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			cmd := box.Command("true")
			cmd.Sync = true
			tc.configure(cmd)
			res, err := cmd.Exec(ctx)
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

func TestRestCmdSyncExecUnsupportedAndHTTPErrors(t *testing.T) {
	t.Run("sync_exec_enabled false returns ErrUnsupported", func(t *testing.T) {
		server := newSyncExecServer(t, `{"capabilities":{"sync_exec_enabled":false}}`)
		box := server.box(t)
		ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		defer cancel()

		cmd := box.Command("true")
		cmd.Sync = true
		res, err := cmd.Exec(ctx)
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

		cmd := box.Command("sleep", "60")
		cmd.Sync = true
		res, err := cmd.Exec(ctx)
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

		cmd := box.Command("true")
		cmd.Sync = true
		res, err := cmd.Exec(ctx)
		if res != nil || err == nil {
			t.Fatalf("got (%+v, %v), want error", res, err)
		}
	})
}

func TestRestCmdSyncExecContextCancelFreesResultWithoutLeak(t *testing.T) {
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
		cmd := box.Command("echo", "late")
		cmd.Sync = true
		_, err := cmd.Exec(ctx)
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
		t.Fatal("timed out waiting for canceled Cmd.Exec")
	}

	release()
	waitSyncExecSignal(t, freed, "late CSyncExecResult to be freed")
	select {
	case <-freed:
		t.Fatal("unexpected duplicate free")
	case <-time.After(50 * time.Millisecond):
	}
}

func TestRestCmdSyncExecRuntimeCloseReturnsErrRuntimeClosed(t *testing.T) {
	freed := countSyncExecFrees(t)
	server := newSyncExecServer(t, `{"capabilities":{"sync_exec_enabled":true}}`)
	server.queueExecReply(http.StatusOK,
		`{"exit_code":0,"stdout":"late","stderr":"","stdout_truncated":false,"stderr_truncated":false,"error_message":null}`)
	arrived, release := server.hold(t)
	box := server.box(t)

	errCh := make(chan error, 1)
	go func() {
		cmd := box.Command("echo", "late")
		cmd.Sync = true
		_, err := cmd.Exec(context.Background())
		errCh <- err
	}()

	waitSyncExecSignal(t, arrived, "exec request to reach server")
	if err := box.runtime.Close(); err != nil {
		t.Fatalf("Close runtime: %v", err)
	}
	select {
	case err := <-errCh:
		if !errors.Is(err, ErrRuntimeClosed) {
			t.Fatalf("pending Cmd.Exec: got %v, want ErrRuntimeClosed", err)
		}
	case <-time.After(5 * time.Second):
		t.Fatal("timed out waiting for Cmd.Exec on Runtime.Close")
	}

	sent := len(server.received())
	cmdAfter := box.Command("true")
	cmdAfter.Sync = true
	if _, err := cmdAfter.Exec(context.Background()); !errors.Is(err, ErrRuntimeClosed) {
		t.Fatalf("Cmd.Exec after close: got %v, want ErrRuntimeClosed", err)
	}
	if got := len(server.received()); got != sent {
		t.Fatalf("Cmd.Exec after close sent %d request(s)", got-sent)
	}

	release()
	select {
	case <-freed:
	case <-time.After(200 * time.Millisecond):
		// Runtime.Close already stopped the drain loop, so the late Rust future
		// may be dropped before delivering a CSyncExecResult.
	}
}

func TestRestCmdSyncExecInvalidUTF8ReturnsInvalidArgument(t *testing.T) {
	server := newSyncExecServer(t, `{"capabilities":{"sync_exec_enabled":true}}`)
	box := server.box(t)
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()

	invalid := string([]byte{0xff, 0xfe})
	cases := []struct {
		name      string
		command   string
		configure func(*Cmd)
	}{
		{name: "invalid UTF-8 command", command: invalid},
		{name: "invalid UTF-8 working dir", command: "true", configure: func(c *Cmd) { c.Dir = invalid }},
		{name: "invalid UTF-8 user", command: "true", configure: func(c *Cmd) { c.User = invalid }},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			cmd := box.Command(tc.command)
			cmd.Sync = true
			if tc.configure != nil {
				tc.configure(cmd)
			}
			res, err := cmd.Exec(ctx)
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

func TestRestCmdSyncExecConcurrentCloseBoundary(t *testing.T) {
	server := newSyncExecServer(t, `{"capabilities":{"sync_exec_enabled":true}}`)
	box := server.box(t)

	const workers = 16
	var wg sync.WaitGroup
	errs := make(chan error, workers)
	for i := 0; i < workers; i++ {
		wg.Add(1)
		go func() {
			defer wg.Done()
			cmd := box.Command("true")
			cmd.Sync = true
			_, err := cmd.Exec(context.Background())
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
	cmdAfter := box.Command("true")
	cmdAfter.Sync = true
	if _, err := cmdAfter.Exec(context.Background()); !errors.Is(err, ErrRuntimeClosed) {
		t.Fatalf("Cmd.Exec after Close: got %v, want ErrRuntimeClosed", err)
	}
	if got := len(server.received()); got != sent {
		t.Fatalf("Cmd.Exec after Close sent %d request(s)", got-sent)
	}
}

func TestRestCmdSyncExecCanceledWhileWaitingForAgentMuSkipsHTTP(t *testing.T) {
	waitForEmptyActiveHandles(t, "before test")
	submitted := recordSyncExecSubmissions(t)
	server := newSyncExecServer(t, `{"capabilities":{"sync_exec_enabled":true}}`)
	box := server.box(t)

	box.runtime.agentMu.Lock()
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()

	errCh := make(chan error, 1)
	go func() {
		cmd := box.Command("echo", "canceled")
		cmd.Sync = true
		_, err := cmd.Exec(ctx)
		errCh <- err
	}()

	deadline := time.After(5 * time.Second)
	for box.mu.TryLock() {
		box.mu.Unlock()
		select {
		case err := <-errCh:
			box.runtime.agentMu.Unlock()
			t.Fatalf("Cmd.Exec returned unexpectedly before cancel: %v", err)
		case <-deadline:
			box.runtime.agentMu.Unlock()
			t.Fatal("timed out waiting for Cmd.Exec to acquire box.mu and block on agentMu")
		default:
			runtime.Gosched()
		}
	}

	cancel()
	box.runtime.agentMu.Unlock()

	select {
	case err := <-errCh:
		if !errors.Is(err, context.Canceled) {
			t.Fatalf("canceled Cmd.Exec: got %v, want context.Canceled", err)
		}
	case <-time.After(5 * time.Second):
		t.Fatal("timed out waiting for canceled Cmd.Exec")
	}

	waitForEmptyActiveHandles(t, "after test")
	if got := submitted(); len(got) != 0 {
		t.Fatalf("expected 0 native sync exec submissions for canceled call, got %v", got)
	}
}

func TestRestCmdStreamingExecCanceledWhileWaitingForAgentMuSkipsHTTP(t *testing.T) {
	waitForEmptyActiveHandles(t, "before test")
	server := newSyncExecServer(t, `{"capabilities":{"sync_exec_enabled":true}}`)
	box := server.box(t)

	box.runtime.agentMu.Lock()
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()

	errCh := make(chan error, 1)
	go func() {
		cmd := box.Command("echo", "canceled")
		_, err := cmd.Exec(ctx)
		errCh <- err
	}()

	deadline := time.After(5 * time.Second)
	for {
		stacks := captureAllGoroutineStacks()
		if hasGoroutineWithActiveFrames(stacks, "(*Cmd).Exec(", "sync.(*RWMutex).RLock(") {
			break
		}
		select {
		case err := <-errCh:
			box.runtime.agentMu.Unlock()
			t.Fatalf("Cmd.Exec returned unexpectedly before cancel: %v", err)
		case <-deadline:
			box.runtime.agentMu.Unlock()
			t.Fatal("timed out waiting for Cmd.Exec to block on agentMu.RLock")
		default:
			runtime.Gosched()
		}
	}

	cancel()
	box.runtime.agentMu.Unlock()

	select {
	case err := <-errCh:
		if !errors.Is(err, context.Canceled) {
			t.Fatalf("canceled streaming Cmd.Exec: got %v, want context.Canceled", err)
		}
	case <-time.After(5 * time.Second):
		t.Fatal("timed out waiting for canceled streaming Cmd.Exec")
	}

	waitForEmptyActiveHandles(t, "after test")
	if got := server.received(); len(got) != 0 {
		t.Fatalf("expected 0 HTTP requests for canceled streaming Cmd.Exec, got %+v", got)
	}
}

func TestRestStartExecutionCanceledWhileWaitingForBoxMuSkipsHTTP(t *testing.T) {
	waitForEmptyActiveHandles(t, "before test")
	server := newSyncExecServer(t, `{"capabilities":{"sync_exec_enabled":true}}`)
	box := server.box(t)

	box.mu.Lock()
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()

	errCh := make(chan error, 1)
	go func() {
		_, err := box.StartExecution(ctx, "echo", []string{"canceled"}, nil)
		errCh <- err
	}()

	deadline := time.After(5 * time.Second)
	for {
		stacks := captureAllGoroutineStacks()
		if hasGoroutineWithActiveFrames(stacks, "(*Box).StartExecution(", "(*Box).acquire(") {
			break
		}
		select {
		case err := <-errCh:
			box.mu.Unlock()
			t.Fatalf("StartExecution returned unexpectedly before cancel: %v", err)
		case <-deadline:
			box.mu.Unlock()
			t.Fatal("timed out waiting for StartExecution to block in acquire")
		default:
			runtime.Gosched()
		}
	}

	cancel()
	box.mu.Unlock()

	select {
	case err := <-errCh:
		if !errors.Is(err, context.Canceled) {
			t.Fatalf("canceled StartExecution: got %v, want context.Canceled", err)
		}
	case <-time.After(5 * time.Second):
		t.Fatal("timed out waiting for canceled StartExecution")
	}

	if !box.mu.TryLock() {
		t.Fatal("box.mu.TryLock failed after canceled StartExecution; unlock() was not called")
	}
	box.mu.Unlock()

	waitForEmptyActiveHandles(t, "after test")
	if got := server.received(); len(got) != 0 {
		t.Fatalf("expected 0 HTTP requests for canceled StartExecution, got %+v", got)
	}
}

func TestRestStartExecutionAfterRuntimeCloseReturnsErrRuntimeClosed(t *testing.T) {
	waitForEmptyActiveHandles(t, "before test")
	server := newSyncExecServer(t, `{"capabilities":{"sync_exec_enabled":true}}`)
	box := server.box(t)

	if err := box.runtime.Close(); err != nil {
		t.Fatalf("runtime.Close: %v", err)
	}

	sent := len(server.received())
	_, err := box.StartExecution(context.Background(), "echo", []string{"after-close"}, nil)
	if !errors.Is(err, ErrRuntimeClosed) {
		t.Fatalf("StartExecution after runtime.Close: got %v, want ErrRuntimeClosed", err)
	}
	if got := len(server.received()); got != sent {
		t.Fatalf("StartExecution after runtime.Close sent %d HTTP request(s)", got-sent)
	}
	waitForEmptyActiveHandles(t, "after test")
}

func TestRestStartExecutionCanceledWhileWaitingForDrainMuSkipsHTTP(t *testing.T) {
	waitForEmptyActiveHandles(t, "before test")
	server := newSyncExecServer(t, `{"capabilities":{"sync_exec_enabled":true}}`)
	box := server.box(t)

	box.runtime.drainMu.Lock()
	drainLocked := true
	defer func() {
		if drainLocked {
			box.runtime.drainMu.Unlock()
		}
	}()

	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()

	errCh := make(chan error, 1)
	go func() {
		_, err := box.StartExecution(ctx, "echo", []string{"canceled"}, nil)
		errCh <- err
	}()

	deadline := time.After(5 * time.Second)
	for {
		stacks := captureAllGoroutineStacks()
		if hasGoroutineWithActiveFrames(stacks, "(*Box).StartExecution(", "(*Runtime).ensureDrainRunning(") {
			break
		}
		select {
		case err := <-errCh:
			t.Fatalf("StartExecution returned unexpectedly before cancel: %v", err)
		case <-deadline:
			t.Fatal("timed out waiting for StartExecution to block in ensureDrainRunning")
		default:
			runtime.Gosched()
		}
	}

	cancel()
	box.runtime.drainMu.Unlock()
	drainLocked = false

	select {
	case err := <-errCh:
		if !errors.Is(err, context.Canceled) {
			t.Fatalf("canceled StartExecution: got %v, want context.Canceled", err)
		}
	case <-time.After(5 * time.Second):
		t.Fatal("timed out waiting for canceled StartExecution")
	}

	if !box.mu.TryLock() {
		t.Fatal("box.mu.TryLock failed after canceled StartExecution; unlock() was not called")
	}
	box.mu.Unlock()

	waitForEmptyActiveHandles(t, "after test")
	if got := server.received(); len(got) != 0 {
		t.Fatalf("expected 0 HTTP requests for canceled StartExecution, got %+v", got)
	}
}

func TestRestStartExecutionRuntimeClosedWhileWaitingForDrainMuSkipsHTTP(t *testing.T) {
	waitForEmptyActiveHandles(t, "before test")
	server := newSyncExecServer(t, `{"capabilities":{"sync_exec_enabled":true}}`)
	box := server.box(t)

	box.runtime.drainMu.Lock()
	drainLocked := true
	defer func() {
		if drainLocked {
			box.runtime.drainMu.Unlock()
		}
	}()

	type startResult struct {
		exec *Execution
		err  error
	}
	resCh := make(chan startResult, 1)
	go func() {
		exec, err := box.StartExecution(context.Background(), "echo", []string{"closed-during-drain"}, nil)
		resCh <- startResult{exec: exec, err: err}
	}()

	deadline := time.After(5 * time.Second)
	for {
		stacks := captureAllGoroutineStacks()
		if hasGoroutineWithActiveFrames(stacks, "(*Box).StartExecution(", "(*Runtime).ensureDrainRunning(") {
			break
		}
		select {
		case res := <-resCh:
			t.Fatalf("StartExecution returned unexpectedly before runtime.Close: exec=%v err=%v", res.exec, res.err)
		case <-deadline:
			t.Fatal("timed out waiting for StartExecution to block in ensureDrainRunning")
		default:
			runtime.Gosched()
		}
	}

	closeErrCh := make(chan error, 1)
	go func() {
		closeErrCh <- box.runtime.Close()
	}()

	select {
	case <-box.runtime.closing:
	case <-time.After(5 * time.Second):
		t.Fatal("timed out waiting for runtime.closing to fire")
	}

	box.runtime.drainMu.Unlock()
	drainLocked = false

	var res startResult
	select {
	case res = <-resCh:
	case <-time.After(5 * time.Second):
		t.Fatal("timed out waiting for StartExecution after runtime.Close")
	}

	select {
	case err := <-closeErrCh:
		if err != nil {
			t.Fatalf("runtime.Close: %v", err)
		}
	case <-time.After(5 * time.Second):
		t.Fatal("timed out waiting for runtime.Close")
	}

	if !errors.Is(res.err, ErrRuntimeClosed) {
		t.Fatalf("StartExecution during runtime.Close: got %v, want ErrRuntimeClosed", res.err)
	}
	if res.exec != nil {
		t.Fatalf("StartExecution during runtime.Close: got non-nil execution %v, want nil", res.exec)
	}

	if !box.mu.TryLock() {
		t.Fatal("box.mu.TryLock failed after StartExecution during runtime.Close; unlock() was not called")
	}
	box.mu.Unlock()

	waitForEmptyActiveHandles(t, "after test")
	if got := server.received(); len(got) != 0 {
		t.Fatalf("expected 0 HTTP requests for StartExecution during runtime.Close, got %+v", got)
	}
}

func captureAllGoroutineStacks() []byte {
	buf := make([]byte, 64*1024)
	for {
		n := runtime.Stack(buf, true)
		if n < len(buf) {
			return buf[:n]
		}
		buf = make([]byte, len(buf)*2)
	}
}

func hasGoroutineWithActiveFrames(stacks []byte, frames ...string) bool {
	for _, block := range bytes.Split(stacks, []byte("\n\n")) {
		if idx := bytes.Index(block, []byte("\ncreated by ")); idx >= 0 {
			block = block[:idx]
		}
		matched := true
		for _, frame := range frames {
			if !bytes.Contains(block, []byte(frame)) {
				matched = false
				break
			}
		}
		if matched {
			return true
		}
	}
	return false
}

func activeHandlesCount() int {
	count := 0
	activeHandles.Range(func(_, _ any) bool {
		count++
		return true
	})
	return count
}

func waitForEmptyActiveHandles(t *testing.T, phase string) {
	t.Helper()
	deadline := time.Now().Add(5 * time.Second)
	for {
		if activeHandlesCount() == 0 {
			return
		}
		if time.Now().After(deadline) {
			t.Fatalf("%s: timed out waiting for activeHandles to drain (remaining=%d)", phase, activeHandlesCount())
		}
		time.Sleep(time.Millisecond)
	}
}

func TestRestCmdSyncExecCanceledWhileWaitingForDrainMuSkipsHTTP(t *testing.T) {
	waitForEmptyActiveHandles(t, "before test")
	submitted := recordSyncExecSubmissions(t)
	server := newSyncExecServer(t, `{"capabilities":{"sync_exec_enabled":true}}`)
	box := server.box(t)

	box.runtime.drainMu.Lock()
	drainLocked := true
	defer func() {
		if drainLocked {
			box.runtime.drainMu.Unlock()
		}
	}()

	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()

	errCh := make(chan error, 1)
	go func() {
		cmd := box.Command("echo", "canceled")
		cmd.Sync = true
		_, err := cmd.Exec(ctx)
		errCh <- err
	}()

	deadline := time.After(5 * time.Second)
	for {
		agentBlocked := true
		if box.runtime.agentMu.TryLock() {
			box.runtime.agentMu.Unlock()
			agentBlocked = false
		}
		if agentBlocked {
			stacks := captureAllGoroutineStacks()
			if hasGoroutineWithActiveFrames(stacks, "(*Box).execSync(", "(*Runtime).ensureDrainRunning(") {
				break
			}
		}
		select {
		case err := <-errCh:
			t.Fatalf("Cmd.Exec returned unexpectedly before cancel: %v", err)
		case <-deadline:
			t.Fatal("timed out waiting for Cmd.Exec to hold agentMu and block in ensureDrainRunning")
		default:
			runtime.Gosched()
		}
	}

	cancel()
	box.runtime.drainMu.Unlock()
	drainLocked = false

	select {
	case err := <-errCh:
		if !errors.Is(err, context.Canceled) {
			t.Fatalf("canceled Cmd.Exec: got %v, want context.Canceled", err)
		}
	case <-time.After(5 * time.Second):
		t.Fatal("timed out waiting for canceled Cmd.Exec")
	}

	waitForEmptyActiveHandles(t, "after test")
	if got := submitted(); len(got) != 0 {
		t.Fatalf("expected 0 native sync exec submissions for canceled call, got %v", got)
	}
}

func captureAllGoroutineStacks() []byte {
	buf := make([]byte, 64*1024)
	for {
		n := runtime.Stack(buf, true)
		if n < len(buf) {
			return buf[:n]
		}
		buf = make([]byte, len(buf)*2)
	}
}

func hasGoroutineWithActiveFrames(stacks []byte, frames ...string) bool {
	for _, block := range bytes.Split(stacks, []byte("\n\n")) {
		if idx := bytes.Index(block, []byte("\ncreated by ")); idx >= 0 {
			block = block[:idx]
		}
		matched := true
		for _, frame := range frames {
			if !bytes.Contains(block, []byte(frame)) {
				matched = false
				break
			}
		}
		if matched {
			return true
		}
	}
	return false
}

func activeHandlesCount() int {
	count := 0
	activeHandles.Range(func(_, _ any) bool {
		count++
		return true
	})
	return count
}

func waitForEmptyActiveHandles(t *testing.T, phase string) {
	t.Helper()
	deadline := time.Now().Add(5 * time.Second)
	for {
		if activeHandlesCount() == 0 {
			return
		}
		if time.Now().After(deadline) {
			t.Fatalf("%s: timed out waiting for activeHandles to drain (remaining=%d)", phase, activeHandlesCount())
		}
		time.Sleep(time.Millisecond)
	}
}

func TestRestCmdSyncExecCanceledWhileWaitingForDrainMuSkipsHTTP(t *testing.T) {
	waitForEmptyActiveHandles(t, "before test")
	server := newSyncExecServer(t, `{"capabilities":{"sync_exec_enabled":true}}`)
	server.queueExecReply(http.StatusOK,
		`{"exit_code":0,"stdout":"ok","stderr":"","stdout_truncated":false,"stderr_truncated":false,"error_message":null}`)
	box := server.box(t)

	box.runtime.drainMu.Lock()
	drainLocked := true
	defer func() {
		if drainLocked {
			box.runtime.drainMu.Unlock()
		}
	}()

	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()

	errCh := make(chan error, 1)
	go func() {
		cmd := box.Command("echo", "canceled")
		cmd.Sync = true
		_, err := cmd.Exec(ctx)
		errCh <- err
	}()

	deadline := time.After(5 * time.Second)
	for {
		agentBlocked := true
		if box.runtime.agentMu.TryLock() {
			box.runtime.agentMu.Unlock()
			agentBlocked = false
		}
		if agentBlocked {
			stacks := captureAllGoroutineStacks()
			if hasGoroutineWithActiveFrames(stacks, "(*Box).execSync(", "(*Runtime).ensureDrainRunning(") {
				break
			}
		}
		select {
		case err := <-errCh:
			t.Fatalf("Cmd.Exec returned unexpectedly before cancel: %v", err)
		case <-deadline:
			t.Fatal("timed out waiting for Cmd.Exec to hold agentMu and block in ensureDrainRunning")
		default:
			runtime.Gosched()
		}
	}

	cancel()
	box.runtime.drainMu.Unlock()
	drainLocked = false

	select {
	case err := <-errCh:
		if !errors.Is(err, context.Canceled) {
			t.Fatalf("canceled Cmd.Exec: got %v, want context.Canceled", err)
		}
	case <-time.After(5 * time.Second):
		t.Fatal("timed out waiting for canceled Cmd.Exec")
	}

	cmd2 := box.Command("echo", "ok")
	cmd2.Sync = true
	res, err := cmd2.Exec(context.Background())
	if err != nil {
		t.Fatalf("subsequent Cmd.Exec failed: %v", err)
	}
	if res == nil || res.Stdout != "ok" {
		t.Fatalf("subsequent Cmd.Exec = %+v, want stdout \"ok\"", res)
	}
	waitForEmptyActiveHandles(t, "after test")
	if got := len(server.received()); got != 1 {
		t.Fatalf("expected exactly 1 /exec HTTP request (canceled call must not submit), got %d", got)
	}
}

func TestRestCmdSyncTruncationContract(t *testing.T) {
	server := newSyncExecServer(t, `{"capabilities":{"sync_exec_enabled":true}}`)
	// 1. Output with stdout truncated
	server.queueExecReply(http.StatusOK,
		`{"exit_code":0,"stdout":"partial-out","stderr":"ignored","stdout_truncated":true,"stderr_truncated":false,"error_message":null}`)
	// 2. Output with only stderr truncated (stderr not requested)
	server.queueExecReply(http.StatusOK,
		`{"exit_code":0,"stdout":"full-out","stderr":"partial-err","stdout_truncated":false,"stderr_truncated":true,"error_message":null}`)
	// 3. CombinedOutput with stdout truncated
	server.queueExecReply(http.StatusOK,
		`{"exit_code":0,"stdout":"o1","stderr":"e1","stdout_truncated":true,"stderr_truncated":false,"error_message":null}`)
	// 4. CombinedOutput with stderr truncated
	server.queueExecReply(http.StatusOK,
		`{"exit_code":0,"stdout":"o2","stderr":"e2","stdout_truncated":false,"stderr_truncated":true,"error_message":null}`)
	// 5. Run with Stdout writer and stdout truncated
	server.queueExecReply(http.StatusOK,
		`{"exit_code":0,"stdout":"o3","stderr":"","stdout_truncated":true,"stderr_truncated":false,"error_message":null}`)
	// 6. Run with Stderr writer and stderr truncated
	server.queueExecReply(http.StatusOK,
		`{"exit_code":0,"stdout":"","stderr":"e4","stdout_truncated":false,"stderr_truncated":true,"error_message":null}`)
	// 7. Run with both writers and both truncated
	server.queueExecReply(http.StatusOK,
		`{"exit_code":0,"stdout":"o5","stderr":"e5","stdout_truncated":true,"stderr_truncated":true,"error_message":null}`)
	// 8. Run with no writers and both truncated
	server.queueExecReply(http.StatusOK,
		`{"exit_code":0,"stdout":"o6","stderr":"e6","stdout_truncated":true,"stderr_truncated":true,"error_message":null}`)

	box := server.box(t)
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()

	cmdOut1 := box.Command("sh")
	cmdOut1.Sync = true
	out1, err := cmdOut1.Output(ctx)
	if string(out1) != "partial-out" {
		t.Fatalf("Output stdout truncated bytes = %q, want %q", string(out1), "partial-out")
	}
	if !errors.Is(err, ErrOutputTruncated) {
		t.Fatalf("Output with stdout_truncated=true: got %v, want ErrOutputTruncated", err)
	}

	cmdOut2 := box.Command("sh")
	cmdOut2.Sync = true
	out2, err := cmdOut2.Output(ctx)
	if err != nil {
		t.Fatalf("Output with only stderr_truncated=true returned %v, want nil", err)
	}
	if string(out2) != "full-out" {
		t.Fatalf("Output stderr truncated bytes = %q, want %q", string(out2), "full-out")
	}

	cmdComb1 := box.Command("sh")
	cmdComb1.Sync = true
	comb1, err := cmdComb1.CombinedOutput(ctx)
	if string(comb1) != "o1e1" {
		t.Fatalf("CombinedOutput stdout truncated bytes = %q, want %q", string(comb1), "o1e1")
	}
	if !errors.Is(err, ErrOutputTruncated) {
		t.Fatalf("CombinedOutput with stdout_truncated=true: got %v, want ErrOutputTruncated", err)
	}

	cmdComb2 := box.Command("sh")
	cmdComb2.Sync = true
	comb2, err := cmdComb2.CombinedOutput(ctx)
	if string(comb2) != "o2e2" {
		t.Fatalf("CombinedOutput stderr truncated bytes = %q, want %q", string(comb2), "o2e2")
	}
	if !errors.Is(err, ErrOutputTruncated) {
		t.Fatalf("CombinedOutput with stderr_truncated=true: got %v, want ErrOutputTruncated", err)
	}

	var buf5 bytes.Buffer
	cmdRun1 := box.Command("sh")
	cmdRun1.Sync = true
	cmdRun1.Stdout = &buf5
	if err := cmdRun1.Run(ctx); !errors.Is(err, ErrOutputTruncated) {
		t.Fatalf("Run with Stdout writer and stdout_truncated=true: got %v, want ErrOutputTruncated", err)
	}
	if buf5.String() != "o3" {
		t.Fatalf("Run buf5 = %q, want %q", buf5.String(), "o3")
	}

	var buf6 bytes.Buffer
	cmdRun2 := box.Command("sh")
	cmdRun2.Sync = true
	cmdRun2.Stderr = &buf6
	if err := cmdRun2.Run(ctx); !errors.Is(err, ErrOutputTruncated) {
		t.Fatalf("Run with Stderr writer and stderr_truncated=true: got %v, want ErrOutputTruncated", err)
	}
	if buf6.String() != "e4" {
		t.Fatalf("Run buf6 = %q, want %q", buf6.String(), "e4")
	}

	var buf7a, buf7b bytes.Buffer
	cmdRun3 := box.Command("sh")
	cmdRun3.Sync = true
	cmdRun3.Stdout = &buf7a
	cmdRun3.Stderr = &buf7b
	if err := cmdRun3.Run(ctx); !errors.Is(err, ErrOutputTruncated) {
		t.Fatalf("Run with both writers and both truncated: got %v, want ErrOutputTruncated", err)
	}
	if buf7a.String() != "o5" || buf7b.String() != "e5" {
		t.Fatalf("Run buf7a=%q buf7b=%q, want %q and %q", buf7a.String(), buf7b.String(), "o5", "e5")
	}

	cmdRun4 := box.Command("sh")
	cmdRun4.Sync = true
	if err := cmdRun4.Run(ctx); err != nil {
		t.Fatalf("Run with no writers and truncated output returned %v, want nil", err)
	}
}

func TestRestCmdSyncWriterErrorsBothStreams(t *testing.T) {
	server := newSyncExecServer(t, `{"capabilities":{"sync_exec_enabled":true}}`)
	server.queueExecReply(http.StatusOK,
		`{"exit_code":5,"stdout":"out-bytes","stderr":"diagnostic","stdout_truncated":false,"stderr_truncated":false,"error_message":null}`)
	server.queueExecReply(http.StatusOK,
		`{"exit_code":6,"stdout":"out-bytes","stderr":"err-bytes","stdout_truncated":false,"stderr_truncated":false,"error_message":null}`)
	server.queueExecReply(http.StatusOK,
		`{"exit_code":7,"stdout":"out-bytes","stderr":"err-bytes","stdout_truncated":false,"stderr_truncated":false,"error_message":null}`)
	server.queueExecReply(http.StatusOK,
		`{"exit_code":8,"stdout":"partial-out","stderr":"err-bytes","stdout_truncated":true,"stderr_truncated":false,"error_message":null}`)

	box := server.box(t)
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()

	stdoutBoom := errors.New("stdout write failed")
	stderrBoom := errors.New("stderr write failed")

	var stderrBuf bytes.Buffer
	cmd1 := box.Command("sh")
	cmd1.Sync = true
	cmd1.Stdout = syncExecFailWriter{err: stdoutBoom}
	cmd1.Stderr = &stderrBuf
	_, err := cmd1.Exec(ctx)
	if err != stdoutBoom {
		t.Fatalf("stdout write error: got %#v, want exact %#v", err, stdoutBoom)
	}
	if stderrBuf.String() != "diagnostic" {
		t.Fatalf("stderr buffer = %q, want %q even when stdout write failed", stderrBuf.String(), "diagnostic")
	}

	cmd2 := box.Command("sh")
	cmd2.Sync = true
	cmd2.Stdout = syncExecFailWriter{err: stdoutBoom}
	cmd2.Stderr = syncExecFailWriter{err: stderrBoom}
	_, err = cmd2.Exec(ctx)
	if !errors.Is(err, stdoutBoom) || !errors.Is(err, stderrBoom) {
		t.Fatalf("both writers failed: got %v, want errors matching both %v and %v", err, stdoutBoom, stderrBoom)
	}

	cmd3 := box.Command("sh")
	cmd3.Sync = true
	cmd3.Stdout = syncExecFailWriter{err: stdoutBoom}
	cmd3.Stderr = syncExecFailWriter{err: stderrBoom}
	err = cmd3.Run(ctx)
	if !errors.Is(err, stdoutBoom) || !errors.Is(err, stderrBoom) {
		t.Fatalf("Run with both writers failed: got %v, want errors matching both %v and %v", err, stdoutBoom, stderrBoom)
	}

	cmd4 := box.Command("sh")
	cmd4.Sync = true
	cmd4.Stderr = syncExecFailWriter{err: stderrBoom}
	out4, err := cmd4.Output(ctx)
	if string(out4) != "partial-out" {
		t.Fatalf("Output with stderr writer failure + stdout truncation bytes = %q, want %q", string(out4), "partial-out")
	}
	if !errors.Is(err, stderrBoom) || !errors.Is(err, ErrOutputTruncated) {
		t.Fatalf("Output with stderr writer failure + stdout truncation: got %v, want both stderrBoom and ErrOutputTruncated", err)
	}
}

func (s *syncExecServer) serveWS(w http.ResponseWriter, r *http.Request) {
	key := r.Header.Get("Sec-WebSocket-Key")
	sum := sha1.Sum([]byte(key + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"))
	accept := base64.StdEncoding.EncodeToString(sum[:])

	hj, ok := w.(http.Hijacker)
	if !ok {
		http.Error(w, "hijack unsupported", http.StatusInternalServerError)
		return
	}
	conn, buf, err := hj.Hijack()
	if err != nil {
		return
	}
	defer conn.Close()

	_, _ = io.WriteString(buf,
		"HTTP/1.1 101 Switching Protocols\r\n"+
			"Upgrade: websocket\r\n"+
			"Connection: Upgrade\r\n"+
			"Sec-WebSocket-Accept: "+accept+"\r\n\r\n")
	if err := buf.Flush(); err != nil {
		return
	}
	s.mu.Lock()
	handler := s.wsHandler
	s.mu.Unlock()
	if handler != nil {
		handler(conn)
	}
}

func writeWSFrame(w io.Writer, opcode byte, payload []byte) error {
	if len(payload) >= 126 {
		panic("test helper only supports small WS frames")
	}
	header := [2]byte{0x80 | opcode, byte(len(payload))}
	if _, err := w.Write(header[:]); err != nil {
		return err
	}
	_, err := w.Write(payload)
	return err
}

func TestRestCmdDefaultStreamingRuntimeCloseReturnsErrRuntimeClosed(t *testing.T) {
	server := newSyncExecServer(t, `{"capabilities":{"sync_exec_enabled":true}}`)
	box := server.box(t)
	if err := box.runtime.Close(); err != nil {
		t.Fatalf("Close runtime: %v", err)
	}

	sent := len(server.received())
	res, err := box.Command("echo", "hi").Exec(context.Background())
	if res != nil {
		t.Fatalf("Cmd.Exec(Sync=false) after Runtime.Close: got result %+v, want nil", res)
	}
	if !errors.Is(err, ErrRuntimeClosed) {
		t.Fatalf("Cmd.Exec(Sync=false) after Runtime.Close: got %v, want ErrRuntimeClosed", err)
	}
	if got := len(server.received()); got != sent {
		t.Fatalf("Cmd.Exec(Sync=false) after Runtime.Close sent %d POST /exec request(s)", got-sent)
	}
}

func TestRestCmdDefaultStreamingWriterErrorsBothStreams(t *testing.T) {
	server := newSyncExecServer(t, `{"capabilities":{"sync_exec_enabled":true}}`)
	server.queueExecReply(http.StatusCreated, `{"execution_id":"exec-stream-both-err"}`)
	server.mu.Lock()
	server.wsHandler = func(conn io.ReadWriteCloser) {
		_ = writeWSFrame(conn, 0x02, append([]byte{0x01}, []byte("out-bytes")...))
		_ = writeWSFrame(conn, 0x02, append([]byte{0x02}, []byte("err-bytes")...))
		_ = writeWSFrame(conn, 0x01, []byte(`{"type":"exit","exit_code":0}`))
		_, _ = io.Copy(io.Discard, conn)
	}
	server.mu.Unlock()

	box := server.box(t)
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()

	stdoutBoom := errors.New("streaming stdout write failed")
	stderrBoom := errors.New("streaming stderr write failed")
	cmd := box.Command("sh")
	cmd.Stdout = syncExecFailWriter{err: stdoutBoom}
	cmd.Stderr = syncExecFailWriter{err: stderrBoom}

	res, err := cmd.Exec(ctx)
	if res == nil || res.Stdout != "out-bytes" || res.Stderr != "err-bytes" {
		t.Fatalf("unexpected result: %+v", res)
	}
	if !errors.Is(err, stdoutBoom) || !errors.Is(err, stderrBoom) {
		t.Fatalf("Cmd.Exec(Sync=false) with both writers failing: got %v, want both %v and %v", err, stdoutBoom, stderrBoom)
	}
}
