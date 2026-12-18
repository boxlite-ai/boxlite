//go:build boxlite_runner

package boxlite

/*
#include "bridge.h"
#include <stdlib.h>
extern enum BoxliteErrorCode boxlite_internal_runner_restore(
    CBoxliteRuntime*, const char*, const char*, const char*, CRuntimeImportCb, void*, CBoxliteError*);
extern bool boxlite_internal_runner_matches_restore(CBoxHandle*, const char*);
*/
import "C"
import (
	"context"
	"unsafe"
)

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
