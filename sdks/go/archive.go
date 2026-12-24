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
	"unsafe"
)

func validateArchiveArgument(value, parameter string, allowEmpty bool) error {
	if value == "" && !allowEmpty {
		return &Error{
			Code:    ErrInvalidArgument,
			Message: parameter + " must not be empty",
		}
	}
	if strings.IndexByte(value, 0) >= 0 {
		return &Error{
			Code:    ErrInvalidArgument,
			Message: parameter + " must not contain NUL bytes",
		}
	}
	return nil
}

func archiveNameCString(name string) (*C.char, func()) {
	if name == "" {
		return nil, func() {}
	}
	cName := toCString(name)
	return cName, func() {
		C.free(unsafe.Pointer(cName))
	}
}

func abandonOwnedResult[T any](result <-chan handleResult[T], handle cgo.Handle, dispose func(T)) {
	if claimHandleForDispatch(handle) {
		handle.Delete()
		return
	}

	go func() {
		completed := <-result
		dispose(completed.value)
	}()
}

// ExportOptions controls what is included in a box archive.
type ExportOptions struct {
	// IncludeMemory requests guest memory and VM state in addition to disk.
	IncludeMemory bool
}

// Export exports the box to a portable, disk-only .boxlite archive.
//
// If dest is a directory, Export creates the archive inside it and returns the
// actual archive file path selected by the backend.
//
// Export never deletes the archive. The caller owns the returned file and is
// responsible for retaining, moving, or deleting it.
func (b *Box) Export(ctx context.Context, dest string) (string, error) {
	return b.ExportWithOptions(ctx, dest, ExportOptions{})
}

// ExportWithOptions exports the box to a .boxlite archive with the given options.
// Destination handling and archive ownership are the same as for Export.
func (b *Box) ExportWithOptions(ctx context.Context, dest string, opts ExportOptions) (string, error) {
	return b.exportArchive(ctx, dest, func(box *C.CBoxHandle, path *C.char, data unsafe.Pointer, out *C.CBoxliteError) C.enum_BoxliteErrorCode {
		options := C.CExportOptions{include_memory: boolToCInt(opts.IncludeMemory)}
		return C.boxlite_box_export_with_options(box, path, &options, C.cbBoxExport(), data, out)
	})
}

type submitExport func(*C.CBoxHandle, *C.char, unsafe.Pointer, *C.CBoxliteError) C.enum_BoxliteErrorCode

func (b *Box) exportArchive(ctx context.Context, dest string, submit submitExport) (string, error) {
	if err := validateArchiveArgument(dest, "export destination", false); err != nil {
		return "", err
	}
	if err := ctx.Err(); err != nil {
		return "", err
	}

	b.runtime.ensureDrainRunning()

	cDest := toCString(dest)
	defer C.free(unsafe.Pointer(cDest))

	if err := ctx.Err(); err != nil {
		return "", err
	}

	boxHandle, unlock, err := b.acquire()
	if err != nil {
		return "", err
	}

	result := make(chan handleResult[*C.char], 1)
	handle := registerHandleForDispatch(cgo.NewHandle(result))

	var cError C.CBoxliteError
	code := submit(boxHandle, cDest, handleToPtr(handle), &cError)
	unlock()
	if code != C.Ok {
		deleteHandleForDispatch(handle)
		return "", freeError(&cError)
	}

	dispose := func(path *C.char) {
		if path != nil {
			freeBoxliteString(path)
		}
	}
	select {
	case completed := <-result:
		defer dispose(completed.value)
		if completed.err != nil {
			return "", completed.err
		}
		return cString(completed.value), nil
	case <-ctx.Done():
		abandonOwnedResult(result, handle, dispose)
		return "", ctx.Err()
	case <-b.runtime.closing:
		abandonOwnedResult(result, handle, dispose)
		return "", ErrRuntimeClosed
	}
}

// Import imports a .boxlite archive and returns a new, stopped box.
//
// Local runtimes treat caller-provided archives as trusted and preserve their
// complete configuration. REST runtimes upload the archive, and the server
// applies its untrusted-upload policy.
//
// An empty name leaves the imported box unnamed, matching Create without
// WithName. Import assigns a new box ID.
//
// Import never consumes or deletes archivePath. The caller owns the archive
// and is responsible for retaining, moving, or deleting it.
func (r *Runtime) Import(ctx context.Context, archivePath, name string) (*Box, error) {
	return r.importArchive(ctx, archivePath, name, func(file, candidate *C.char, data unsafe.Pointer, out *C.CBoxliteError) C.enum_BoxliteErrorCode {
		return C.boxlite_runtime_import(r.handle, file, candidate, C.cbRuntimeImport(), data, out)
	})
}

type submitImport func(*C.char, *C.char, unsafe.Pointer, *C.CBoxliteError) C.enum_BoxliteErrorCode

func (r *Runtime) importArchive(ctx context.Context, archivePath, name string, submit submitImport) (*Box, error) {
	if err := validateArchiveArgument(archivePath, "archive path", false); err != nil {
		return nil, err
	}
	if err := validateArchiveArgument(name, "import name", true); err != nil {
		return nil, err
	}
	if err := ctx.Err(); err != nil {
		return nil, err
	}

	r.ensureDrainRunning()

	cArchivePath := toCString(archivePath)
	defer C.free(unsafe.Pointer(cArchivePath))
	cName, freeName := archiveNameCString(name)
	defer freeName()

	result := make(chan handleResult[*C.CBoxHandle], 1)
	handle := registerHandleForDispatch(cgo.NewHandle(result))

	if err := ctx.Err(); err != nil {
		deleteHandleForDispatch(handle)
		return nil, err
	}

	var cError C.CBoxliteError
	code := submit(cArchivePath, cName, handleToPtr(handle), &cError)
	if code != C.Ok {
		deleteHandleForDispatch(handle)
		return nil, freeError(&cError)
	}

	dispose := func(handle *C.CBoxHandle) {
		if handle != nil {
			C.boxlite_box_free(handle)
		}
	}
	select {
	case completed := <-result:
		if completed.err != nil {
			dispose(completed.value)
			return nil, completed.err
		}
		return newBoxFromHandle(r, completed.value, name), nil
	case <-ctx.Done():
		abandonOwnedResult(result, handle, dispose)
		return nil, ctx.Err()
	case <-r.closing:
		abandonOwnedResult(result, handle, dispose)
		return nil, ErrRuntimeClosed
	}
}
