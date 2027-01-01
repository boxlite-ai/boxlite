package controllers

import (
	"context"
	"errors"
	"fmt"
	"log/slog"
	"math"
	"net/http"
	"strings"
	"syscall"
	"time"

	sdkboxlite "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/pkg/boxlite"
	"github.com/boxlite-ai/runner/pkg/common"
	"github.com/boxlite-ai/runner/pkg/runner"
	"github.com/gin-gonic/gin"
	"go.opentelemetry.io/otel"
	"go.opentelemetry.io/otel/codes"
)

var execManager = boxlite.NewExecManager()

// lookupRunner is how a handler reaches the runner. A test swaps it to
// drive a refusal through a handler without a live instance.
var lookupRunner = func() (*runner.Runner, error) { return runner.GetInstance(nil) }

var getExecutionBox = func(ctx context.Context, boxID string) (*sdkboxlite.Box, error) {
	r, err := lookupRunner()
	if err != nil {
		return nil, runnerLookupError{err}
	}
	return r.Boxlite.GetBox(ctx, boxID)
}

var runSyncCmd = func(ctx context.Context, cmd *sdkboxlite.Cmd) (*sdkboxlite.ExecResult, error) {
	return cmd.Exec(ctx)
}

var startAsyncExec = func(ctx context.Context, bx *sdkboxlite.Box, boxID string, opts boxlite.StartOptions) (string, error) {
	return execManager.Start(ctx, bx, boxID, opts)
}

var errAssignedBoxMissing = errors.New("assigned box missing from runner")

func lookupExecutionBox(ctx context.Context, boxID string) (*sdkboxlite.Box, error) {
	bx, err := getExecutionBox(ctx, boxID)
	if errors.Is(err, common.ErrBoxMissing) || sdkboxlite.IsNotFound(err) {
		return nil, fmt.Errorf("%w: %w", errAssignedBoxMissing, err)
	}
	return bx, err
}

func resolveManagedExecution(ctx *gin.Context, boxID, execID string, attach bool) (*boxlite.ManagedExec, error) {
	if attach {
		live, ok, err := execManager.AttachLive(execID, boxID)
		if err != nil {
			return nil, err
		}
		if ok {
			return live, nil
		}
	}

	cached, cachedErr := execManager.GetForBox(execID, boxID)
	if cachedErr != nil && !errors.Is(cachedErr, boxlite.ErrExecNotFound) {
		return nil, cachedErr
	}
	if !attach && cached != nil {
		select {
		case <-cached.Done:
		default:
			return cached, nil
		}
	}
	bx, err := lookupExecutionBox(ctx.Request.Context(), boxID)
	if err != nil {
		if !attach && cached != nil {
			return cached, nil
		}
		return nil, err
	}
	if attach {
		return execManager.Attach(ctx.Request.Context(), bx, execID, boxID)
	}
	return execManager.Resolve(ctx.Request.Context(), bx, execID, boxID)
}

func BoxliteListExecutions(ctx *gin.Context) {
	bx, err := lookupExecutionBox(ctx.Request.Context(), ctx.Param("boxId"))
	if err != nil {
		respondExecError(ctx, err)
		return
	}
	entries, err := bx.Executions().List(ctx.Request.Context())
	if err != nil {
		if sdkboxlite.IsInvalidArgument(err) {
			writeExecError(ctx, err, internalSDKError)
			return
		}
		respondExecError(ctx, err)
		return
	}
	ctx.JSON(http.StatusOK, gin.H{"executions": entries})
}

type ExecRequest struct {
	Command        string            `json:"command"`
	Args           []string          `json:"args"`
	Env            map[string]string `json:"env"`
	TimeoutSeconds *float64          `json:"timeout_seconds"`
	WorkingDir     *string           `json:"working_dir"`
	TTY            bool              `json:"tty"`
	User           string            `json:"user"`
	Sync           bool              `json:"sync"`
	MaxOutputBytes *int              `json:"max_output_bytes"`
	Stdin          *string           `json:"stdin"`
}

type ExecResponse struct {
	ExecutionID string `json:"execution_id"`
}

type SyncExecResponse struct {
	ExitCode        int     `json:"exit_code"`
	Stdout          string  `json:"stdout"`
	Stderr          string  `json:"stderr"`
	StdoutTruncated bool    `json:"stdout_truncated"`
	StderrTruncated bool    `json:"stderr_truncated"`
	ErrorMessage    *string `json:"error_message,omitempty"`
}

type SignalRequest struct {
	Signal int `json:"signal"`
}

type ResizeRequest struct {
	Cols uint32 `json:"cols"`
	Rows uint32 `json:"rows"`
}

const (
	defaultSyncTimeoutSeconds = 30.0
	minSyncTimeoutSeconds     = 0.1
	maxSyncTimeoutSeconds     = 300.0
	defaultSyncMaxOutputBytes = 1048576
	minSyncMaxOutputBytes     = 1024
	maxSyncMaxOutputBytes     = 10485760
)

func BoxliteExec(ctx *gin.Context) {
	var req ExecRequest
	if err := ctx.ShouldBindJSON(&req); err != nil {
		logExecStartRefused(ctx.Request.Context(), ctx.Param("boxId"), "decode", http.StatusBadRequest, "invalid_request")
		respondError(ctx, http.StatusBadRequest, fmt.Sprintf("invalid request: %s", err), "InvalidArgumentError", "invalid_argument")
		return
	}

	if req.Sync {
		boxliteExecSync(ctx, req)
		return
	}

	boxID := ctx.Param("boxId")
	bx, err := lookupExecutionBox(ctx.Request.Context(), boxID)
	if err != nil {
		class := classifyExecError(err)
		logExecStartRefused(ctx.Request.Context(), boxID, execLookupStage(err), class.status, class.code)
		writeExecError(ctx, err, class)
		return
	}
	execId, err := startAsyncExec(ctx.Request.Context(), bx, boxID, startOptionsFrom(req))
	if err != nil {
		err = fmt.Errorf("exec failed: %w", err)
		class := classifyExecError(err)
		logExecStartRefused(ctx.Request.Context(), boxID, "start", class.status, class.code)
		writeExecError(ctx, err, class)
		return
	}

	ctx.JSON(http.StatusCreated, ExecResponse{ExecutionID: execId})
}

func validateSyncExec(req ExecRequest) (time.Duration, int, string) {
	if req.Command == "" {
		return 0, 0, "command must not be empty"
	}
	if req.TTY {
		return 0, 0, "sync exec does not support tty"
	}
	if req.Stdin != nil {
		return 0, 0, "stdin is not supported for synchronous exec"
	}

	timeout := time.Duration(defaultSyncTimeoutSeconds * float64(time.Second))
	if req.TimeoutSeconds != nil {
		v := *req.TimeoutSeconds
		if math.IsNaN(v) || math.IsInf(v, 0) || v < minSyncTimeoutSeconds || v > maxSyncTimeoutSeconds {
			return 0, 0, "timeout_seconds must be between 0.1 and 300.0"
		}
		timeout = time.Duration(v * float64(time.Second))
	}

	maxOutputBytes := defaultSyncMaxOutputBytes
	if req.MaxOutputBytes != nil {
		v := *req.MaxOutputBytes
		if v < minSyncMaxOutputBytes || v > maxSyncMaxOutputBytes {
			return 0, 0, "max_output_bytes must be between 1024 and 10485760"
		}
		maxOutputBytes = v
	}

	return timeout, maxOutputBytes, ""
}

func buildSyncCmd(bx *sdkboxlite.Box, req ExecRequest, timeout time.Duration, maxOutputBytes int) *sdkboxlite.Cmd {
	cmd := bx.Command(req.Command, req.Args...)
	cmd.Sync = true
	cmd.Env = req.Env
	if req.WorkingDir != nil {
		cmd.Dir = *req.WorkingDir
	}
	cmd.User = req.User
	cmd.Timeout = timeout
	cmd.MaxOutputBytes = maxOutputBytes
	return cmd
}

func isSyncCommandTimeout(err error) bool {
	var sdkErr *sdkboxlite.Error
	if !errors.As(err, &sdkErr) || sdkErr.Code != sdkboxlite.ErrInternal {
		return false
	}
	msg := strings.TrimSpace(strings.ToLower(sdkErr.Message))
	return msg == "internal error: execution timed out" || msg == "execution timed out"
}

func respondSyncExecError(ctx *gin.Context, err error) {
	if ctx.Request.Context().Err() != nil && errors.Is(err, context.Canceled) {
		return
	}
	if isSyncCommandTimeout(err) {
		respondError(ctx, http.StatusRequestTimeout, "execution timed out", "TimeoutError", "timeout")
		return
	}
	respondExecError(ctx, err)
}

func boxliteExecSync(ctx *gin.Context, req ExecRequest) {
	timeout, maxOutputBytes, errMsg := validateSyncExec(req)
	if errMsg != "" {
		respondError(ctx, http.StatusBadRequest, errMsg, "InvalidArgumentError", "invalid_argument")
		return
	}

	tracer := otel.Tracer("runner")
	parent := ctx.Request.Context()
	lookupCtx, lookup := tracer.Start(parent, "box.exec.sync.lookup")
	bx, err := lookupExecutionBox(lookupCtx, ctx.Param("boxId"))
	if err != nil {
		lookup.SetStatus(codes.Error, "box lookup failed")
	}
	lookup.End()
	if err != nil {
		respondExecError(ctx, err)
		return
	}

	cmd := buildSyncCmd(bx, req, timeout, maxOutputBytes)
	runCtx, run := tracer.Start(parent, "box.exec.sync.run")
	res, err := runSyncCmd(runCtx, cmd)
	if err != nil {
		// SDK errors can contain environment values or command output.
		switch {
		case isSyncCommandTimeout(err), errors.Is(err, context.DeadlineExceeded):
			run.SetStatus(codes.Error, "timeout")
		case errors.Is(err, context.Canceled):
			run.SetStatus(codes.Error, "cancelled")
		default:
			run.SetStatus(codes.Error, "execution failed")
		}
		run.End()
		respondSyncExecError(ctx, err)
		return
	}
	run.End()

	_, response := tracer.Start(parent, "box.exec.sync.response")
	defer response.End()
	resp := SyncExecResponse{
		ExitCode:        res.ExitCode,
		Stdout:          res.Stdout,
		Stderr:          res.Stderr,
		StdoutTruncated: res.StdoutTruncated,
		StderrTruncated: res.StderrTruncated,
	}
	if res.ErrorMessage != "" {
		msg := res.ErrorMessage
		resp.ErrorMessage = &msg
	}
	previousErrors := len(ctx.Errors)
	ctx.JSON(http.StatusOK, resp)
	if len(ctx.Errors) > previousErrors {
		response.SetStatus(codes.Error, "response write failed")
	}
}

// startOptionsFrom translates the wire request into the exec start options.
// Absent WorkingDir/TimeoutSeconds leave the zero values, matching the
// "absent means default" contract in openapi/box.openapi.yaml.
func startOptionsFrom(req ExecRequest) boxlite.StartOptions {
	startOpts := boxlite.StartOptions{
		Command: req.Command,
		Args:    req.Args,
		Env:     req.Env,
		TTY:     req.TTY,
		User:    req.User,
	}
	if req.WorkingDir != nil {
		startOpts.WorkingDir = *req.WorkingDir
	}
	if req.TimeoutSeconds != nil {
		// The Rust C-FFI treats `timeout_secs <= 0` as unbounded (see
		// `sdks/c/src/exec/command.rs`), so a 0 or negative value here
		// is equivalent to omitting the field — pass it straight through.
		startOpts.Timeout = time.Duration(*req.TimeoutSeconds * float64(time.Second))
	}
	return startOpts
}

// runnerLookupError says the runner lookup itself failed, before any Box was
// asked for, so a refused start can name the stage. It keeps the cause's
// text, which the error response repeats.
type runnerLookupError struct{ cause error }

func (e runnerLookupError) Error() string { return e.cause.Error() }

func (e runnerLookupError) Unwrap() error { return e.cause }

// execLookupStage names the lookup a refused start failed at.
func execLookupStage(err error) string {
	var lookupErr runnerLookupError
	if errors.As(err, &lookupErr) {
		return "runner"
	}
	return "box_lookup"
}

// logExecStartRefused records why POST /exec created no execution. stage is
// where the handler gave up and reason a fixed word. The line carries no
// error text at any status: a start failure reports what the guest said,
// which can quote an environment value or container init output. ctx is the
// request context, which carries the trace: a gin.Context hides its values
// from context.Context callers unless ContextWithFallback is on.
func logExecStartRefused(ctx context.Context, boxId, stage string, status int, reason string) {
	slog.WarnContext(ctx, "boxlite exec start refused",
		"boxId", boxId, "stage", stage, "status", status, "reason", reason)
}

// allowedExecSignals is the whitelist of POSIX signal numbers callers may
// deliver via the signal endpoint. SIGKILL (9) is excluded — clients should
// use DELETE /executions/{id} (BoxliteExecKill) for that, which also evicts
// the registry entry. STOP variants (17, 19, 23) and SIGCONT (18) are
// excluded because pausing an exec via the runner API leaks process state
// the rest of the system can't observe.
var allowedExecSignals = map[int]struct{}{
	1:  {}, // SIGHUP
	2:  {}, // SIGINT
	3:  {}, // SIGQUIT
	6:  {}, // SIGABRT
	10: {}, // SIGUSR1
	12: {}, // SIGUSR2
	15: {}, // SIGTERM
	28: {}, // SIGWINCH
}

func BoxliteExecSignal(ctx *gin.Context) {
	boxId := ctx.Param("boxId")
	execId := ctx.Param("execId")

	var req SignalRequest
	if err := ctx.ShouldBindJSON(&req); err != nil {
		respondError(ctx, http.StatusBadRequest, fmt.Sprintf("invalid request: %s", err), "InvalidArgumentError", "invalid_argument")
		return
	}

	if _, ok := allowedExecSignals[req.Signal]; !ok {
		message := fmt.Sprintf(
			"signal %d is not permitted; use DELETE /executions/{id} for SIGKILL, and only signals 1, 2, 3, 6, 10, 12, 15, 28 are accepted",
			req.Signal,
		)
		respondError(ctx, http.StatusBadRequest, message, "InvalidArgumentError", "invalid_argument")
		return
	}

	if _, err := resolveManagedExecution(ctx, boxId, execId, false); err != nil {
		respondExecError(ctx, err)
		return
	}

	if err := execManager.Signal(execId, req.Signal); err != nil {
		respondExecError(ctx, err)
		return
	}

	ctx.Status(http.StatusNoContent)
}

// BoxliteExecKill terminates an execution with SIGKILL and evicts it from
// the registry. Returns 204 on success, 404 if the execution is not
// registered.
func BoxliteExecKill(ctx *gin.Context) {
	boxId := ctx.Param("boxId")
	execId := ctx.Param("execId")

	if _, err := resolveManagedExecution(ctx, boxId, execId, false); err != nil {
		respondExecError(ctx, err)
		return
	}

	if err := execManager.Kill(execId); err != nil {
		if sdkboxlite.IsInvalidArgument(err) {
			writeExecError(ctx, err, internalSDKError)
			return
		}
		respondExecError(ctx, err)
		return
	}

	ctx.Status(http.StatusNoContent)
}

// BoxliteGetExecution returns the current status of an execution without
// streaming. The response shape matches the OpenAPI ExecutionInfo schema:
// while still running, only execution_id and status are populated; once
// Done has fired, exit_code (and error_message when present) are filled in.
func BoxliteGetExecution(ctx *gin.Context) {
	boxId := ctx.Param("boxId")
	execId := ctx.Param("execId")

	exec, err := resolveManagedExecution(ctx, boxId, execId, false)
	// A status probe must end SDK reconnects when the execution is gone.
	if errors.Is(err, errAssignedBoxMissing) {
		respondExecError(ctx, boxlite.ErrExecNotFound)
		return
	}
	if err != nil {
		respondExecError(ctx, err)
		return
	}

	ctx.JSON(http.StatusOK, executionInfoFromManagedExec(exec))
}

// ExecutionInfoResponse describes an execution's current state.
// Field names match the OpenAPI ExecutionInfo schema:
// execution_id, status, exit_code, error_message. Statuses are
// running | completed | killed | timed_out per spec; today we only
// emit running and completed (the latter covers any non-running state
// the kernel surfaced — exit-code semantics distinguish them).
// exit_code and error_message are populated only after Done fires so
// callers can distinguish "still running" from "exited cleanly with
// code 0".
type ExecutionInfoResponse struct {
	ExecutionID  string `json:"execution_id"`
	Status       string `json:"status"`
	ExitCode     *int   `json:"exit_code,omitempty"`
	ErrorMessage string `json:"error_message,omitempty"`
}

func executionInfoFromManagedExec(exec *boxlite.ManagedExec) ExecutionInfoResponse {
	resp := ExecutionInfoResponse{ExecutionID: exec.ID}
	select {
	case <-exec.Done:
		resp.Status = "completed"
		code := exec.ExitCode
		resp.ExitCode = &code
		if exec.Err != nil {
			resp.ErrorMessage = exec.Err.Error()
		}
	default:
		resp.Status = "running"
	}
	return resp
}

func BoxliteExecResize(ctx *gin.Context) {
	boxId := ctx.Param("boxId")
	execId := ctx.Param("execId")

	var req ResizeRequest
	if err := ctx.ShouldBindJSON(&req); err != nil {
		respondError(ctx, http.StatusBadRequest, fmt.Sprintf("invalid request: %s", err), "InvalidArgumentError", "invalid_argument")
		return
	}

	if _, err := resolveManagedExecution(ctx, boxId, execId, false); err != nil {
		respondExecError(ctx, err)
		return
	}

	if err := execManager.ResizeTTY(execId, int(req.Rows), int(req.Cols)); err != nil {
		respondExecError(ctx, err)
		return
	}

	ctx.Status(http.StatusNoContent)
}

var execUpstreamUnavailable = sdkErrorClass{http.StatusServiceUnavailable, "UpstreamUnavailableError", "upstream_unavailable"}

// A raw errno comes from the host. Guest failures arrive as SDK errors.
func isHostCapacityError(err error) bool {
	return errors.Is(err, syscall.ENOSPC) || errors.Is(err, syscall.ENOMEM)
}

func respondExecError(ctx *gin.Context, err error) {
	writeExecError(ctx, err, classifyExecError(err))
}

func writeExecError(ctx *gin.Context, err error, class sdkErrorClass) {
	if isHostCapacityError(err) {
		ctx.Header("Retry-After", "5")
	}
	respondError(ctx, class.status, err.Error(), class.errorType, class.code)
}

func classifyExecError(err error) sdkErrorClass {
	switch {
	case errors.Is(err, context.DeadlineExceeded):
		return sdkErrorClass{http.StatusGatewayTimeout, "TimeoutError", "timeout"}
	case errors.Is(err, sdkboxlite.ErrRuntimeClosed), isHostCapacityError(err):
		return execUpstreamUnavailable
	case errors.Is(err, errAssignedBoxMissing):
		return sdkErrorClass{http.StatusBadGateway, "UpstreamUnavailableError", "upstream_unavailable"}
	case errors.Is(err, boxlite.ErrExecNotFound), errors.Is(err, boxlite.ErrBoxMismatch):
		return classifySDKError(sdkboxlite.ErrNotFound)
	case errors.Is(err, boxlite.ErrExecClosed), errors.Is(err, boxlite.ErrExecReaping):
		return classifySDKError(sdkboxlite.ErrInvalidState)
	case errors.Is(err, boxlite.ErrExecNotTTY):
		return classifySDKError(sdkboxlite.ErrInvalidArgument)
	}
	var runtimeErr *sdkboxlite.Error
	if errors.As(err, &runtimeErr) {
		switch runtimeErr.Code {
		case sdkboxlite.ErrDatabase:
			return sdkErrorClass{http.StatusServiceUnavailable, "DatabaseError", "database_error"}
		case sdkboxlite.ErrUnsupported, sdkboxlite.ErrUnsupportedEngine:
			return sdkErrorClass{http.StatusNotImplemented, "UnsupportedError", "unsupported"}
		}
		return classifySDKError(runtimeErr.Code)
	}
	return internalSDKError
}
