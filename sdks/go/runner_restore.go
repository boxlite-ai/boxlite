//go:build boxlite_runner

package boxlite

/*
#include "bridge.h"
#include <stdlib.h>
extern enum BoxliteErrorCode boxlite_internal_runner_start(
    CBoxHandle*, uint8_t, uint32_t, CBoxStartBoxCb, void*, CBoxliteError*);
extern enum BoxliteErrorCode boxlite_internal_runner_create(
    CBoxliteRuntime*, CBoxliteOptions*, const char*, CBoxCreateBoxCb, void*, CBoxliteError*);
extern enum BoxliteErrorCode boxlite_internal_runner_restore(
    CBoxliteRuntime*, const char*, const char*, const char*, CRuntimeImportCb, void*, CBoxliteError*);
extern bool boxlite_internal_runner_matches_restore(CBoxHandle*, const char*);
*/
import "C"
import (
	"context"
	"runtime/cgo"
	"unsafe"
)

// RunnerBootLimits carries the organization's effective limits for one boot job.
type RunnerBootLimits struct {
	CPUs      uint8  `json:"cpus"`
	MemoryMiB uint32 `json:"memoryMib"`
}

// WithContext scopes the reservation to this job, including its first Start after Create.
func (limits RunnerBootLimits) WithContext(ctx context.Context) context.Context {
	if limits == (RunnerBootLimits{}) {
		return ctx
	}
	return context.WithValue(ctx, runnerStartKey{}, runnerStart(func(handle *C.CBoxHandle, cb C.CBoxStartBoxCb, data unsafe.Pointer, err *C.CBoxliteError) C.enum_BoxliteErrorCode {
		return C.boxlite_internal_runner_start(handle, C.uint8_t(limits.CPUs), C.uint32_t(limits.MemoryMiB), cb, data, err)
	}))
}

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
