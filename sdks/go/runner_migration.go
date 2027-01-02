//go:build boxlite_runner

package boxlite

/*
#include "bridge.h"
#include <stdlib.h>
extern enum BoxliteErrorCode boxlite_internal_runner_check_image(
    CBoxliteImageHandle*, const char*, CBoxImagePullCb, void*, CBoxliteError*);
extern enum BoxliteErrorCode boxlite_internal_runner_migration_source(
    CBoxHandle*, CBoxMountCb, void*, CBoxliteError*);
extern enum BoxliteErrorCode boxlite_internal_runner_capture(
    CBoxHandle*, const char*, const char*, CBoxExportCb, void*, CBoxliteError*);
extern enum BoxliteErrorCode boxlite_internal_runner_migration_guard(
    CBoxHandle*, const char*, const char*, CBoxMountCb, void*, CBoxliteError*);
*/
import "C"
import (
	"context"
	"encoding/json"
	"unsafe"
)

// RunnerCheckImage verifies the platform manifest and restart defaults for a migration.
func (i *Images) RunnerCheckImage(ctx context.Context, pin string) error {
	_, err := i.pullImage(ctx, pin, func(handle *C.CBoxliteImageHandle, ref *C.char, data unsafe.Pointer, out *C.CBoxliteError) C.enum_BoxliteErrorCode {
		return C.boxlite_internal_runner_check_image(handle, ref, C.cbImagePull(), data, out)
	})
	return err
}

// RunnerMigrationSource inspects bindings and the local restart pin without starting the Box.
func (b *Box) RunnerMigrationSource(ctx context.Context) (map[string]json.RawMessage, error) {
	return callMounts[map[string]json.RawMessage](ctx, b, func(box *C.CBoxHandle, data unsafe.Pointer, cerr *C.CBoxliteError) C.enum_BoxliteErrorCode {
		return C.boxlite_internal_runner_migration_source(box, C.cbMount(), data, cerr)
	})
}

// RunnerExport keeps the source offline for key and excludes host bindings and secrets.
func (b *Box) RunnerExport(ctx context.Context, dest, key string) (string, error) {
	if err := validateArchiveArgument(key, "migration key", false); err != nil {
		return "", err
	}
	return b.exportArchive(ctx, dest, func(box *C.CBoxHandle, path *C.char, data unsafe.Pointer, out *C.CBoxliteError) C.enum_BoxliteErrorCode {
		transfer := toCString(key)
		defer C.free(unsafe.Pointer(transfer))
		return C.boxlite_internal_runner_capture(box, path, transfer, C.cbBoxExport(), data, out)
	})
}

// RunnerCheckStart checks for a transfer before changing local mounts or mappings.
func (b *Box) RunnerCheckStart(ctx context.Context) error {
	return b.migrationGuard(ctx, "start", "")
}

// RunnerCheckMigration verifies that this transfer still owns the offline source.
func (b *Box) RunnerCheckMigration(ctx context.Context, key string) error {
	return b.migrationGuard(ctx, "check", key)
}

// RunnerReleaseMigration permits starts after rollback of the matching transfer.
func (b *Box) RunnerReleaseMigration(ctx context.Context, key string) error {
	return b.migrationGuard(ctx, "release", key)
}

// RunnerRemoveMigration removes the matching offline source after handoff.
func (b *Box) RunnerRemoveMigration(ctx context.Context, key string) error {
	return b.migrationGuard(ctx, "remove", key)
}

func (b *Box) migrationGuard(ctx context.Context, action, key string) error {
	if err := validateArchiveArgument(key, "migration key", action == "start"); err != nil {
		return err
	}
	_, err := callMounts[struct{}](ctx, b, func(box *C.CBoxHandle, data unsafe.Pointer, out *C.CBoxliteError) C.enum_BoxliteErrorCode {
		op, transfer := toCString(action), toCString(key)
		defer C.free(unsafe.Pointer(op))
		defer C.free(unsafe.Pointer(transfer))
		return C.boxlite_internal_runner_migration_guard(box, op, transfer, C.cbMount(), data, out)
	})
	return err
}

// RunnerMigrate imports a disk with independently authorized mounts and secrets.
func (r *Runtime) RunnerMigrate(ctx context.Context, path, name, key, image string, bindings ...BoxOption) (*Box, error) {
	cfg := &boxConfig{}
	for _, option := range bindings {
		option(cfg)
	}
	options, err := buildCOptions(image, cfg)
	if err != nil {
		return nil, err
	}
	defer C.boxlite_options_free(options)
	return r.runnerRestore(ctx, path, name, key, options)
}
