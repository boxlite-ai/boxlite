package boxlite

/*
#include "bridge.h"
#include <stdlib.h>
*/
import "C"
import (
	"context"
	"encoding/json"
	"fmt"
	"unsafe"
)

// ResizeOptions specifies absolute resource targets for a box.
// An empty ResizeOptions queries the box's current resources without mutating it.
type ResizeOptions struct {
	CPUs       *float64 `json:"cpus,omitempty"`
	MemoryMiB  *uint32  `json:"memory_mib,omitempty"`
	DiskSizeGB *uint64  `json:"disk_size_gb,omitempty"`
}

// BoxResources describes the effective resource allocation of a box.
type BoxResources struct {
	DiskSizeGB              uint64   `json:"disk_size_gb"`
	MemoryMiB               *uint32  `json:"memory_mib,omitempty"`
	RequestedMemoryMiB      *uint32  `json:"requested_memory_mib,omitempty"`
	PluggedHotplugMemoryMiB *uint32  `json:"plugged_hotplug_memory_mib,omitempty"`
	BootMemoryMiB           *uint32  `json:"boot_memory_mib,omitempty"`
	PendingMemoryMiB        *uint32  `json:"pending_memory_mib,omitempty"`
	CPUs                    *float64 `json:"cpus,omitempty"`
}

// Resize applies absolute target CPU, memory, and/or root disk resources to a
// running or stopped Linux Native box, or queries current resources when options
// is empty.
func (b *Box) Resize(ctx context.Context, options ResizeOptions) (BoxResources, error) {
	payload, err := json.Marshal(options)
	if err != nil {
		return BoxResources{}, fmt.Errorf("marshal resize options: %w", err)
	}
	return callMounts[BoxResources](ctx, b, func(box *C.CBoxHandle, data unsafe.Pointer, cerr *C.CBoxliteError) C.enum_BoxliteErrorCode {
		cOpts := toCString(string(payload))
		defer C.free(unsafe.Pointer(cOpts))
		return C.boxlite_box_resize(box, cOpts, C.cbResize(), data, cerr)
	})
}

// ResizeRunning applies an absolute resource target only while the native Box
// is running. It is used by Runner guest-resize requests. Explicit SDK callers
// that need stopped-box offline resize should use Resize.
func (b *Box) ResizeRunning(ctx context.Context, options ResizeOptions) (BoxResources, error) {
	payload, err := json.Marshal(options)
	if err != nil {
		return BoxResources{}, fmt.Errorf("marshal resize options: %w", err)
	}
	return callMounts[BoxResources](ctx, b, func(box *C.CBoxHandle, data unsafe.Pointer, cerr *C.CBoxliteError) C.enum_BoxliteErrorCode {
		cOpts := toCString(string(payload))
		defer C.free(unsafe.Pointer(cOpts))
		return C.boxlite_box_resize_running(box, cOpts, C.cbResize(), data, cerr)
	})
}
