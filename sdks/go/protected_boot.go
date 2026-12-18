//go:build unix

package boxlite

/*
#include "bridge.h"
#include <stdlib.h>
*/
import "C"

import (
	"context"
	"encoding/json"
	"unsafe"
)

// ProtectedBootOperation belongs to the trusted local Runner protocol.
type ProtectedBootOperation uint8

const (
	ProtectedBootStart ProtectedBootOperation = iota
	ProtectedBootRead
	ProtectedBootRetire
	protectedBootCheck
	ProtectedBootReleaseGate
	ProtectedBootSealGate
	ProtectedOutboundControl
	ProtectedRemoveRetiredAllocation
	protectedAllocationRead
	ProtectedStopAndRetire
	RunnerStampedOutbound
)

// RunnerProtectedBoot invokes the local bootstrap ABI. Transport authority and
// the deployment resolver pin are checked by the Runner before calling it.
func (b *Box) RunnerProtectedBoot(ctx context.Context, operation ProtectedBootOperation, request any) (json.RawMessage, error) {
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	var input *C.char
	if request != nil {
		data, err := json.Marshal(request)
		if err != nil {
			return nil, err
		}
		data = append(data, 0)
		input = (*C.char)(C.CBytes(data))
		clear(data)
		defer C.free(unsafe.Pointer(input))
	}
	handle, unlock, err := b.acquire()
	if err != nil {
		return nil, err
	}
	defer unlock()
	var output *C.char
	var failure C.CBoxliteError
	if C.boxlite_runner_protected_boot(handle, C.uint8_t(operation), input, &output, &failure) != C.Ok {
		return nil, freeError(&failure)
	}
	defer C.boxlite_free_string(output)
	if output == nil {
		return nil, &Error{Code: ErrInvalidState, Message: "protected boot response is missing"}
	}
	return json.RawMessage(C.GoString(output)), nil
}

// RunnerRemoveRetired removes the exact epoch after protected termination.
// An idempotent retry can read the durable retirement receipt after removal.
func (r *Runtime) RunnerRemoveRetired(ctx context.Context, boxID string, request any) (json.RawMessage, error) {
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	data, err := json.Marshal(request)
	if err != nil {
		return nil, err
	}
	id := toCString(boxID)
	defer C.free(unsafe.Pointer(id))
	input := toCString(string(data))
	defer C.free(unsafe.Pointer(input))
	var output *C.char
	var failure C.CBoxliteError
	// Marshal may run caller code. Borrow the handle only for the native call,
	// under the same lock Close uses to stop admission and free the runtime.
	r.agentMu.RLock()
	defer r.agentMu.RUnlock()
	if r.agentClosed || r.handle == nil {
		return nil, ErrRuntimeClosed
	}
	if C.boxlite_runner_remove_retired(r.handle, id, input, &output, &failure) != C.Ok {
		return nil, freeError(&failure)
	}
	defer C.boxlite_free_string(output)
	if output == nil {
		return nil, &Error{Code: ErrInvalidState, Message: "protected removal receipt is missing"}
	}
	return json.RawMessage(C.GoString(output)), nil
}

// HasRunnerProtection guards legacy destructive operations without booting a Guest.
func (b *Box) HasRunnerProtection(ctx context.Context) (bool, error) {
	result, err := b.RunnerProtectedBoot(ctx, protectedBootCheck, nil)
	if err != nil {
		return false, err
	}
	var protected bool
	err = json.Unmarshal(result, &protected)
	return protected, err
}

// RunnerAllocation reads the immutable allocation attempt without opening the guest.
func (b *Box) RunnerAllocation(ctx context.Context) (string, error) {
	result, err := b.RunnerProtectedBoot(ctx, protectedAllocationRead, nil)
	if err != nil {
		return "", err
	}
	var attempt string
	err = json.Unmarshal(result, &attempt)
	return attempt, err
}
