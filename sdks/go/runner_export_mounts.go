//go:build boxlite_runner

package boxlite

/*
#include "bridge.h"
extern enum BoxliteErrorCode boxlite_internal_runner_export_mounts(
    CBoxHandle*, CBoxMountCb, void*, CBoxliteError*);
*/
import "C"
import (
	"context"
	"encoding/json"
	"unsafe"
)

// RunnerExportMounts reads the mount fields of a local disk export without
// copying the disk or starting the Box. The host paths stay on this Runner.
func (m *Mount) RunnerExportMounts(ctx context.Context) (map[string]json.RawMessage, error) {
	return callMounts[map[string]json.RawMessage](ctx, m.box, func(box *C.CBoxHandle, data unsafe.Pointer, cerr *C.CBoxliteError) C.enum_BoxliteErrorCode {
		return C.boxlite_internal_runner_export_mounts(box, C.cbMount(), data, cerr)
	})
}
