//go:build boxlite_runner

package boxlite

/*
#include <stdlib.h>
#include "bridge.h"

typedef struct RunnerRuntimeLogsReader RunnerRuntimeLogsReader;
typedef void (*RunnerLogsConfigureCallback)(RunnerRuntimeLogsReader*, CBoxliteError*, void*);
typedef void (*RunnerLogsBatchCallback)(char*, CBoxliteError*, void*);

extern enum BoxliteErrorCode boxlite_internal_runner_logs_configure(
    CBoxHandle*, const char*, RunnerLogsConfigureCallback, void*, CBoxliteError*);
extern enum BoxliteErrorCode boxlite_internal_runner_logs_next_batch(
    CBoxHandle*, RunnerRuntimeLogsReader*, RunnerLogsBatchCallback, void*, CBoxliteError*);
extern void boxlite_internal_runner_logs_free(RunnerRuntimeLogsReader*);

extern void goBoxliteOnRunnerLogsConfigure(RunnerRuntimeLogsReader*, CBoxliteError*, void*);
extern void goBoxliteOnRunnerLogsBatch(char*, CBoxliteError*, void*);

static inline RunnerLogsConfigureCallback cbRunnerLogsConfigure(void) {
    return goBoxliteOnRunnerLogsConfigure;
}
static inline RunnerLogsBatchCallback cbRunnerLogsBatch(void) {
    return goBoxliteOnRunnerLogsBatch;
}
*/
import "C"

import (
	"context"
	"encoding/json"
	"io"
	"runtime/cgo"
	"sync"
	"unsafe"
)

// RunnerRuntimeLogConfig configures host-side Rust processing for one Box run.
type RunnerRuntimeLogConfig struct {
	MainEnabled      bool    `json:"main_enabled"`
	ExecEnabled      bool    `json:"exec_enabled"`
	RecordsPerSec    float64 `json:"records_per_sec,omitempty"`
	RecordsBurst     float64 `json:"records_burst,omitempty"`
	BytesPerSec      float64 `json:"bytes_per_sec,omitempty"`
	BytesBurst       float64 `json:"bytes_burst,omitempty"`
	MaxLineBytes     int     `json:"max_line_bytes,omitempty"`
	PartialFlushMS   uint64  `json:"partial_flush_ms,omitempty"`
	BatchFlushMS     uint64  `json:"batch_flush_ms,omitempty"`
	MaxBatchRecords  int     `json:"max_batch_records,omitempty"`
	MaxBatchBytes    int     `json:"max_batch_bytes,omitempty"`
	MainReserveRatio float64 `json:"main_reserve_ratio,omitempty"`
	MaxStreamStates  int     `json:"max_stream_states,omitempty"`
}

// RunnerLogEntry is one assembled log line or structured gap event from Rust.
type RunnerLogEntry struct {
	TimestampMS    int64   `json:"timestamp_ms"`
	Source         string  `json:"source"`
	Stream         string  `json:"stream"`
	ExecutionID    string  `json:"execution_id"`
	Body           string  `json:"body"`
	IsPartial      bool    `json:"is_partial"`
	IsTruncated    bool    `json:"is_truncated"`
	GapReason      string  `json:"gap_reason"`
	DroppedRecords *uint64 `json:"dropped_records,omitempty"`
	DroppedBytes   *uint64 `json:"dropped_bytes,omitempty"`
}

// RunnerLogBatch is one processed batch returned by RunnerLogsReader.NextBatch.
type RunnerLogBatch struct {
	Entries []RunnerLogEntry `json:"entries"`
}

// RunnerLogsReader owns a private Rust runtime-logs consumer for one Box boot.
// Callers must serialize NextBatch calls and always call Close when done.
type RunnerLogsReader struct {
	box    *Box
	mu     sync.Mutex
	reader *C.RunnerRuntimeLogsReader
	closed bool
}

// RunnerConfigureRuntimeLogs arms opt-in runtime log collection on a fresh local
// handle before boot. Returns (nil, nil) when both MainEnabled and ExecEnabled
// are false.
func (b *Box) RunnerConfigureRuntimeLogs(
	ctx context.Context,
	cfg RunnerRuntimeLogConfig,
) (*RunnerLogsReader, error) {
	if b == nil || b.runtime == nil {
		return nil, errBoxClosed
	}
	rt := b.runtime
	select {
	case <-rt.closing:
		return nil, ErrRuntimeClosed
	default:
	}
	if err := ctx.Err(); err != nil {
		return nil, err
	}

	rawCfg, err := json.Marshal(cfg)
	if err != nil {
		return nil, &Error{Code: ErrInvalidArgument, Message: "invalid runtime log config"}
	}
	cCfg := toCString(string(rawCfg))
	defer C.free(unsafe.Pointer(cCfg))

	rt.ensureDrainRunning()
	boxHandle, unlock, err := b.acquire()
	if err != nil {
		return nil, err
	}

	result := make(chan handleResult[*C.RunnerRuntimeLogsReader], 1)
	handle := registerHandleForDispatch(cgo.NewHandle(result))
	var cerr C.CBoxliteError
	code := C.boxlite_internal_runner_logs_configure(
		boxHandle,
		cCfg,
		C.cbRunnerLogsConfigure(),
		handleToPtr(handle),
		&cerr,
	)
	unlock()
	if code != C.Ok {
		deleteHandleForDispatch(handle)
		return nil, freeError(&cerr)
	}

	dispose := func(ptr *C.RunnerRuntimeLogsReader) {
		if ptr != nil {
			C.boxlite_internal_runner_logs_free(ptr)
		}
	}

	select {
	case completed := <-result:
		if completed.err != nil {
			dispose(completed.value)
			return nil, completed.err
		}
		if completed.value == nil {
			return nil, nil
		}
		return &RunnerLogsReader{
			box:    b,
			reader: completed.value,
		}, nil
	case <-ctx.Done():
		abandonOwnedResult(result, handle, dispose)
		return nil, ctx.Err()
	case <-rt.closing:
		abandonOwnedResult(result, handle, dispose)
		return nil, ErrRuntimeClosed
	}
}

// NextBatch pulls the next processed batch. Returns (nil, io.EOF) after clean drain.
func (r *RunnerLogsReader) NextBatch(ctx context.Context) (*RunnerLogBatch, error) {
	if r == nil || r.box == nil || r.box.runtime == nil {
		return nil, io.EOF
	}
	rt := r.box.runtime
	select {
	case <-rt.closing:
		return nil, ErrRuntimeClosed
	default:
	}
	if err := ctx.Err(); err != nil {
		return nil, err
	}

	r.mu.Lock()
	if r.closed || r.reader == nil {
		r.mu.Unlock()
		return nil, io.EOF
	}
	readerPtr := r.reader
	rt.ensureDrainRunning()
	boxHandle, unlock, err := r.box.acquire()
	if err != nil {
		r.mu.Unlock()
		return nil, err
	}

	result := make(chan handleResult[*C.char], 1)
	handle := registerHandleForDispatch(cgo.NewHandle(result))
	var cerr C.CBoxliteError
	code := C.boxlite_internal_runner_logs_next_batch(
		boxHandle,
		readerPtr,
		C.cbRunnerLogsBatch(),
		handleToPtr(handle),
		&cerr,
	)
	unlock()
	r.mu.Unlock()

	if code != C.Ok {
		deleteHandleForDispatch(handle)
		return nil, freeError(&cerr)
	}

	dispose := func(value *C.char) {
		if value != nil {
			freeBoxliteString(value)
		}
	}

	select {
	case completed := <-result:
		defer dispose(completed.value)
		if completed.err != nil {
			return nil, completed.err
		}
		if completed.value == nil {
			return nil, io.EOF
		}
		var batch RunnerLogBatch
		if err := json.Unmarshal([]byte(cString(completed.value)), &batch); err != nil {
			return nil, &Error{Code: ErrInternal, Message: "invalid runtime log batch JSON"}
		}
		return &batch, nil
	case <-ctx.Done():
		abandonOwnedResult(result, handle, dispose)
		return nil, ctx.Err()
	case <-rt.closing:
		abandonOwnedResult(result, handle, dispose)
		return nil, ErrRuntimeClosed
	}
}

// Close aborts the Rust consumer and releases the guest subscription.
func (r *RunnerLogsReader) Close() error {
	if r == nil {
		return nil
	}
	r.mu.Lock()
	if r.closed {
		r.mu.Unlock()
		return nil
	}
	r.closed = true
	ptr := r.reader
	r.reader = nil
	r.mu.Unlock()
	if ptr != nil {
		C.boxlite_internal_runner_logs_free(ptr)
	}
	return nil
}

//export goBoxliteOnRunnerLogsConfigure
func goBoxliteOnRunnerLogsConfigure(
	reader *C.RunnerRuntimeLogsReader,
	errPtr *C.CBoxliteError,
	userData unsafe.Pointer,
) {
	handle := cgo.Handle(uintptr(userData))
	if !claimHandleForDispatch(handle) {
		if reader != nil {
			C.boxlite_internal_runner_logs_free(reader)
		}
		return
	}
	ch := handle.Value().(chan handleResult[*C.RunnerRuntimeLogsReader])
	handle.Delete()
	if errPtr != nil {
		if reader != nil {
			C.boxlite_internal_runner_logs_free(reader)
		}
		ch <- handleResult[*C.RunnerRuntimeLogsReader]{err: errorFromCError(errPtr)}
		return
	}
	ch <- handleResult[*C.RunnerRuntimeLogsReader]{value: reader}
}

//export goBoxliteOnRunnerLogsBatch
func goBoxliteOnRunnerLogsBatch(jsonStr *C.char, errPtr *C.CBoxliteError, userData unsafe.Pointer) {
	deliverOwnedString(jsonStr, errPtr, userData)
}
