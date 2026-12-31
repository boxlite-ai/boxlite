package boxlite

/*
#include "bridge.h"
#include <stdlib.h>
*/
import "C"
import (
	"context"
	"runtime/cgo"
	"strings"
	"sync/atomic"
	"time"
	"unsafe"
)

// syncExecConfig configures a synchronous non-interactive command execution.
// Zero values select defaults (no extra env, container default workdir/user,
// 30s timeout, 1 MiB per-stream capture limit).
type syncExecConfig struct {
	Env            map[string]string
	WorkingDir     string
	User           string
	Timeout        time.Duration
	MaxOutputBytes int
}

type syncExecResultMsg struct {
	value *ExecResult
	err   error
}

var syncExecFreeHook atomic.Pointer[func()]
var syncExecSubmitHook atomic.Pointer[func(cmd string)]

func freeSyncExecResult(res *C.CSyncExecResult) {
	if res == nil {
		return
	}
	C.boxlite_free_sync_exec_result(res)
	if hook := syncExecFreeHook.Load(); hook != nil && *hook != nil {
		(*hook)()
	}
}

func freeSyncExecResultPayload(res **C.CSyncExecResult) {
	if res != nil && *res != nil {
		freeSyncExecResult(*res)
	}
}

func validateSyncExecArgs(name string, args []string, opts *syncExecConfig) (syncExecConfig, error) {
	if name == "" || strings.IndexByte(name, 0) >= 0 {
		return syncExecConfig{}, &Error{
			Code:    ErrInvalidArgument,
			Message: "command must be nonempty and NUL-free",
		}
	}
	for _, arg := range args {
		if strings.IndexByte(arg, 0) >= 0 {
			return syncExecConfig{}, &Error{
				Code:    ErrInvalidArgument,
				Message: "args must not contain NUL bytes",
			}
		}
	}
	cfg := syncExecConfig{}
	if opts != nil {
		cfg = *opts
	}
	for k, v := range cfg.Env {
		if strings.IndexByte(k, 0) >= 0 || strings.IndexByte(v, 0) >= 0 {
			return syncExecConfig{}, &Error{
				Code:    ErrInvalidArgument,
				Message: "env keys and values must not contain NUL bytes",
			}
		}
	}
	if strings.IndexByte(cfg.WorkingDir, 0) >= 0 {
		return syncExecConfig{}, &Error{
			Code:    ErrInvalidArgument,
			Message: "working_dir must not contain NUL bytes",
		}
	}
	if strings.IndexByte(cfg.User, 0) >= 0 {
		return syncExecConfig{}, &Error{
			Code:    ErrInvalidArgument,
			Message: "user must not contain NUL bytes",
		}
	}
	if cfg.Timeout < 0 {
		return syncExecConfig{}, &Error{
			Code:    ErrInvalidArgument,
			Message: "timeout must be non-negative",
		}
	}
	if cfg.MaxOutputBytes < 0 {
		return syncExecConfig{}, &Error{
			Code:    ErrInvalidArgument,
			Message: "max_output_bytes must be non-negative",
		}
	}
	return cfg, nil
}

// runSync executes a non-interactive command synchronously to completion and
// returns bounded stdout/stderr output.
//
// Canceling ctx stops waiting for the result and returns ctx.Err(), but does
// not cancel the execution already submitted to the runtime or remote server.
func (b *Box) runSync(
	ctx context.Context,
	name string,
	args []string,
	opts *syncExecConfig,
) (*ExecResult, error) {
	if b == nil || b.runtime == nil {
		return nil, errBoxClosed
	}
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	cfg, err := validateSyncExecArgs(name, args, opts)
	if err != nil {
		return nil, err
	}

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
		tty:          0,
	}
	options := C.CExecOptions{sync: 1, max_output_bytes: C.size_t(cfg.MaxOutputBytes)}

	handle, unlock, err := b.acquire()
	if err != nil {
		return nil, err
	}

	b.runtime.agentMu.RLock()
	if b.runtime.agentClosed {
		b.runtime.agentMu.RUnlock()
		unlock()
		return nil, ErrRuntimeClosed
	}
	select {
	case <-b.runtime.closing:
		b.runtime.agentMu.RUnlock()
		unlock()
		return nil, ErrRuntimeClosed
	default:
	}
	b.runtime.ensureDrainRunning()
	if err := ctx.Err(); err != nil {
		b.runtime.agentMu.RUnlock()
		unlock()
		return nil, err
	}

	if hook := syncExecSubmitHook.Load(); hook != nil && *hook != nil {
		(*hook)(name)
	}

	var execution *C.CExecutionHandle
	var cerr C.CBoxliteError
	if code := C.boxlite_box_exec_with_options(handle, &cCommand, &options, &execution, &cerr); code != C.Ok {
		b.runtime.agentMu.RUnlock()
		unlock()
		return nil, freeError(&cerr)
	}
	ch := make(chan syncExecResultMsg, 1)
	h := registerHandleForDispatch(cgo.NewHandle(ch))
	code := C.boxlite_execution_on_result(execution, C.cbBoxSyncExec(), handleToPtr(h), &cerr)
	// The submitted command and its callback outlive this handle.
	C.boxlite_execution_free(execution)
	b.runtime.agentMu.RUnlock()
	unlock()
	if code != C.Ok {
		deleteHandleForDispatch(h)
		return nil, freeError(&cerr)
	}

	select {
	case res := <-ch:
		return res.value, res.err
	case <-ctx.Done():
		drainAndDelete(ch, h, b.runtime.closing)
		return nil, ctx.Err()
	case <-b.runtime.closing:
		drainAndDelete(ch, h, b.runtime.closing)
		return nil, ErrRuntimeClosed
	}
}

func cBytesString(ptr *C.char, length C.size_t) string {
	if ptr == nil || length == 0 {
		return ""
	}
	return C.GoStringN(ptr, C.int(length))
}

func syncExecResultFromC(res *C.CSyncExecResult) ExecResult {
	return ExecResult{
		ExitCode:        int(res.exit_code),
		Stdout:          cBytesString(res.stdout_text, res.stdout_len),
		Stderr:          cBytesString(res.stderr_text, res.stderr_len),
		StdoutTruncated: bool(res.stdout_truncated),
		StderrTruncated: bool(res.stderr_truncated),
		ErrorMessage:    cString(res.error_message),
	}
}

//export goBoxliteOnBoxSyncExec
func goBoxliteOnBoxSyncExec(res *C.CSyncExecResult, errPtr *C.CBoxliteError, userData unsafe.Pointer) {
	h := ptrToHandle(userData)
	if h == 0 {
		freeSyncExecResultPayload(&res)
		return
	}
	if !claimOrFreePayload(h, &res, freeSyncExecResultPayload) {
		return
	}
	defer h.Delete()
	result := syncExecResultMsg{err: errorFromCError(errPtr)}
	if res != nil {
		if result.err == nil {
			value := syncExecResultFromC(res)
			result.value = &value
		}
		freeSyncExecResult(res)
	}
	if ch, ok := h.Value().(chan syncExecResultMsg); ok {
		ch <- result
	}
}
