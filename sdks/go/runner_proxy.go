//go:build boxlite_runner

package boxlite

/*
#include "bridge.h"
#include <stdlib.h>
extern char* boxlite_internal_runner_proxy(CBoxHandle*, const char*, CBoxliteError*);
*/
import "C"
import (
	"context"
	"encoding/json"
	"errors"
	"unsafe"
)

// RunnerProxy holds the native handle until the operation finishes. A caller
// losing its connection must not free the handle halfway through a switch.
func (b *Box) RunnerProxy(ctx context.Context, request json.RawMessage) (json.RawMessage, error) {
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	if !json.Valid(request) {
		return nil, errors.New("invalid proxy operation")
	}
	handle, release, err := b.acquire()
	if err != nil {
		return nil, err
	}
	defer release()
	input := C.CString(string(request))
	defer C.free(unsafe.Pointer(input))
	var cerr C.CBoxliteError
	proof := C.boxlite_internal_runner_proxy(handle, input, &cerr)
	if proof == nil {
		if err := freeError(&cerr); err != nil {
			return nil, err
		}
		return nil, errors.New("missing proxy receipt")
	}
	defer C.boxlite_free_string(proof)
	return json.RawMessage(C.GoString(proof)), nil
}
