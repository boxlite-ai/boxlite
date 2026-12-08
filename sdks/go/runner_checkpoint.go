//go:build boxlite_runner

package boxlite

/*
#include "bridge.h"
#include <stdlib.h>
#include <stdint.h>
extern enum BoxliteErrorCode boxlite_internal_runner_import_checkpoint(
    CBoxliteRuntime*, const char*, const char*, const char*, const char*, const char*, int64_t,
    CRuntimeImportCb, void*, CBoxliteError*);
*/
import "C"

import (
	"context"
	"unsafe"
)

// ImportCheckpoint identifies a local Runner's authorized immutable capture independently of its per-Box manifest.
func (r *Runtime) ImportCheckpoint(ctx context.Context, path, name, scope, version, archiveSHA string, generation int64) (*Box, error) {
	if err := validateArchiveArgument(scope, "checkpoint scope", false); err != nil {
		return nil, err
	}
	if err := validateArchiveArgument(version, "checkpoint version", false); err != nil {
		return nil, err
	}
	cScope, cVersion := toCString(scope), toCString(version)
	checksum := toCString(archiveSHA)
	defer C.free(unsafe.Pointer(checksum))
	defer C.free(unsafe.Pointer(cScope))
	defer C.free(unsafe.Pointer(cVersion))
	return r.importArchive(ctx, path, name, func(path, name *C.char, user unsafe.Pointer, out *C.CBoxliteError) C.enum_BoxliteErrorCode {
		return C.boxlite_internal_runner_import_checkpoint(r.handle, path, name, cScope, cVersion, checksum, C.int64_t(generation), C.cbRuntimeImport(), user, out)
	})
}
