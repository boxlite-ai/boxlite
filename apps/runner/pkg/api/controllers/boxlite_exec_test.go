package controllers

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"strconv"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	sdkboxlite "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/pkg/boxlite"
	"github.com/gin-gonic/gin"
	"go.opentelemetry.io/otel"
	sdktrace "go.opentelemetry.io/otel/sdk/trace"
	"go.opentelemetry.io/otel/sdk/trace/tracetest"
	"go.opentelemetry.io/otel/trace"
)

// signalCapturingExec is a minimal boxlite.ExecHandle stub that records
// every Signal call so tests can assert the controller plumbed the
// requested value through ExecManager rather than coercing it.
type signalCapturingExec struct {
	signals   []int
	killCount atomic.Int32
	killErr   error
	signalErr error
}

func (e *signalCapturingExec) Signal(_ context.Context, sig int) error {
	e.signals = append(e.signals, sig)
	return e.signalErr
}

func (e *signalCapturingExec) Kill(_ context.Context) error {
	e.killCount.Add(1)
	return e.killErr
}

func (e *signalCapturingExec) ResizeTTY(_ context.Context, _, _ int) error { return nil }
func (e *signalCapturingExec) Close() error                                { return nil }
func (e *signalCapturingExec) Wait(_ context.Context) (int, error)         { return 0, nil }

// withFreshExecManager swaps in an empty ExecManager for the duration of a
// test so handlers operate on a known registry. Returns a teardown that
// restores the original singleton.
func withFreshExecManager(t *testing.T) *boxlite.ExecManager {
	t.Helper()
	original := execManager
	fresh := boxlite.NewExecManager()
	execManager = fresh
	t.Cleanup(func() {
		execManager = original
		fresh.Stop()
	})
	return fresh
}

// runHandler routes the request through a real gin engine so middleware
// finalizers fire — notably, ctx.Status on its own doesn't flush
// WriteHeader, so a synthetic *gin.Context can't observe a 204. The router
// path mirrors production registration in server.go.
func runHandler(method, path, target string, body io.Reader, handler gin.HandlerFunc) *httptest.ResponseRecorder {
	gin.SetMode(gin.TestMode)
	router := gin.New()
	router.Handle(method, path, handler)
	req := httptest.NewRequest(method, target, body)
	if body != nil {
		req.Header.Set("Content-Type", "application/json")
	}
	w := httptest.NewRecorder()
	router.ServeHTTP(w, req)
	return w
}

// seedManagedExec inserts a ManagedExec into the manager's registry with
// the supplied stub exec handle and returns the inserted struct so tests
// can flip its Done/ExitCode/Err fields to drive the running -> exited
// transition.
func seedManagedExec(mgr *boxlite.ExecManager, id string, handle boxlite.ExecHandle) *boxlite.ManagedExec {
	return seedManagedExecForBox(mgr, id, "box", handle)
}

func seedManagedExecForBox(mgr *boxlite.ExecManager, id, boxID string, handle boxlite.ExecHandle) *boxlite.ManagedExec {
	exec := &boxlite.ManagedExec{
		ID:    id,
		BoxID: boxID,
		Done:  make(chan struct{}),
	}
	exec.SetExecHandle(handle)
	mgr.Register(id, exec)
	return exec
}

func TestResolveManagedExecutionAttachReusesLiveExecutionWithoutBoxLookup(t *testing.T) {
	mgr := withFreshExecManager(t)
	execution := seedManagedExec(mgr, "exec-live", &signalCapturingExec{})
	lookups := 0
	previous := getExecutionBox
	getExecutionBox = func(_ *gin.Context, _ string) (*sdkboxlite.Box, error) {
		lookups++
		return nil, errors.New("live attach must not resolve the box")
	}
	t.Cleanup(func() { getExecutionBox = previous })

	ctx, _ := gin.CreateTestContext(httptest.NewRecorder())
	ctx.Request = httptest.NewRequest(http.MethodGet, "/attach", nil)
	got, err := resolveManagedExecution(ctx, "box", "exec-live", true)
	if err != nil || got != execution {
		t.Fatalf("expected the live execution, got=%p err=%v", got, err)
	}
	if lookups != 0 {
		t.Fatalf("live attach performed %d box lookups", lookups)
	}

	if _, err = resolveManagedExecution(ctx, "other-box", "exec-live", true); !errors.Is(err, boxlite.ErrBoxMismatch) {
		t.Fatalf("box mismatch must be preserved, got %v", err)
	}
	if lookups != 0 {
		t.Fatalf("box mismatch performed %d box lookups", lookups)
	}
}

// Phase 2.1: GET /executions/{id} reports running, then exited+exit_code
// after Done fires, with no other state surgery.
func TestBoxliteGetExecutionReturnsRunningThenExited(t *testing.T) {
	mgr := withFreshExecManager(t)
	exec := seedManagedExec(mgr, "exec-1", &signalCapturingExec{})

	w := runHandler(http.MethodGet,
		"/v1/boxes/:boxId/executions/:execId",
		"/v1/boxes/box/executions/exec-1",
		nil, BoxliteGetExecution)

	if w.Code != http.StatusOK {
		t.Fatalf("running: expected 200, got %d body=%s", w.Code, w.Body.String())
	}
	var info ExecutionInfoResponse
	if err := json.Unmarshal(w.Body.Bytes(), &info); err != nil {
		t.Fatalf("running: unmarshal failed: %v body=%s", err, w.Body.String())
	}
	if info.Status != "running" {
		t.Fatalf("running: expected status=running, got %+v", info)
	}
	if info.ExitCode != nil {
		t.Fatalf("running: expected exit_code omitted, got %+v", info)
	}

	exec.ExitCode = 42
	close(exec.Done)

	w2 := runHandler(http.MethodGet,
		"/v1/boxes/:boxId/executions/:execId",
		"/v1/boxes/box/executions/exec-1",
		nil, BoxliteGetExecution)

	if w2.Code != http.StatusOK {
		t.Fatalf("exited: expected 200, got %d body=%s", w2.Code, w2.Body.String())
	}
	var info2 ExecutionInfoResponse
	if err := json.Unmarshal(w2.Body.Bytes(), &info2); err != nil {
		t.Fatalf("exited: unmarshal failed: %v body=%s", err, w2.Body.String())
	}
	if info2.Status != "completed" {
		t.Fatalf("exited: expected status=completed, got %+v", info2)
	}
	if info2.ExitCode == nil || *info2.ExitCode != 42 {
		t.Fatalf("exited: expected exit_code=42, got %+v", info2)
	}
}

// Phase 2.1: missing exec id returns 404 instead of 200/empty body.
func TestBoxliteGetExecutionNotFound(t *testing.T) {
	withFreshExecManager(t)
	previous := getExecutionBox
	getExecutionBox = func(_ *gin.Context, _ string) (*sdkboxlite.Box, error) {
		return nil, &sdkboxlite.Error{Code: sdkboxlite.ErrNotFound, Message: "box not found"}
	}
	defer func() { getExecutionBox = previous }()

	w := runHandler(http.MethodGet,
		"/v1/boxes/:boxId/executions/:execId",
		"/v1/boxes/box/executions/nope",
		nil, BoxliteGetExecution)

	if w.Code != http.StatusNotFound {
		t.Fatalf("expected 404, got %d body=%s", w.Code, w.Body.String())
	}
}

// Phase 2.3: SIGKILL (9) and STOP/CONT variants must be rejected with 400
// while a whitelisted signal (15) succeeds with 204.
func TestBoxliteExecSignalRejectsKILL(t *testing.T) {
	mgr := withFreshExecManager(t)
	stub := &signalCapturingExec{}
	seedManagedExec(mgr, "exec-2", stub)

	rejected := []int{9, 17, 18, 19, 23}
	for _, sig := range rejected {
		body := strings.NewReader(`{"signal":` + strconv.Itoa(sig) + `}`)
		w := runHandler(http.MethodPost,
			"/v1/boxes/:boxId/executions/:execId/signal",
			"/v1/boxes/box/executions/exec-2/signal",
			body, BoxliteExecSignal)
		if w.Code != http.StatusBadRequest {
			t.Fatalf("signal %d: expected 400, got %d body=%s", sig, w.Code, w.Body.String())
		}
	}

	if len(stub.signals) != 0 {
		t.Fatalf("rejected signals must not reach the SDK; saw %v", stub.signals)
	}

	// Whitelisted signal goes through.
	w := runHandler(http.MethodPost,
		"/v1/boxes/:boxId/executions/:execId/signal",
		"/v1/boxes/box/executions/exec-2/signal",
		strings.NewReader(`{"signal":15}`), BoxliteExecSignal)
	if w.Code != http.StatusNoContent {
		t.Fatalf("SIGTERM: expected 204, got %d body=%s", w.Code, w.Body.String())
	}
	if len(stub.signals) != 1 || stub.signals[0] != 15 {
		t.Fatalf("SIGTERM: expected signal=15 forwarded, got %v", stub.signals)
	}
	if stub.killCount.Load() != 0 {
		t.Fatalf("SIGTERM must not be coerced to Kill(); kill count=%d", stub.killCount.Load())
	}
}

// Phase 2.3: the controller must bind the request body and pass the integer
// signal value through to ExecManager.Signal — the original bug was a no-op
// body-binding that fed every request to Kill().
func TestBoxliteExecSignalForwardsValueToExecManager(t *testing.T) {
	mgr := withFreshExecManager(t)
	stub := &signalCapturingExec{}
	seedManagedExec(mgr, "exec-3", stub)

	for _, sig := range []int{1, 2, 3, 6, 10, 12, 15, 28} {
		w := runHandler(http.MethodPost,
			"/v1/boxes/:boxId/executions/:execId/signal",
			"/v1/boxes/box/executions/exec-3/signal",
			strings.NewReader(`{"signal":`+strconv.Itoa(sig)+`}`),
			BoxliteExecSignal)
		if w.Code != http.StatusNoContent {
			t.Fatalf("signal %d: expected 204, got %d body=%s", sig, w.Code, w.Body.String())
		}
	}

	if len(stub.signals) != 8 {
		t.Fatalf("expected 8 signals plumbed through, got %d: %v", len(stub.signals), stub.signals)
	}
	expected := []int{1, 2, 3, 6, 10, 12, 15, 28}
	for i, sig := range expected {
		if stub.signals[i] != sig {
			t.Fatalf("at index %d: expected %d, got %d (full list: %v)", i, sig, stub.signals[i], stub.signals)
		}
	}
	if stub.killCount.Load() != 0 {
		t.Fatalf("Signal handler must never call Kill(); kill count=%d", stub.killCount.Load())
	}
}

// Finding 3 reproducer: cross-box access must be rejected. An execution
// seeded under box "box-A" must not be accessible via box "box-B".
func TestBoxliteExecCrossBoxAccess(t *testing.T) {
	mgr := withFreshExecManager(t)
	stub := &signalCapturingExec{}
	seedManagedExecForBox(mgr, "exec-xbox", "box-A", stub)

	// GET status via wrong box
	w := runHandler(http.MethodGet,
		"/v1/boxes/:boxId/executions/:execId",
		"/v1/boxes/box-B/executions/exec-xbox",
		nil, BoxliteGetExecution)
	if w.Code != http.StatusNotFound {
		t.Fatalf("cross-box GET: expected 404, got %d body=%s", w.Code, w.Body.String())
	}

	// Signal via wrong box
	w = runHandler(http.MethodPost,
		"/v1/boxes/:boxId/executions/:execId/signal",
		"/v1/boxes/box-B/executions/exec-xbox/signal",
		strings.NewReader(`{"signal":15}`), BoxliteExecSignal)
	if w.Code != http.StatusNotFound {
		t.Fatalf("cross-box Signal: expected 404, got %d body=%s", w.Code, w.Body.String())
	}

	// Kill via wrong box
	w = runHandler(http.MethodDelete,
		"/v1/boxes/:boxId/executions/:execId",
		"/v1/boxes/box-B/executions/exec-xbox",
		nil, BoxliteExecKill)
	if w.Code != http.StatusNotFound {
		t.Fatalf("cross-box Kill: expected 404, got %d body=%s", w.Code, w.Body.String())
	}

	// Resize via wrong box
	w = runHandler(http.MethodPost,
		"/v1/boxes/:boxId/executions/:execId/resize",
		"/v1/boxes/box-B/executions/exec-xbox/resize",
		strings.NewReader(`{"rows":24,"cols":80}`), BoxliteExecResize)
	if w.Code != http.StatusNotFound {
		t.Fatalf("cross-box Resize: expected 404, got %d body=%s", w.Code, w.Body.String())
	}

	// Correct box should succeed
	w = runHandler(http.MethodGet,
		"/v1/boxes/:boxId/executions/:execId",
		"/v1/boxes/box-A/executions/exec-xbox",
		nil, BoxliteGetExecution)
	if w.Code != http.StatusOK {
		t.Fatalf("same-box GET: expected 200, got %d body=%s", w.Code, w.Body.String())
	}
}

// Finding 5 reproducer: signal/resize during reaping must return 409.
func TestBoxliteExecSignalDuringReaping(t *testing.T) {
	mgr := withFreshExecManager(t)
	stub := &signalCapturingExec{}
	exec := seedManagedExec(mgr, "exec-reap", stub)

	// Simulate reaper starting kill
	exec.ReapingKill = true

	w := runHandler(http.MethodPost,
		"/v1/boxes/:boxId/executions/:execId/signal",
		"/v1/boxes/box/executions/exec-reap/signal",
		strings.NewReader(`{"signal":15}`), BoxliteExecSignal)
	if w.Code != http.StatusConflict {
		t.Fatalf("signal during reaping: expected 409, got %d body=%s", w.Code, w.Body.String())
	}
}

// Finding 10 reproducer: closed exec signal returns 409, not 404.
func TestBoxliteExecSignalClosedReturns409(t *testing.T) {
	mgr := withFreshExecManager(t)
	stub := &signalCapturingExec{}
	exec := seedManagedExec(mgr, "exec-closed", stub)
	close(exec.Done)

	w := runHandler(http.MethodPost,
		"/v1/boxes/:boxId/executions/:execId/signal",
		"/v1/boxes/box/executions/exec-closed/signal",
		strings.NewReader(`{"signal":15}`), BoxliteExecSignal)
	// Should be 409 (closed/conflict), not 404
	if w.Code != http.StatusConflict {
		t.Fatalf("signal on closed exec: expected 409, got %d body=%s", w.Code, w.Body.String())
	}
}

// The status mapping is the runner's half of the #2116 contract: an unknown
// exec user must reach the caller as 400 (the REST client maps it back to
// InvalidArgument), and a %w-wrapped SDK error must still classify — the
// exec manager wraps every start failure before it gets here.
func TestExecStartStatus(t *testing.T) {
	wrap := func(err error) error {
		return fmt.Errorf("failed to start execution: %w", err)
	}
	cases := []struct {
		name string
		err  error
		want int
	}{
		{"stopped", wrap(&sdkboxlite.Error{Code: sdkboxlite.ErrStopped, Message: "stopped"}), http.StatusConflict},
		{"invalid state", wrap(&sdkboxlite.Error{Code: sdkboxlite.ErrInvalidState, Message: "bad state"}), http.StatusConflict},
		{"invalid argument", wrap(&sdkboxlite.Error{Code: sdkboxlite.ErrInvalidArgument, Message: "User 'x' not found"}), http.StatusBadRequest},
		{"plain invalid argument", &sdkboxlite.Error{Code: sdkboxlite.ErrInvalidArgument, Message: "User 'x' not found"}, http.StatusBadRequest},
		{"runner fault", wrap(errors.New("seccomp failed")), http.StatusInternalServerError},
	}
	for _, tc := range cases {
		if got := execStartStatus(tc.err); got != tc.want {
			t.Errorf("%s: execStartStatus() = %d, want %d", tc.name, got, tc.want)
		}
	}
}

// ExecRequest.user must survive the wire-to-options translation: dropping
// it here is how #2116 lost the field on the hosted path in the first place.
func TestStartOptionsFrom(t *testing.T) {
	timeout := 30.5
	workdir := "/app"
	got := startOptionsFrom(ExecRequest{
		Command:        "python3",
		Args:           []string{"-c", "print(1)"},
		Env:            map[string]string{"K": "V"},
		TimeoutSeconds: &timeout,
		WorkingDir:     &workdir,
		TTY:            true,
		User:           "1000:1000",
	})
	if got.Command != "python3" || len(got.Args) != 2 || got.Args[1] != "print(1)" {
		t.Errorf("command/args mismatch: %+v", got)
	}
	if got.Env["K"] != "V" {
		t.Errorf("Env = %v", got.Env)
	}
	if !got.TTY {
		t.Error("TTY should be true")
	}
	if got.User != "1000:1000" {
		t.Errorf("User = %q, want %q", got.User, "1000:1000")
	}
	if got.WorkingDir != "/app" {
		t.Errorf("WorkingDir = %q, want /app", got.WorkingDir)
	}
	if got.Timeout != 30500*time.Millisecond {
		t.Errorf("Timeout = %v, want 30.5s", got.Timeout)
	}

	empty := startOptionsFrom(ExecRequest{})
	if empty.User != "" || empty.WorkingDir != "" || empty.Timeout != 0 {
		t.Errorf("empty request should carry zero values: %+v", empty)
	}
}

type testErrorEnvelope struct {
	Error struct {
		Message string `json:"message"`
		Type    string `json:"type"`
		Code    string `json:"code"`
	} `json:"error"`
}

func withSyncExecTestStubs(
	t *testing.T,
	getBox func(ctx *gin.Context, boxID string) (*sdkboxlite.Box, error),
	runCmd func(ctx context.Context, cmd *sdkboxlite.Cmd) (*sdkboxlite.ExecResult, error),
	startAsync func(ctx *gin.Context, boxID string, opts boxlite.StartOptions) (string, int, error),
) {
	t.Helper()
	origGetBox := getExecutionBox
	origRunCmd := runSyncCmd
	origStartAsync := startAsyncExec
	if getBox != nil {
		getExecutionBox = getBox
	}
	if runCmd != nil {
		runSyncCmd = runCmd
	}
	if startAsync != nil {
		startAsyncExec = startAsync
	}
	t.Cleanup(func() {
		getExecutionBox = origGetBox
		runSyncCmd = origRunCmd
		startAsyncExec = origStartAsync
	})
}

func runExecRequest(t *testing.T, reqCtx context.Context, body string) *httptest.ResponseRecorder {
	t.Helper()
	gin.SetMode(gin.TestMode)
	router := gin.New()
	router.Handle(http.MethodPost, "/v1/boxes/:boxId/exec", BoxliteExec)
	req := httptest.NewRequest(http.MethodPost, "/v1/boxes/box-1/exec", strings.NewReader(body))
	if reqCtx != nil {
		req = req.WithContext(reqCtx)
	}
	req.Header.Set("Content-Type", "application/json")
	w := httptest.NewRecorder()
	router.ServeHTTP(w, req)
	return w
}

func assertErrorEnvelope(t *testing.T, w *httptest.ResponseRecorder, wantStatus int, wantType, wantCode string) {
	t.Helper()
	if w.Code != wantStatus {
		t.Fatalf("expected status %d, got %d body=%s", wantStatus, w.Code, w.Body.String())
	}
	var env testErrorEnvelope
	if err := json.Unmarshal(w.Body.Bytes(), &env); err != nil {
		t.Fatalf("unmarshal error envelope: %v body=%s", err, w.Body.String())
	}
	if env.Error.Type != wantType || env.Error.Code != wantCode || env.Error.Message == "" {
		t.Fatalf("unexpected error envelope: %+v (want type=%q code=%q)", env.Error, wantType, wantCode)
	}
}

func TestBoxliteExecAsyncDefaultAndFalse(t *testing.T) {
	var syncCalled atomic.Bool
	var asyncCalls atomic.Int32
	withSyncExecTestStubs(t,
		nil,
		func(_ context.Context, _ *sdkboxlite.Cmd) (*sdkboxlite.ExecResult, error) {
			syncCalled.Store(true)
			return nil, errors.New("unexpected sync call")
		},
		func(_ *gin.Context, boxID string, opts boxlite.StartOptions) (string, int, error) {
			asyncCalls.Add(1)
			if boxID != "box-1" || opts.Command != "echo" {
				return "", http.StatusInternalServerError, fmt.Errorf("unexpected args: boxID=%s opts=%+v", boxID, opts)
			}
			return "exec-async-1", http.StatusCreated, nil
		},
	)

	for _, body := range []string{
		`{"command":"echo","args":["hi"]}`,
		`{"command":"echo","args":["hi"],"sync":false}`,
	} {
		w := runExecRequest(t, nil, body)
		if w.Code != http.StatusCreated {
			t.Fatalf("body=%s: expected 201, got %d body=%s", body, w.Code, w.Body.String())
		}
		var resp ExecResponse
		if err := json.Unmarshal(w.Body.Bytes(), &resp); err != nil {
			t.Fatalf("unmarshal ExecResponse: %v", err)
		}
		if resp.ExecutionID != "exec-async-1" {
			t.Fatalf("expected execution_id=exec-async-1, got %+v", resp)
		}
	}
	if syncCalled.Load() {
		t.Fatal("async request must not invoke sync path")
	}
	if asyncCalls.Load() != 2 {
		t.Fatalf("expected 2 async calls, got %d", asyncCalls.Load())
	}
}

func TestBoxliteExecSyncSuccessZeroExit(t *testing.T) {
	var asyncCalled atomic.Bool
	withSyncExecTestStubs(t,
		func(_ *gin.Context, _ string) (*sdkboxlite.Box, error) {
			return &sdkboxlite.Box{}, nil
		},
		func(_ context.Context, cmd *sdkboxlite.Cmd) (*sdkboxlite.ExecResult, error) {
			if !cmd.Sync || cmd.Timeout != 30*time.Second || cmd.MaxOutputBytes != 1048576 {
				t.Fatalf("unexpected defaults: Sync=%v Timeout=%v MaxOutputBytes=%d", cmd.Sync, cmd.Timeout, cmd.MaxOutputBytes)
			}
			return &sdkboxlite.ExecResult{
				ExitCode: 0,
				Stdout:   "hello\n",
				Stderr:   "",
			}, nil
		},
		func(_ *gin.Context, _ string, _ boxlite.StartOptions) (string, int, error) {
			asyncCalled.Store(true)
			return "", http.StatusInternalServerError, errors.New("unexpected async call")
		},
	)

	w := runExecRequest(t, nil, `{"command":"echo","args":["hello"],"sync":true}`)
	if w.Code != http.StatusOK {
		t.Fatalf("expected 200, got %d body=%s", w.Code, w.Body.String())
	}
	if asyncCalled.Load() {
		t.Fatal("sync request must not invoke ExecManager.Start")
	}

	var raw map[string]any
	if err := json.Unmarshal(w.Body.Bytes(), &raw); err != nil {
		t.Fatalf("unmarshal raw JSON: %v", err)
	}
	if _, hasErrMsg := raw["error_message"]; hasErrMsg {
		t.Fatalf("error_message should be omitted when empty, got %v", raw)
	}

	var resp SyncExecResponse
	if err := json.Unmarshal(w.Body.Bytes(), &resp); err != nil {
		t.Fatalf("unmarshal SyncExecResponse: %v", err)
	}
	if resp.ExitCode != 0 || resp.Stdout != "hello\n" || resp.Stderr != "" ||
		resp.StdoutTruncated || resp.StderrTruncated || resp.ErrorMessage != nil {
		t.Fatalf("unexpected SyncExecResponse: %+v", resp)
	}
}

func TestBoxliteExecSyncNonZeroAndSignalExit(t *testing.T) {
	cases := []struct {
		name string
		res  *sdkboxlite.ExecResult
	}{
		{
			name: "exit 42",
			res: &sdkboxlite.ExecResult{
				ExitCode: 42,
				Stdout:   "out",
				Stderr:   "err",
			},
		},
		{
			name: "signal -9",
			res: &sdkboxlite.ExecResult{
				ExitCode:     -9,
				Stderr:       "killed",
				ErrorMessage: "terminated by signal 9",
			},
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			withSyncExecTestStubs(t,
				func(_ *gin.Context, _ string) (*sdkboxlite.Box, error) {
					return &sdkboxlite.Box{}, nil
				},
				func(_ context.Context, _ *sdkboxlite.Cmd) (*sdkboxlite.ExecResult, error) {
					return tc.res, nil
				},
				nil,
			)
			w := runExecRequest(t, nil, `{"command":"sh","sync":true}`)
			if w.Code != http.StatusOK {
				t.Fatalf("expected 200, got %d body=%s", w.Code, w.Body.String())
			}
			var resp SyncExecResponse
			if err := json.Unmarshal(w.Body.Bytes(), &resp); err != nil {
				t.Fatalf("unmarshal SyncExecResponse: %v", err)
			}
			if resp.ExitCode != tc.res.ExitCode || resp.Stdout != tc.res.Stdout || resp.Stderr != tc.res.Stderr {
				t.Fatalf("unexpected response: %+v", resp)
			}
			if tc.res.ErrorMessage == "" && resp.ErrorMessage != nil {
				t.Fatalf("expected nil ErrorMessage, got %q", *resp.ErrorMessage)
			}
			if tc.res.ErrorMessage != "" && (resp.ErrorMessage == nil || *resp.ErrorMessage != tc.res.ErrorMessage) {
				t.Fatalf("expected ErrorMessage=%q, got %v", tc.res.ErrorMessage, resp.ErrorMessage)
			}
		})
	}
}

func TestBoxliteExecSyncValidationErrors(t *testing.T) {
	var sdkCalled atomic.Bool
	withSyncExecTestStubs(t,
		func(_ *gin.Context, _ string) (*sdkboxlite.Box, error) {
			sdkCalled.Store(true)
			return &sdkboxlite.Box{}, nil
		},
		func(_ context.Context, _ *sdkboxlite.Cmd) (*sdkboxlite.ExecResult, error) {
			sdkCalled.Store(true)
			return nil, errors.New("should not be called")
		},
		nil,
	)

	invalidPayloads := []struct {
		name string
		body string
	}{
		{"empty command", `{"command":"","sync":true}`},
		{"tty true", `{"command":"sh","sync":true,"tty":true}`},
		{"stdin non-nil", `{"command":"cat","sync":true,"stdin":"hello"}`},
		{"stdin empty string", `{"command":"cat","sync":true,"stdin":""}`},
		{"timeout zero", `{"command":"echo","sync":true,"timeout_seconds":0}`},
		{"timeout negative", `{"command":"echo","sync":true,"timeout_seconds":-1}`},
		{"timeout below min", `{"command":"echo","sync":true,"timeout_seconds":0.05}`},
		{"timeout above max", `{"command":"echo","sync":true,"timeout_seconds":300.1}`},
		{"max_output_bytes zero", `{"command":"echo","sync":true,"max_output_bytes":0}`},
		{"max_output_bytes negative", `{"command":"echo","sync":true,"max_output_bytes":-1}`},
		{"max_output_bytes below min", `{"command":"echo","sync":true,"max_output_bytes":1023}`},
		{"max_output_bytes above max", `{"command":"echo","sync":true,"max_output_bytes":10485761}`},
		{"invalid JSON type for timeout_seconds", `{"command":"echo","sync":true,"timeout_seconds":true}`},
	}

	for _, tc := range invalidPayloads {
		t.Run(tc.name, func(t *testing.T) {
			w := runExecRequest(t, nil, tc.body)
			assertErrorEnvelope(t, w, http.StatusBadRequest, "InvalidArgumentError", "invalid_argument")
		})
	}
	if sdkCalled.Load() {
		t.Fatal("invalid sync requests must fail before calling SDK")
	}
}

func TestBoxliteExecSyncBoundaryAndFieldPropagation(t *testing.T) {
	cases := []struct {
		name        string
		body        string
		wantTimeout time.Duration
		wantMaxOut  int
	}{
		{
			name:        "min bounds with env workdir user args",
			body:        `{"command":"python3","args":["-c","print(1)"],"env":{"K":"V"},"working_dir":"/app","user":"1000:1000","timeout_seconds":0.1,"max_output_bytes":1024,"sync":true}`,
			wantTimeout: 100 * time.Millisecond,
			wantMaxOut:  1024,
		},
		{
			name:        "max bounds",
			body:        `{"command":"python3","args":["-V"],"timeout_seconds":300,"max_output_bytes":10485760,"sync":true}`,
			wantTimeout: 300 * time.Second,
			wantMaxOut:  10485760,
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			var captured *sdkboxlite.Cmd
			withSyncExecTestStubs(t,
				func(_ *gin.Context, _ string) (*sdkboxlite.Box, error) {
					return &sdkboxlite.Box{}, nil
				},
				func(_ context.Context, cmd *sdkboxlite.Cmd) (*sdkboxlite.ExecResult, error) {
					captured = cmd
					return &sdkboxlite.ExecResult{ExitCode: 0}, nil
				},
				nil,
			)
			w := runExecRequest(t, nil, tc.body)
			if w.Code != http.StatusOK {
				t.Fatalf("expected 200, got %d body=%s", w.Code, w.Body.String())
			}
			if captured == nil {
				t.Fatal("expected Cmd to be passed to runSyncCmd")
			}
			if !captured.Sync || captured.Path != "python3" || len(captured.Args) == 0 {
				t.Fatalf("unexpected Cmd basics: %+v", captured)
			}
			if captured.Timeout != tc.wantTimeout {
				t.Fatalf("Timeout = %v, want %v", captured.Timeout, tc.wantTimeout)
			}
			if captured.MaxOutputBytes != tc.wantMaxOut {
				t.Fatalf("MaxOutputBytes = %d, want %d", captured.MaxOutputBytes, tc.wantMaxOut)
			}
			if tc.name == "min bounds with env workdir user args" {
				if captured.Env["K"] != "V" || captured.Dir != "/app" || captured.User != "1000:1000" {
					t.Fatalf("unexpected env/dir/user: env=%v dir=%q user=%q", captured.Env, captured.Dir, captured.User)
				}
				if len(captured.Args) != 2 || captured.Args[0] != "-c" || captured.Args[1] != "print(1)" {
					t.Fatalf("unexpected args: %v", captured.Args)
				}
			}
		})
	}
}

func TestBoxliteExecSyncTruncationFlags(t *testing.T) {
	cases := []struct {
		name       string
		wantStdout bool
		wantStderr bool
	}{
		{name: "both truncated", wantStdout: true, wantStderr: true},
		{name: "stdout only truncated", wantStdout: true, wantStderr: false},
		{name: "stderr only truncated", wantStdout: false, wantStderr: true},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			withSyncExecTestStubs(t,
				func(_ *gin.Context, _ string) (*sdkboxlite.Box, error) {
					return &sdkboxlite.Box{}, nil
				},
				func(_ context.Context, _ *sdkboxlite.Cmd) (*sdkboxlite.ExecResult, error) {
					return &sdkboxlite.ExecResult{
						ExitCode:        0,
						Stdout:          "partial-out",
						Stderr:          "partial-err",
						StdoutTruncated: tc.wantStdout,
						StderrTruncated: tc.wantStderr,
					}, nil
				},
				nil,
			)

			w := runExecRequest(t, nil, `{"command":"yes","sync":true}`)
			if w.Code != http.StatusOK {
				t.Fatalf("expected 200, got %d body=%s", w.Code, w.Body.String())
			}
			var resp SyncExecResponse
			if err := json.Unmarshal(w.Body.Bytes(), &resp); err != nil {
				t.Fatalf("unmarshal SyncExecResponse: %v", err)
			}
			if resp.StdoutTruncated != tc.wantStdout || resp.StderrTruncated != tc.wantStderr {
				t.Fatalf("unexpected truncation flags: got (%v, %v), want (%v, %v)",
					resp.StdoutTruncated, resp.StderrTruncated, tc.wantStdout, tc.wantStderr)
			}
		})
	}
}

func TestBoxliteExecSyncGetBoxErrors(t *testing.T) {
	cases := []struct {
		name       string
		err        error
		wantStatus int
		wantType   string
		wantCode   string
	}{
		{
			name:       "wrapped ErrNotFound",
			err:        fmt.Errorf("lookup box: %w", &sdkboxlite.Error{Code: sdkboxlite.ErrNotFound, Message: "box not found"}),
			wantStatus: http.StatusNotFound,
			wantType:   "NotFoundError",
			wantCode:   "not_found",
		},
		{
			name:       "ErrInternal containing execution timed out must not return 408",
			err:        &sdkboxlite.Error{Code: sdkboxlite.ErrInternal, Message: "internal error: execution timed out"},
			wantStatus: http.StatusInternalServerError,
			wantType:   "InternalError",
			wantCode:   "internal",
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			withSyncExecTestStubs(t,
				func(_ *gin.Context, _ string) (*sdkboxlite.Box, error) {
					return nil, tc.err
				},
				nil,
				nil,
			)
			w := runExecRequest(t, nil, `{"command":"echo","sync":true}`)
			assertErrorEnvelope(t, w, tc.wantStatus, tc.wantType, tc.wantCode)
		})
	}
}

func TestBoxliteExecSyncTimeoutReturns408(t *testing.T) {
	cases := []struct {
		name string
		err  error
	}{
		{
			name: "FFI ErrInternal execution timed out",
			err:  &sdkboxlite.Error{Code: sdkboxlite.ErrInternal, Message: "internal error: execution timed out"},
		},
		{
			name: "context.DeadlineExceeded",
			err:  context.DeadlineExceeded,
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			withSyncExecTestStubs(t,
				func(_ *gin.Context, _ string) (*sdkboxlite.Box, error) {
					return &sdkboxlite.Box{}, nil
				},
				func(_ context.Context, _ *sdkboxlite.Cmd) (*sdkboxlite.ExecResult, error) {
					return nil, tc.err
				},
				nil,
			)

			w := runExecRequest(t, nil, `{"command":"sleep","args":["60"],"sync":true}`)
			assertErrorEnvelope(t, w, http.StatusRequestTimeout, "TimeoutError", "timeout")
		})
	}
}

func TestBoxliteExecSyncNonTimeoutInternalReturns500(t *testing.T) {
	withSyncExecTestStubs(t,
		func(_ *gin.Context, _ string) (*sdkboxlite.Box, error) {
			return &sdkboxlite.Box{}, nil
		},
		func(_ context.Context, _ *sdkboxlite.Cmd) (*sdkboxlite.ExecResult, error) {
			return nil, &sdkboxlite.Error{Code: sdkboxlite.ErrInternal, Message: "internal error: I/O error: timed out"}
		},
		nil,
	)

	w := runExecRequest(t, nil, `{"command":"echo","sync":true}`)
	assertErrorEnvelope(t, w, http.StatusInternalServerError, "InternalError", "internal")
}

func TestBoxliteExecSyncClientDisconnect(t *testing.T) {
	reqCtx, cancel := context.WithCancel(context.Background())
	withSyncExecTestStubs(t,
		func(_ *gin.Context, _ string) (*sdkboxlite.Box, error) {
			return &sdkboxlite.Box{}, nil
		},
		func(ctx context.Context, _ *sdkboxlite.Cmd) (*sdkboxlite.ExecResult, error) {
			cancel()
			return nil, ctx.Err()
		},
		nil,
	)

	w := runExecRequest(t, reqCtx, `{"command":"sleep","args":["10"],"sync":true}`)
	if w.Code == http.StatusRequestTimeout || w.Code == http.StatusInternalServerError {
		t.Fatalf("client disconnect must not write 408 or 500, got %d body=%s", w.Code, w.Body.String())
	}
	if w.Body.Len() != 0 {
		t.Fatalf("client disconnect must not write response body, got %q", w.Body.String())
	}
}

func TestBoxliteExecSyncSDKErrorMapping(t *testing.T) {
	cases := []struct {
		name       string
		err        error
		wantStatus int
		wantType   string
		wantCode   string
	}{
		{
			name:       "ErrStopped",
			err:        &sdkboxlite.Error{Code: sdkboxlite.ErrStopped, Message: "box stopped"},
			wantStatus: http.StatusConflict,
			wantType:   "StoppedError",
			wantCode:   "stopped",
		},
		{
			name:       "ErrInvalidState",
			err:        &sdkboxlite.Error{Code: sdkboxlite.ErrInvalidState, Message: "box is not running"},
			wantStatus: http.StatusConflict,
			wantType:   "InvalidStateError",
			wantCode:   "invalid_state",
		},
		{
			name:       "ErrRpc",
			err:        &sdkboxlite.Error{Code: sdkboxlite.ErrRpc, Message: "guest rpc failed"},
			wantStatus: http.StatusServiceUnavailable,
			wantType:   "UpstreamUnavailableError",
			wantCode:   "upstream_unavailable",
		},
		{
			name:       "ErrInvalidArgument",
			err:        &sdkboxlite.Error{Code: sdkboxlite.ErrInvalidArgument, Message: "command contains NUL byte"},
			wantStatus: http.StatusBadRequest,
			wantType:   "InvalidArgumentError",
			wantCode:   "invalid_argument",
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			withSyncExecTestStubs(t,
				func(_ *gin.Context, _ string) (*sdkboxlite.Box, error) {
					return &sdkboxlite.Box{}, nil
				},
				func(_ context.Context, _ *sdkboxlite.Cmd) (*sdkboxlite.ExecResult, error) {
					return nil, tc.err
				},
				nil,
			)
			w := runExecRequest(t, nil, `{"command":"echo","sync":true}`)
			assertErrorEnvelope(t, w, tc.wantStatus, tc.wantType, tc.wantCode)
		})
	}
}

func TestBoxliteExecSyncTracesNativeExecutionAndResponseWrite(t *testing.T) {
	recorder := tracetest.NewSpanRecorder()
	provider := sdktrace.NewTracerProvider(sdktrace.WithSpanProcessor(recorder))
	previousProvider := otel.GetTracerProvider()
	otel.SetTracerProvider(provider)
	t.Cleanup(func() {
		otel.SetTracerProvider(previousProvider)
		if err := provider.Shutdown(context.Background()); err != nil {
			t.Errorf("shutdown tracer provider: %v", err)
		}
	})

	requestCtx, requestSpan := provider.Tracer("test").Start(context.Background(), "request")
	var activeExecSpanID string
	withSyncExecTestStubs(t,
		func(_ *gin.Context, _ string) (*sdkboxlite.Box, error) {
			return &sdkboxlite.Box{}, nil
		},
		func(ctx context.Context, _ *sdkboxlite.Cmd) (*sdkboxlite.ExecResult, error) {
			activeExecSpanID = trace.SpanFromContext(ctx).SpanContext().SpanID().String()
			return &sdkboxlite.ExecResult{ExitCode: 0, Stdout: "done"}, nil
		},
		nil,
	)

	w := runExecRequest(t, requestCtx, `{"command":"echo","sync":true}`)
	requestSpan.End()
	if w.Code != http.StatusOK {
		t.Fatalf("expected 200, got %d body=%s", w.Code, w.Body.String())
	}

	var execSpan, responseSpan sdktrace.ReadOnlySpan
	for _, span := range recorder.Ended() {
		switch span.Name() {
		case "box.exec.sync":
			execSpan = span
		case "box.exec.sync_response":
			responseSpan = span
		case "box.exec.start_execution", "box.exec.wait":
			t.Fatalf("sync request emitted async span %q", span.Name())
		}
	}
	if execSpan == nil || responseSpan == nil {
		t.Fatalf("missing sync spans: exec=%v response=%v", execSpan != nil, responseSpan != nil)
	}
	if execSpan.Parent().SpanID() != requestSpan.SpanContext().SpanID() ||
		responseSpan.Parent().SpanID() != requestSpan.SpanContext().SpanID() {
		t.Fatalf("sync spans must belong to the HTTP request: exec parent=%s response parent=%s request=%s",
			execSpan.Parent().SpanID(), responseSpan.Parent().SpanID(), requestSpan.SpanContext().SpanID())
	}
	if activeExecSpanID != execSpan.SpanContext().SpanID().String() {
		t.Fatalf("Cmd.Exec context span=%s, ended exec span=%s", activeExecSpanID, execSpan.SpanContext().SpanID())
	}
	if responseSpan.StartTime().Before(execSpan.EndTime()) {
		t.Fatalf("response write started before Cmd.Exec ended: exec end=%s response start=%s", execSpan.EndTime(), responseSpan.StartTime())
	}
}
