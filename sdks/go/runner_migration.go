//go:build boxlite_runner

package boxlite

/*
#include "bridge.h"
extern enum BoxliteErrorCode boxlite_internal_runner_check_image(
    CBoxliteImageHandle*, const char*, CBoxImagePullCb, void*, CBoxliteError*);
extern enum BoxliteErrorCode boxlite_internal_runner_migration_source(
    CBoxHandle*, CBoxMountCb, void*, CBoxliteError*);
extern enum BoxliteErrorCode boxlite_internal_runner_export(
    CBoxHandle*, const char*, CBoxExportCb, void*, CBoxliteError*);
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

// RunnerExport excludes host bindings and secret material from the disk transfer.
func (b *Box) RunnerExport(ctx context.Context, dest string) (string, error) {
	return b.exportArchive(ctx, dest, func(box *C.CBoxHandle, path *C.char, data unsafe.Pointer, out *C.CBoxliteError) C.enum_BoxliteErrorCode {
		return C.boxlite_internal_runner_export(box, path, C.cbBoxExport(), data, out)
	})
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
