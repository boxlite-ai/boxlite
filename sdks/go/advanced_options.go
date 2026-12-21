// AdvancedBoxOptions groups box-level capability and security knobs under one
// handle, mirroring core `BoxOptions.advanced`.
//
// Build it via `NewAdvancedBoxOptions`, configure capabilities or security,
// and pass it to `runtime.Create(..., WithAdvancedOptions(adv))`.
//
//	adv, _ := boxlite.NewAdvancedBoxOptions()
//	defer adv.Close()
//	adv.SetSecurityEnabled(false) // opt out of the sandbox
//	box, _ := runtime.Create(ctx, "alpine:latest", boxlite.WithAdvancedOptions(adv))

package boxlite

/*
#include "boxlite.h"
#include <stdlib.h>
*/
import "C"

import (
	"fmt"
	"runtime"
	"strings"
	"unsafe"
)

// Engine selects the VMM engine used to run a box.
type Engine string

const (
	// EngineLibkrun selects the default libkrun VMM engine.
	EngineLibkrun Engine = "libkrun"
	// EngineNative selects the native BoxLite VMM engine.
	EngineNative Engine = "native"
)

// ContainerCapabilities is the requested Linux capability policy.
// Capability names may be written with or without the CAP_ prefix.
type ContainerCapabilities struct {
	Add  []string
	Drop []string
}

// SetEngine selects the VMM engine for subsequently created boxes.
// An empty engine ("") resets the selection to the runtime default (EngineLibkrun).
// Invalid engine names fail without modifying the previous selection.
func (a *AdvancedBoxOptions) SetEngine(engine Engine) error {
	if a == nil || a.handle == nil {
		return fmt.Errorf("boxlite: advanced options handle is closed")
	}
	if strings.IndexByte(string(engine), 0) >= 0 {
		return &Error{Code: ErrInvalidArgument, Message: "engine cannot contain NUL"}
	}
	cEngine := toCString(string(engine))
	defer C.free(unsafe.Pointer(cEngine))
	var cerr C.CBoxliteError
	if C.boxlite_advanced_options_set_engine(a.handle, cEngine, &cerr) != C.Ok {
		return freeError(&cerr)
	}
	return nil
}

// SetNestedVirtualization selects nesting when creating a box. The runtime
// must authorize "nested-virtualization"; restart retains the saved value.
func (a *AdvancedBoxOptions) SetNestedVirtualization(enabled bool) error {
	if a == nil || a.handle == nil {
		return fmt.Errorf("boxlite: advanced options handle is closed")
	}
	if C.boxlite_advanced_options_set_nested_virtualization(a.handle, boolToCInt(enabled)) != C.Ok {
		return fmt.Errorf("boxlite: invalid advanced options handle")
	}
	return nil
}

// SetKernelPath selects a local kernel file (RC). The runtime must explicitly
// enable "custom-kernel" with WithExperimentalFeatures, including on restart.
func (a *AdvancedBoxOptions) SetKernelPath(path string) error {
	if a == nil || a.handle == nil {
		return fmt.Errorf("boxlite: advanced options handle is closed")
	}
	if strings.IndexByte(path, 0) >= 0 {
		return fmt.Errorf("boxlite: kernel path cannot contain NUL")
	}
	cPath := toCString(path)
	defer C.free(unsafe.Pointer(cPath))
	var cerr C.CBoxliteError
	if C.boxlite_advanced_options_set_kernel_path(a.handle, cPath, &cerr) != C.Ok {
		return freeError(&cerr)
	}
	return nil
}

// AdvancedBoxOptions is the Go-side handle for a `CAdvancedBoxOptions`.
// Construct via `NewAdvancedBoxOptions`; release via `Close` once it has
// been attached to a box (or you no longer need it).
type AdvancedBoxOptions struct {
	handle       *C.CAdvancedBoxOptions
	capabilities ContainerCapabilities
}

// NewAdvancedBoxOptions allocates an advanced-options handle initialized to
// the defaults (secure-by-default security profile, mount isolation off, no
// health check).
func NewAdvancedBoxOptions() (*AdvancedBoxOptions, error) {
	var raw *C.CAdvancedBoxOptions
	var cerr C.CBoxliteError
	if code := C.boxlite_advanced_options_new(&raw, &cerr); code != C.Ok {
		return nil, errorFromCError(&cerr)
	}
	a := &AdvancedBoxOptions{handle: raw}
	runtime.SetFinalizer(a, func(a *AdvancedBoxOptions) { a.Close() })
	return a, nil
}

// SetSecurityEnabled toggles the box's sandbox. true selects the fully-isolated
// profile (the default when never set); false selects the explicit opt-out
// (master switch off, every sub-protection off — for debugging or environments
// that genuinely can't sandbox). Nil receiver is a no-op.
func (a *AdvancedBoxOptions) SetSecurityEnabled(enabled bool) {
	if a == nil || a.handle == nil {
		return
	}
	C.boxlite_advanced_options_set_security_enabled(a.handle, boolToCInt(enabled))
}

// SetCapabilities replaces advanced.capabilities for subsequently created
// boxes. The input slices are copied; callers may safely reuse or mutate them
// after this method returns.
func (a *AdvancedBoxOptions) SetCapabilities(capabilities ContainerCapabilities) error {
	if a == nil || a.handle == nil {
		return fmt.Errorf("boxlite: advanced options handle is closed")
	}
	if err := validateCapabilities("advanced.capabilities.add", capabilities.Add); err != nil {
		return err
	}
	if err := validateCapabilities("advanced.capabilities.drop", capabilities.Drop); err != nil {
		return err
	}

	add, addCount := toCStringArray(capabilities.Add)
	addCode := C.boxlite_advanced_options_set_capabilities_add(a.handle, add, C.int(addCount))
	freeCStringArray(add, addCount)
	if addCode != C.Ok {
		return fmt.Errorf("boxlite: invalid advanced.capabilities.add")
	}

	drop, dropCount := toCStringArray(capabilities.Drop)
	dropCode := C.boxlite_advanced_options_set_capabilities_drop(a.handle, drop, C.int(dropCount))
	freeCStringArray(drop, dropCount)
	if dropCode != C.Ok {
		return fmt.Errorf("boxlite: invalid advanced.capabilities.drop")
	}

	a.capabilities = ContainerCapabilities{
		Add:  append([]string(nil), capabilities.Add...),
		Drop: append([]string(nil), capabilities.Drop...),
	}
	return nil
}

// SetPrivileged enables privileged operation inside the guest. It does not
// disable the runner's VM sandbox. Explicit capability policies conflict with it.
func (a *AdvancedBoxOptions) SetPrivileged(enabled bool) error {
	if a == nil || a.handle == nil {
		return fmt.Errorf("boxlite: advanced options handle is closed")
	}
	if C.boxlite_advanced_options_set_privileged(a.handle, boolToCInt(enabled)) != C.Ok {
		return fmt.Errorf("boxlite: privileged conflicts with explicit capabilities")
	}
	return nil
}

// Close releases the underlying CAdvancedBoxOptions. Idempotent.
func (a *AdvancedBoxOptions) Close() {
	if a == nil || a.handle == nil {
		return
	}
	C.boxlite_advanced_options_free(a.handle)
	a.handle = nil
	a.capabilities = ContainerCapabilities{}
	runtime.SetFinalizer(a, nil)
}
