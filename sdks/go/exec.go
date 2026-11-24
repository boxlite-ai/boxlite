package boxlite

/*
#include "bridge.h"
#include <stdlib.h>
*/
import "C"
import (
	"bytes"
	"context"
	"errors"
	"fmt"
	"io"
	"maps"
	"runtime/cgo"
	"slices"
	"sort"
	"strings"
	"sync"
	"sync/atomic"
	"time"
	"unsafe"
)

// ExecResult contains the result of a buffered command execution.
type ExecResult struct {
	ExitCode        int
	Stdout          string
	Stderr          string
	StdoutTruncated bool
	StderrTruncated bool
	ErrorMessage    string
}

// envMapToFlatPairs flattens an env map into a [k0, v0, k1, v1, ...]
// slice sorted by key. Sorting makes the C call deterministic across
// runs, which matters for test reproducibility and for any downstream
// hashing the runtime might do over the pairs.
func envMapToFlatPairs(env map[string]string) []string {
	if len(env) == 0 {
		return nil
	}
	keys := make([]string, 0, len(env))
	for k := range env {
		keys = append(keys, k)
	}
	sort.Strings(keys)
	pairs := make([]string, 0, 2*len(env))
	for _, k := range keys {
		pairs = append(pairs, k, env[k])
	}
	return pairs
}

// envMapToCStringArray converts an env map to a C string array suitable
// for `BoxliteCommand.env_pairs`. Returns (nil, 0) for nil/empty input.
// Caller must free via freeCStringArray.
func envMapToCStringArray(env map[string]string) (**C.char, int) {
	return toCStringArray(envMapToFlatPairs(env))
}

// ExecutionOptions configures a streaming command execution.
type ExecutionOptions struct {
	TTY      bool
	Stdout   io.Writer
	Stderr   io.Writer
	OnStdout func([]byte)
	OnStderr func([]byte)
	// Env is the environment given to the executed process. nil/empty
	// inherits the container default. The map is serialised into a flat
	// [k0, v0, k1, v1, ...] C array in deterministic key order.
	Env map[string]string
	// WorkingDir is the directory the process starts in. Empty inherits
	// the container default.
	WorkingDir string
	// User is the user the process runs as, in Docker's
	// "<name|uid>[:<group|gid>]" form. Empty inherits the box default.
	User string
	// Timeout bounds the wall-clock lifetime of the execution. Zero
	// means no timeout (the C side treats `timeout_secs == 0` as
	// unbounded and rejects negative values — see `sdks/c/src/exec/command.rs`).
	Timeout time.Duration
}

// executionStreamState holds the user-provided sinks for streaming output
// plus a "released" flag. A single instance is shared between the stdout,
// stderr, and exit callback registrations on the C side.
//
// Lifetime: the cgo.Handle wrapping this state is intentionally leaked for
// the lifetime of the Runtime. Stream events (stdout/stderr) and the exit
// event are pushed concurrently by independent Rust pumps with no global
// ordering guarantee between them, so deleting the handle from any one
// callback could race a sibling callback's value lookup. The released
// flag short-circuits any post-exit stream events that still arrive.
//
// Memory overhead is bounded: each execution adds one map entry plus the
// state struct (a few writers, two atomics, and a mutex).
type executionStreamState struct {
	mu       sync.Mutex
	stdout   io.Writer
	stderr   io.Writer
	onStdout func([]byte)
	onStderr func([]byte)

	released atomic.Bool

	// drained is the os/exec `goroutineErr` analog: closed by
	// deliverExit when the C-side on_exit callback fires. C's exit_pump
	// gates Exit on every stream pump's done_tx, so by the time on_exit
	// runs, the drain goroutine has already dispatched every
	// Stdout/Stderr callback for this execution. Execution.Wait blocks
	// on this after the process's exit code has been collected, so a
	// caller using buffered Stdout/Stderr sinks never sees a truncated
	// buffer. The fold happens at the SDK boundary; the C-side Wait
	// task stays decoupled from streams.
	drained chan struct{}
}

func newExecutionStreamState(opts ExecutionOptions) *executionStreamState {
	return &executionStreamState{
		stdout:   opts.Stdout,
		stderr:   opts.Stderr,
		onStdout: opts.OnStdout,
		onStderr: opts.OnStderr,
		drained:  make(chan struct{}),
	}
}

func (s *executionStreamState) deliverStdout(data []byte) {
	if s.released.Load() {
		return
	}
	s.mu.Lock()
	stdout := s.stdout
	cb := s.onStdout
	s.mu.Unlock()
	if cb != nil {
		cb(data)
	}
	if stdout != nil {
		_, _ = stdout.Write(data)
	}
}

func (s *executionStreamState) deliverStderr(data []byte) {
	if s.released.Load() {
		return
	}
	s.mu.Lock()
	stderr := s.stderr
	cb := s.onStderr
	s.mu.Unlock()
	if cb != nil {
		cb(data)
	}
	if stderr != nil {
		_, _ = stderr.Write(data)
	}
}

func (s *executionStreamState) deliverExit(_ int) {
	s.released.Store(true)
	close(s.drained)
}

func (s *executionStreamState) markReleased() {
	s.released.Store(true)
}

// Execution is a handle to a running command.
type Execution struct {
	handle      *C.CExecutionHandle
	id          string
	streamState *executionStreamState
	// closing is the parent runtime's close-broadcast channel; Wait/Kill/
	// ResizeTTY select on it so they unblock when Runtime.Close is called
	// while they're parked on their result channel.
	closing <-chan struct{}

	// Stdin writes bytes to the running command's standard input. Closing it
	// signals EOF to the guest process — the analog of `os/exec.Cmd.StdinPipe()`'s
	// io.WriteCloser. After Close(), subsequent Write calls return ErrInvalidState.
	Stdin io.WriteCloser

	closeOnce sync.Once
}

// ID returns the canonical guest execution ID, preserved after Close.
func (e *Execution) ID() string {
	return e.id
}

type executionStdin struct {
	execution *Execution
}

// Exec executes a command and returns the buffered result.
func (b *Box) Exec(ctx context.Context, name string, arg ...string) (*ExecResult, error) {
	cmd := b.Command(name, arg...)

	var stdoutBuf, stderrBuf []byte
	execution, err := b.StartExecution(ctx, cmd.Path, cmd.Args, &ExecutionOptions{
		Stdout: &bytesCollector{buf: &stdoutBuf},
		Stderr: &bytesCollector{buf: &stderrBuf},
	})
	if err != nil {
		return nil, err
	}
	defer execution.Close()

	exitCode, err := execution.Wait(ctx)
	if err != nil {
		return nil, err
	}

	return &ExecResult{
		ExitCode: exitCode,
		Stdout:   string(stdoutBuf),
		Stderr:   string(stderrBuf),
	}, nil
}

// StartExecution starts a command and returns a streaming execution handle.
// If ctx ends during startup, StartExecution returns its error. A native
// launch already in progress can still complete, and the SDK cleans up any
// execution handle it receives after cancellation.
func (b *Box) StartExecution(ctx context.Context, name string, args []string, opts *ExecutionOptions) (*Execution, error) {
	if ctx != nil {
		if err := ctx.Err(); err != nil {
			return nil, err
		}
	}

	cfg := ExecutionOptions{}
	if opts != nil {
		cfg = *opts
	}
	handle, err := b.submitExecutionWithContext(ctx, name, args, cfg)
	if err != nil {
		return nil, err
	}
	return b.executionWithCallbacks(handle, cfg)
}

func (b *Box) submitExecutionWithContext(ctx context.Context, name string, args []string, cfg ExecutionOptions) (*C.CExecutionHandle, error) {
	if ctx == nil || ctx.Done() == nil {
		return b.submitExecution(ctx, name, args, cfg)
	}

	// Native submission can outlive this call. Snapshot caller-owned inputs
	// before sharing them with the worker.
	args = slices.Clone(args)
	cfg.Env = maps.Clone(cfg.Env)
	type submission struct {
		handle *C.CExecutionHandle
		err    error
	}
	submitted := make(chan submission)
	go func() {
		handle, err := b.submitExecution(ctx, name, args, cfg)
		select {
		case submitted <- submission{handle: handle, err: err}:
		case <-ctx.Done():
			// Without a receiver, the worker still owns the handle. Freeing
			// an owned execution attempts to terminate and reap its command.
			if handle != nil {
				C.boxlite_execution_free(handle)
			}
		}
	}()
	select {
	case result := <-submitted:
		return result.handle, result.err
	case <-ctx.Done():
		return nil, ctx.Err()
	}
}

func (b *Box) submitExecution(ctx context.Context, name string, args []string, cfg ExecutionOptions) (*C.CExecutionHandle, error) {
	cCmd := toCString(name)
	defer C.free(unsafe.Pointer(cCmd))

	cArgs, argc := toCStringArray(args)
	defer freeCStringArray(cArgs, argc)

	envPairs, envCount := envMapToCStringArray(cfg.Env)
	defer freeCStringArray(envPairs, envCount)

	var cWorkdir *C.char
	if cfg.WorkingDir != "" {
		cWorkdir = toCString(cfg.WorkingDir)
		defer C.free(unsafe.Pointer(cWorkdir))
	}

	var cUser *C.char
	if cfg.User != "" {
		// C.CString copies the bytes verbatim, but Rust reads them back with
		// CStr::from_ptr, which stops at the first NUL: "\x001000:1000" would
		// arrive as "" (the box default, usually root) and "root\x00junk" as
		// "root". Reject rather than run as an identity nobody asked for.
		if strings.IndexByte(cfg.User, 0) >= 0 {
			return nil, &Error{
				Code:    ErrInvalidArgument,
				Message: "user must not contain NUL bytes",
			}
		}
		cUser = toCString(cfg.User)
		defer C.free(unsafe.Pointer(cUser))
	}

	cCommand := C.BoxliteCommand{
		command:      cCmd,
		args:         cArgs,
		argc:         C.int(argc),
		env_pairs:    envPairs,
		env_count:    C.int(envCount),
		workdir:      cWorkdir,
		user:         cUser,
		timeout_secs: C.double(cfg.Timeout.Seconds()),
		tty:          boolToCInt(cfg.TTY),
	}

	var handle *C.CExecutionHandle
	var cerr C.CBoxliteError
	// boxlite_box_exec holds the box handle for its whole call and may
	// implicitly boot the box while waiting on the guest's exec service,
	// so the guard spans the entire call — potentially seconds. Close
	// waits for it by contract.
	if b == nil || b.runtime == nil {
		return nil, errBoxClosed
	}
	boxHandle, unlock, err := b.acquire()
	if err != nil {
		return nil, err
	}
	b.runtime.agentMu.RLock()
	runtimeClosed := b.runtime.agentClosed
	if !runtimeClosed && b.runtime.closing != nil {
		select {
		case <-b.runtime.closing:
			runtimeClosed = true
		default:
		}
	}
	b.runtime.agentMu.RUnlock()
	if runtimeClosed {
		unlock()
		return nil, ErrRuntimeClosed
	}
	b.runtime.ensureDrainRunning()
	if b.runtime.closing != nil {
		select {
		case <-b.runtime.closing:
			unlock()
			return nil, ErrRuntimeClosed
		default:
		}
	}
	if ctx != nil {
		if err := ctx.Err(); err != nil {
			unlock()
			return nil, err
		}
	}
	code := C.boxlite_box_exec(boxHandle, &cCommand, &handle, &cerr)
	if code != C.Ok {
		return nil, freeError(&cerr)
	}

	return handle, nil
}

// executionWithCallbacks shares stream and exit ownership across exec/attach.
func (b *Box) executionWithCallbacks(handle *C.CExecutionHandle, cfg ExecutionOptions) (*Execution, error) {
	state := newExecutionStreamState(cfg)
	streamHandle := cgo.NewHandle(state)

	if err := registerExecutionCallbacks(handle, streamHandle); err != nil {
		// On registration failure free the C handle (this aborts any pumps
		// already started) and mark the stream state released so any
		// remaining in-flight events short-circuit. We deliberately leak
		// the cgo.Handle here: deleting it could race with a stream
		// callback that has already entered drain and looked up the value.
		state.markReleased()
		C.boxlite_execution_free(handle)
		return nil, err
	}

	execution := &Execution{
		handle:      handle,
		id:          executionHandleID(handle),
		streamState: state,
		closing:     b.runtime.closing,
	}
	execution.Stdin = &executionStdin{execution: execution}
	return execution, nil
}

// registerExecutionCallbacks wires stdout, stderr, and exit on the C side
// using a single shared cgo.Handle so the exit callback (dispatched last)
// can Delete it without racing the stream callbacks.
func registerExecutionCallbacks(handle *C.CExecutionHandle, streamHandle cgo.Handle) error {
	udPtr := handleToPtr(streamHandle)

	var cerr C.CBoxliteError
	if code := C.boxlite_execution_on_stdout(handle, C.cbStdout(), udPtr, &cerr); code != C.Ok {
		return freeError(&cerr)
	}
	if code := C.boxlite_execution_on_stderr(handle, C.cbStderr(), udPtr, &cerr); code != C.Ok {
		return freeError(&cerr)
	}
	if code := C.boxlite_execution_on_exit(handle, C.cbExit(), udPtr, &cerr); code != C.Ok {
		return freeError(&cerr)
	}
	return nil
}

// Write writes bytes to the running command's standard input.
func (e *Execution) Write(p []byte) (int, error) {
	if e.Stdin == nil {
		return 0, &Error{Code: ErrInvalidState, Message: "execution stdin is closed"}
	}
	return e.Stdin.Write(p)
}

// Wait blocks until the process has exited AND every stdout/stderr
// callback for this execution has been dispatched, then returns the
// exit code. Mirrors os/exec.Cmd's Wait for the io.Writer case —
// every BoxLite execution IS the io.Writer case (streams are pushed
// to a user-supplied Writer / callback; there is no StdoutPipe-style
// user-read pipe), so Wait is the single terminal and must guarantee
// output completeness on return.
//
// The post-exit-code drain is non-cancelable by ctx (parity with
// os/exec's awaitGoroutines); only runtime shutdown breaks it, in
// which case the process's exit code is preserved and err is
// overwritten only if the wait had none.
func (e *Execution) Wait(ctx context.Context) (int, error) {
	if e.handle == nil {
		return 0, &Error{Code: ErrInvalidState, Message: "execution is closed"}
	}

	ch := make(chan executionWaitResult, 1)
	h := registerHandleForDispatch(cgo.NewHandle(ch))

	var cerr C.CBoxliteError
	if rc := C.boxlite_execution_wait(e.handle, C.cbExecutionWait(), handleToPtr(h), &cerr); rc != C.Ok {
		deleteHandleForDispatch(h)
		return 0, freeError(&cerr)
	}

	var code int
	var err error
	select {
	case res := <-ch:
		code, err = res.exitCode, res.err
	case <-ctx.Done():
		// ctx cancel before the process reports exit: skip the
		// drain barrier (consistent with os/exec's behavior on
		// Process.Wait cancellation).
		drainAndDelete(ch, h, e.closing)
		return 0, ctx.Err()
	case <-e.closing:
		drainAndDelete(ch, h, e.closing)
		return 0, ErrRuntimeClosed
	}

	// Recovered controls have no output pumps and therefore no drain barrier.
	if e.streamState == nil {
		return code, err
	}

	// Drain barrier: wait for stream pumps to flush before returning,
	// so the caller's stdout/stderr Writers see every chunk the exec
	// produced. Non-cancelable by ctx — only runtime shutdown breaks
	// it. Preserves the exit code from the wait result; overwrites
	// err only if the wait itself had none.
	select {
	case <-e.streamState.drained:
	case <-e.closing:
		if err == nil {
			err = ErrRuntimeClosed
		}
	}
	return code, err
}

// Kill terminates the running command.
func (e *Execution) Kill(ctx context.Context) error {
	if e.handle == nil {
		return &Error{Code: ErrInvalidState, Message: "execution is closed"}
	}

	ch := make(chan error, 1)
	h := registerHandleForDispatch(cgo.NewHandle(ch))

	var cerr C.CBoxliteError
	code := C.boxlite_execution_kill(e.handle, C.cbExecutionKill(), handleToPtr(h), &cerr)
	if code != C.Ok {
		deleteHandleForDispatch(h)
		return freeError(&cerr)
	}

	select {
	case err := <-ch:
		return err
	case <-ctx.Done():
		abandonAsyncErr(ch, h, e.closing)
		return ctx.Err()
	case <-e.closing:
		abandonAsyncErr(ch, h, e.closing)
		return ErrRuntimeClosed
	}
}

// Signal sends an arbitrary Unix signal (e.g. 1=SIGHUP, 2=SIGINT, 15=SIGTERM)
// to the running command. Use Kill for SIGKILL+evict semantics; Signal is
// for graceful and non-terminal signals that should not tear down the
// per-execution bookkeeping.
//
// `sig` must be in the range 1..=64 (1..=31 standard, 32..=64 RT). Out-of-
// range values are rejected synchronously (no FFI call) so an invalid
// signal can never reach the Rust runtime. Range validation runs BEFORE
// the closed-handle check so callers that pass an invalid signal always
// receive `ErrInvalidArgument` regardless of handle state.
func (e *Execution) Signal(ctx context.Context, sig int) error {
	if sig < 1 || sig > 64 {
		return &Error{
			Code:    ErrInvalidArgument,
			Message: "signal must be in 1..=64",
		}
	}
	if e.handle == nil {
		return &Error{Code: ErrInvalidState, Message: "execution is closed"}
	}

	ch := make(chan error, 1)
	h := registerHandleForDispatch(cgo.NewHandle(ch))

	var cerr C.CBoxliteError
	code := C.boxlite_execution_signal(
		e.handle,
		C.int(sig),
		C.cbExecutionSignal(),
		handleToPtr(h),
		&cerr,
	)
	if code != C.Ok {
		deleteHandleForDispatch(h)
		return freeError(&cerr)
	}

	select {
	case err := <-ch:
		return err
	case <-ctx.Done():
		abandonAsyncErr(ch, h, e.closing)
		return ctx.Err()
	case <-e.closing:
		abandonAsyncErr(ch, h, e.closing)
		return ErrRuntimeClosed
	}
}

// ResizeTTY changes the terminal size for TTY-enabled executions.
func (e *Execution) ResizeTTY(ctx context.Context, rows, cols int) error {
	if e.handle == nil {
		return &Error{Code: ErrInvalidState, Message: "execution is closed"}
	}

	ch := make(chan error, 1)
	h := registerHandleForDispatch(cgo.NewHandle(ch))

	var cerr C.CBoxliteError
	code := C.boxlite_execution_tty_resize(e.handle, C.int(rows), C.int(cols), C.cbExecutionResize(), handleToPtr(h), &cerr)
	if code != C.Ok {
		deleteHandleForDispatch(h)
		return freeError(&cerr)
	}

	select {
	case err := <-ch:
		return err
	case <-ctx.Done():
		abandonAsyncErr(ch, h, e.closing)
		return ctx.Err()
	case <-e.closing:
		abandonAsyncErr(ch, h, e.closing)
		return ErrRuntimeClosed
	}
}

// Close releases the execution handle and signals the stream state that
// no further deliveries are expected. The cgo.Handle backing the stream
// state is intentionally not Deleted here (see executionStreamState for
// rationale).
func (e *Execution) Close() error {
	e.closeOnce.Do(func() {
		if e.streamState != nil {
			e.streamState.markReleased()
		}
		if e.handle != nil {
			C.boxlite_execution_free(e.handle)
			e.handle = nil
		}
	})
	return nil
}

func (s *executionStdin) Write(p []byte) (int, error) {
	if len(p) == 0 {
		return 0, nil
	}
	if s.execution == nil || s.execution.handle == nil {
		return 0, &Error{Code: ErrInvalidState, Message: "execution is closed"}
	}

	var cerr C.CBoxliteError
	code := C.boxlite_execution_stdin_write(
		s.execution.handle,
		(*C.uint8_t)(unsafe.Pointer(&p[0])),
		C.size_t(len(p)),
		&cerr,
	)
	if code != C.Ok {
		return 0, freeError(&cerr)
	}
	return len(p), nil
}

// Close signals EOF to the guest process's stdin. Idempotent: a second call
// is a no-op. Mirrors `os/exec.Cmd.StdinPipe()`'s io.WriteCloser contract.
func (s *executionStdin) Close() error {
	if s.execution == nil || s.execution.handle == nil {
		return nil
	}
	var cerr C.CBoxliteError
	code := C.boxlite_execution_stdin_close(s.execution.handle, &cerr)
	if code != C.Ok {
		return freeError(&cerr)
	}
	return nil
}

// Command creates a Cmd for streaming execution, mirroring os/exec.Cmd.
func (b *Box) Command(name string, arg ...string) *Cmd {
	return &Cmd{
		Path: name,
		Args: arg,
		box:  b,
	}
}

// Cmd represents a command to execute inside a box.
// It mirrors the os/exec.Cmd pattern: callers configure Env/Dir/User/Timeout
// (and optionally Sync/MaxOutputBytes) on the struct before invoking
// Exec/Run/Output/CombinedOutput. Zero-value fields inherit the container
// default — same semantics as os/exec.Cmd with the addition of Timeout, which
// bounds wall-clock lifetime (zero = unbounded for streaming, or 30s default
// when Sync is true).
type Cmd struct {
	Path   string
	Args   []string
	Stdout io.Writer
	Stderr io.Writer
	// Env is the environment of the executed process. nil/empty inherits
	// the container default.
	Env map[string]string
	// Dir is the working directory inside the container. Empty inherits
	// the container default. Named Dir (not WorkingDir) to match os/exec.
	Dir string
	// User is the user the process runs as, in Docker's
	// "<name|uid>[:<group|gid>]" form. Empty inherits the box default.
	User string
	// Timeout bounds wall-clock lifetime. Zero = no timeout for streaming,
	// or 30s default when Sync is true.
	Timeout time.Duration
	// Sync opts in to the synchronous non-interactive fast path (POST /exec
	// with sync: true) instead of streaming execution. When Sync is true,
	// canceling ctx only stops waiting locally and does not terminate a
	// command already submitted to the runtime or guest; set Timeout to
	// bound command execution duration.
	Sync bool
	// MaxOutputBytes caps per-stream captured output in bytes when Sync is
	// true (0 = runtime default 1 MiB). Setting MaxOutputBytes when Sync is
	// false returns ErrInvalidArgument.
	MaxOutputBytes int

	box      *Box
	exitCode int
	done     bool
}

// Exec executes the command and returns the buffered result.
// When Sync is true, it uses the synchronous non-interactive fast path and
// populates StdoutTruncated, StderrTruncated, and ErrorMessage; if Stdout or
// Stderr writers are set, the captured output is also written to them.
// Canceling ctx while Sync is true only stops waiting locally and does not
// terminate a command already submitted to the runtime or guest; set
// Cmd.Timeout to bound command execution duration.
func (c *Cmd) Exec(ctx context.Context) (*ExecResult, error) {
	if c == nil || c.box == nil {
		return nil, errBoxClosed
	}
	if c.Sync {
		res, err := c.box.execSync(ctx, c.Path, c.Args, &syncExecConfig{
			Env:            c.Env,
			WorkingDir:     c.Dir,
			User:           c.User,
			Timeout:        c.Timeout,
			MaxOutputBytes: c.MaxOutputBytes,
		})
		if err != nil {
			return nil, err
		}
		c.exitCode = res.ExitCode
		c.done = true
		var writeErr error
		if c.Stdout != nil && res.Stdout != "" {
			if _, werr := io.WriteString(c.Stdout, res.Stdout); werr != nil {
				writeErr = joinErrors(writeErr, werr)
			}
		}
		if c.Stderr != nil && res.Stderr != "" {
			if _, werr := io.WriteString(c.Stderr, res.Stderr); werr != nil {
				writeErr = joinErrors(writeErr, werr)
			}
		}
		if writeErr != nil {
			return res, writeErr
		}
		return res, nil
	}
	if c.MaxOutputBytes != 0 {
		return nil, &Error{
			Code:    ErrInvalidArgument,
			Message: "max_output_bytes requires Sync=true",
		}
	}
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	if c.box.runtime == nil {
		return nil, errBoxClosed
	}

	var stdoutBuf, stderrBuf []byte
	var stdoutCapture, stderrCapture *errCaptureWriter
	stdoutWriter := io.Writer(&bytesCollector{buf: &stdoutBuf})
	if c.Stdout != nil {
		stdoutCapture = &errCaptureWriter{w: c.Stdout}
		stdoutWriter = io.MultiWriter(stdoutWriter, stdoutCapture)
	}
	stderrWriter := io.Writer(&bytesCollector{buf: &stderrBuf})
	if c.Stderr != nil {
		stderrCapture = &errCaptureWriter{w: c.Stderr}
		stderrWriter = io.MultiWriter(stderrWriter, stderrCapture)
	}

	execution, err := c.box.StartExecution(ctx, c.Path, c.Args, &ExecutionOptions{
		Stdout:     stdoutWriter,
		Stderr:     stderrWriter,
		Env:        c.Env,
		WorkingDir: c.Dir,
		User:       c.User,
		Timeout:    c.Timeout,
	})
	if err != nil {
		return nil, err
	}
	defer execution.Close()

	if execution.Stdin != nil {
		if err := execution.Stdin.Close(); err != nil {
			return nil, err
		}
	}

	exitCode, err := execution.Wait(ctx)
	if err != nil {
		return nil, err
	}

	c.exitCode = exitCode
	c.done = true
	res := &ExecResult{
		ExitCode: exitCode,
		Stdout:   string(stdoutBuf),
		Stderr:   string(stderrBuf),
	}
	var writeErr error
	if stdoutCapture != nil {
		writeErr = joinErrors(writeErr, stdoutCapture.firstErr())
	}
	if stderrCapture != nil {
		writeErr = joinErrors(writeErr, stderrCapture.firstErr())
	}
	if writeErr != nil {
		return res, writeErr
	}
	return res, nil
}

// Run executes the command. If Stdout/Stderr are set, output is written to them.
// When Sync is true, Run returns an error wrapping ErrOutputTruncated if any
// requested output stream (non-nil Stdout or Stderr) was truncated (exceeded
// MaxOutputBytes or guest output buffering dropped data).
func (c *Cmd) Run(ctx context.Context) error {
	if c == nil || c.box == nil {
		return errBoxClosed
	}
	if !c.Sync && c.MaxOutputBytes != 0 {
		return &Error{
			Code:    ErrInvalidArgument,
			Message: "max_output_bytes requires Sync=true",
		}
	}
	if c.Sync {
		res, err := c.Exec(ctx)
		if res == nil {
			return err
		}
		return joinErrors(err, c.syncTruncationError(res))
	}

	execution, err := c.box.StartExecution(ctx, c.Path, c.Args, &ExecutionOptions{
		Stdout:     c.Stdout,
		Stderr:     c.Stderr,
		Env:        c.Env,
		WorkingDir: c.Dir,
		User:       c.User,
		Timeout:    c.Timeout,
	})
	if err != nil {
		return err
	}
	defer execution.Close()

	exitCode, err := execution.Wait(ctx)
	if err != nil {
		return err
	}

	c.exitCode = exitCode
	c.done = true
	return nil
}

// Output runs the command and returns its standard output.
// When Sync is true, it returns the captured bytes along with an error
// wrapping ErrOutputTruncated if stdout (or a pre-configured Stderr writer)
// was truncated (exceeded MaxOutputBytes or guest output buffering dropped data).
func (c *Cmd) Output(ctx context.Context) ([]byte, error) {
	var buf bytes.Buffer
	c.Stdout = &buf
	err := c.Run(ctx)
	return buf.Bytes(), err
}

// CombinedOutput runs the command and returns combined stdout and stderr.
// When Sync is true, it returns the captured bytes along with an error
// wrapping ErrOutputTruncated if either stdout or stderr was truncated (exceeded
// MaxOutputBytes or guest output buffering dropped data).
func (c *Cmd) CombinedOutput(ctx context.Context) ([]byte, error) {
	var buf bytes.Buffer
	c.Stdout = &buf
	c.Stderr = &buf
	err := c.Run(ctx)
	return buf.Bytes(), err
}

// ExitCode returns the exit code of the command. Only valid after Run completes.
func (c *Cmd) ExitCode() int {
	return c.exitCode
}

type bytesCollector struct {
	buf *[]byte
}

func (w *bytesCollector) Write(p []byte) (int, error) {
	*w.buf = append(*w.buf, p...)
	return len(p), nil
}

type errCaptureWriter struct {
	mu  sync.Mutex
	w   io.Writer
	err error
}

func (e *errCaptureWriter) Write(p []byte) (int, error) {
	if e.w == nil {
		return len(p), nil
	}
	e.mu.Lock()
	defer e.mu.Unlock()
	if e.err != nil {
		return len(p), nil
	}
	if _, err := e.w.Write(p); err != nil {
		e.err = err
	}
	return len(p), nil
}

func (e *errCaptureWriter) firstErr() error {
	e.mu.Lock()
	defer e.mu.Unlock()
	return e.err
}

func (c *Cmd) syncTruncationError(res *ExecResult) error {
	outTrunc := c.Stdout != nil && res.StdoutTruncated
	errTrunc := c.Stderr != nil && res.StderrTruncated
	switch {
	case outTrunc && errTrunc:
		return fmt.Errorf("%w (stdout and stderr)", ErrOutputTruncated)
	case outTrunc:
		return fmt.Errorf("%w (stdout)", ErrOutputTruncated)
	case errTrunc:
		return fmt.Errorf("%w (stderr)", ErrOutputTruncated)
	default:
		return nil
	}
}

func joinErrors(a, b error) error {
	if a == nil {
		return b
	}
	if b == nil {
		return a
	}
	return errors.Join(a, b)
}
