//go:build boxlite_runner

package boxlite

/*
#include "bridge.h"
#include <stdlib.h>
extern enum BoxliteErrorCode boxlite_internal_runner_create(
    CBoxliteRuntime*, CBoxliteOptions*, const char*, CBoxCreateBoxCb, void*, CBoxliteError*);
extern enum BoxliteErrorCode boxlite_internal_runner_restore(
    CBoxliteRuntime*, const char*, const char*, const char*, CRuntimeImportCb, void*, CBoxliteError*);
extern bool boxlite_internal_runner_matches_restore(CBoxHandle*, const char*);
extern bool boxlite_internal_runner_restore_state(CBoxHandle*, const char*, bool*);
*/
import "C"
import (
	"context"
	"runtime/cgo"
	"unsafe"
)

// RunnerCreate persists the replacement key with a fresh native Box.
func (r *Runtime) RunnerCreate(ctx context.Context, image, key string, opts ...BoxOption) (*Box, error) {
	if err := validateArchiveArgument(key, "restore key", false); err != nil {
		return nil, err
	}
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	cfg := &boxConfig{}
	for _, option := range opts {
		option(cfg)
	}
	options, err := buildCOptions(image, cfg)
	if err != nil {
		return nil, err
	}
	origin := toCString(key)
	defer C.free(unsafe.Pointer(origin))
	r.ensureDrainRunning()
	result := make(chan handleResult[*C.CBoxHandle], 1)
	handle := registerHandleForDispatch(cgo.NewHandle(result))
	var cerr C.CBoxliteError
	if C.boxlite_internal_runner_create(r.handle, options, origin, C.cbCreateBox(), handleToPtr(handle), &cerr) != C.Ok {
		deleteHandleForDispatch(handle)
		C.boxlite_options_free(options)
		return nil, freeError(&cerr)
	}

	// Only a fresh replacement can arrive on this callback, never an adopted Box.
	select {
	case completed := <-result:
		if completed.err != nil {
			return nil, completed.err
		}
		return newBoxFromHandle(r, completed.value, cfg.name), nil
	case <-ctx.Done():
		abandonAsync(result, handle, r.closing, r.forceRemoveOrphanBox)
		return nil, ctx.Err()
	case <-r.closing:
		abandonAsync(result, handle, r.closing, r.forceRemoveOrphanBox)
		return nil, ErrRuntimeClosed
	}
}

// RunnerRestore supplies provenance from a trusted restore request, outside the archive.
func (r *Runtime) RunnerRestore(ctx context.Context, path, name, key string) (*Box, error) {
	if err := validateArchiveArgument(key, "restore key", false); err != nil {
		return nil, err
	}
	origin := toCString(key)
	defer C.free(unsafe.Pointer(origin))
	return r.importArchive(ctx, path, name, func(file, candidate *C.char, data unsafe.Pointer, out *C.CBoxliteError) C.enum_BoxliteErrorCode {
		return C.boxlite_internal_runner_restore(r.handle, file, candidate, origin, C.cbRuntimeImport(), data, out)
	})
}

// RunnerMatchesRestore checks the exact native row without starting the Box.
func (b *Box) RunnerMatchesRestore(key string) bool {
	if validateArchiveArgument(key, "restore key", false) != nil {
		return false
	}
	handle, release, err := b.acquire()
	if err != nil {
		return false
	}
	defer release()
	origin := toCString(key)
	defer C.free(unsafe.Pointer(origin))
	return bool(C.boxlite_internal_runner_matches_restore(handle, origin))
}

// RunnerRestoreState verifies provenance and reads the pending-memory flag together.
func (b *Box) RunnerRestoreState(key string) (pending, verified bool) {
	if validateArchiveArgument(key, "restore key", false) != nil {
		return false, false
	}
	handle, release, err := b.acquire()
	if err != nil {
		return false, false
	}
	defer release()
	origin := toCString(key)
	defer C.free(unsafe.Pointer(origin))
	var memory C.bool
	ok := C.boxlite_internal_runner_restore_state(handle, origin, &memory)
	return bool(memory), bool(ok)
}
