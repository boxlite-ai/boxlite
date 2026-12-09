//go:build boxlite_runner

package boxlite

/*
#include "bridge.h"

typedef void (*RunnerSSHUsageCallback)(char*, CBoxliteError*, void*);
extern enum BoxliteErrorCode boxlite_internal_runner_ssh_take_usage(
    CBoxHandle*, RunnerSSHUsageCallback, void*, CBoxliteError*);
typedef struct RunnerSshUsageReader RunnerSshUsageReader;
extern RunnerSshUsageReader* boxlite_internal_runner_ssh_watch(CBoxHandle*);
extern void boxlite_internal_runner_ssh_watch_free(RunnerSshUsageReader*);
extern enum BoxliteErrorCode boxlite_internal_runner_ssh_watch_next(
    CBoxHandle*, RunnerSshUsageReader*, RunnerSSHUsageCallback, void*, CBoxliteError*);
extern void goBoxliteOnSSHUsage(char*, CBoxliteError*, void*);
static inline RunnerSSHUsageCallback cbSSHUsage(void) { return goBoxliteOnSSHUsage; }
*/
import "C"
import (
	"context"
	"encoding/json"
	"runtime/cgo"
	"unsafe"
)

// SSHUsageEvent is one accepted authentication, without keys or login names.
type SSHUsageEvent struct {
	ID           string `json:"id"`
	OccurredAtMS uint64 `json:"occurred_at_ms"`
}

// SSHUsageBatch drains the guest's bounded, volatile evidence buffer.
// DroppedTotal counts buffer overflow or contention since guest startup.
type SSHUsageBatch struct {
	Events       []SSHUsageEvent `json:"events"`
	DroppedTotal uint64          `json:"dropped_total"`
}

// RunnerTakeUsage reads and removes local guest evidence without starting the box.
// Only an explicit caller reads it; the SDK never sends it to an analytics service.
// A failed or canceled drain may lose evidence. REST runtimes and older guests
// return ErrUnsupported; a stopped or configured local box returns an empty batch.
func (s *SSH) RunnerTakeUsage(ctx context.Context) (*SSHUsageBatch, error) {
	return s.readUsage(ctx, nil)
}

// RunnerWatchUsage subscribes to the existing guest session until cancellation
// or disconnect. The callback receives validated batches serially.
func (s *SSH) RunnerWatchUsage(ctx context.Context, receive func(*SSHUsageBatch)) error {
	if receive == nil {
		return &Error{Code: ErrInvalidArgument, Message: "missing SSH usage receiver"}
	}
	if s == nil || s.box == nil || s.box.runtime == nil {
		return errBoxClosed
	}
	if err := ctx.Err(); err != nil {
		return err
	}
	handle, unlock, err := s.box.acquire()
	if err != nil {
		return err
	}
	reader := C.boxlite_internal_runner_ssh_watch(handle)
	unlock()
	defer C.boxlite_internal_runner_ssh_watch_free(reader)
	for {
		batch, err := s.readUsage(ctx, reader)
		if err != nil {
			return err
		}
		receive(batch)
	}
}

func (s *SSH) readUsage(ctx context.Context, reader *C.RunnerSshUsageReader) (*SSHUsageBatch, error) {
	if s == nil || s.box == nil || s.box.runtime == nil {
		return nil, errBoxClosed
	}
	rt := s.box.runtime
	select {
	case <-rt.closing:
		return nil, ErrRuntimeClosed
	default:
	}
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	rt.ensureDrainRunning()
	boxHandle, unlock, err := s.box.acquire()
	if err != nil {
		return nil, err
	}
	result := make(chan handleResult[*C.char], 1)
	handle := registerHandleForDispatch(cgo.NewHandle(result))
	var cerr C.CBoxliteError
	var code C.enum_BoxliteErrorCode
	if reader == nil {
		code = C.boxlite_internal_runner_ssh_take_usage(boxHandle, C.cbSSHUsage(), handleToPtr(handle), &cerr)
	} else {
		code = C.boxlite_internal_runner_ssh_watch_next(boxHandle, reader, C.cbSSHUsage(), handleToPtr(handle), &cerr)
	}
	unlock()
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
		var batch SSHUsageBatch
		if err := json.Unmarshal([]byte(cString(completed.value)), &batch); err != nil {
			return nil, &Error{Code: ErrInternal, Message: "invalid SSH usage response"}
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

//export goBoxliteOnSSHUsage
func goBoxliteOnSSHUsage(json *C.char, errPtr *C.CBoxliteError, userData unsafe.Pointer) {
	deliverOwnedString(json, errPtr, userData)
}
