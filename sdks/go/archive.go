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

	var includeMemory C.int
	if opts.IncludeMemory {
		includeMemory = 1
	}
	cOptions := C.CExportOptions{include_memory: includeMemory}
	var cError C.CBoxliteError
	code := C.boxlite_box_export_with_options(
		boxHandle,
		cDest,
		&cOptions,
		C.cbBoxExport(),
		handleToPtr(handle),
		&cError,
	)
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
	return r.importArchive(ctx, archivePath, name, nil)
}

type runnerCheckpoint struct {
	attempt, image string
}

// ImportRunnerCheckpoint creates a protected local allocation. The Runner
// obtains the attempt and pinned image from the authorized control plane.
func (r *Runtime) ImportRunnerCheckpoint(ctx context.Context, archivePath, name, attempt, image string) (*Box, error) {
	if err := validateArchiveArgument(attempt, "attempt", false); err != nil {
		return nil, err
	}
	if err := validateArchiveArgument(image, "pinned image", false); err != nil {
		return nil, err
	}
	return r.importArchive(ctx, archivePath, name, &runnerCheckpoint{attempt, image})
}

func (r *Runtime) importArchive(ctx context.Context, archivePath, name string, checkpoint *runnerCheckpoint) (*Box, error) {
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
	var code C.enum_BoxliteErrorCode
	if checkpoint == nil {
		code = C.boxlite_runtime_import(r.handle, cArchivePath, cName, C.cbRuntimeImport(), handleToPtr(handle), &cError)
	} else {
		attempt, image := toCString(checkpoint.attempt), toCString(checkpoint.image)
		defer C.free(unsafe.Pointer(attempt))
		defer C.free(unsafe.Pointer(image))
		code = C.boxlite_runtime_import_runner_checkpoint(r.handle, cArchivePath, cName, attempt, image,
			C.cbRuntimeImport(), handleToPtr(handle), &cError)
	}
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
