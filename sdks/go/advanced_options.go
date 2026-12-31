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

// Vmm selects the VMM backend used to run a box.
type Vmm string

const (
	// VmmLibkrun selects the default libkrun VMM backend.
	VmmLibkrun Vmm = "libkrun"
	// VmmNative selects the native BoxLite VMM backend.
	VmmNative Vmm = "native"
)

// ContainerCapabilities is the requested Linux capability policy.
// Capability names may be written with or without the CAP_ prefix.
type ContainerCapabilities struct {
	Add  []string
	Drop []string
}

// NetworkRateLimit caps the bandwidth of a box's network interface, in
// kilobits per second, from the box's point of view: TxKbps is what the box
// sends (guest to internet), RxKbps is what reaches it (internet to guest).
//
// Zero leaves a direction unset. Burst allowances, packet-rate and connection
// limits are platform policy and have no field here.
type NetworkRateLimit struct {
	TxKbps uint64
	RxKbps uint64
}

// SetNetworkRateLimit sets the bandwidth caps for subsequently created boxes.
// A zero-valued limit clears any previously set caps. A value the bridge cannot
// represent fails with ErrInvalidArgument and leaves the previous caps unchanged.
//
// Against a local runtime an unset direction is uncapped; against a hosted
// server it inherits the organisation's limit, and a cap above that limit
// fails the create.
func (a *AdvancedBoxOptions) SetNetworkRateLimit(limit NetworkRateLimit) error {
	if a == nil || a.handle == nil {
		return fmt.Errorf("boxlite: advanced options handle is closed")
	}
	cLimit := C.CNetworkRateLimit{
		tx_kbps: C.uint64_t(limit.TxKbps),
		rx_kbps: C.uint64_t(limit.RxKbps),
	}
	var cerr C.CBoxliteError
	if C.boxlite_advanced_options_set_network_rate_limit(a.handle, &cLimit, &cerr) != C.Ok {
		return freeError(&cerr)
	}
	return nil
}

// SetVmm selects the VMM backend for subsequently created boxes.
// An empty vmm ("") resets the selection to the runtime default (VmmLibkrun).
// Invalid VMM names fail without modifying the previous selection.
func (a *AdvancedBoxOptions) SetVmm(vmm Vmm) error {
	if a == nil || a.handle == nil {
		return fmt.Errorf("boxlite: advanced options handle is closed")
	}
	if strings.IndexByte(string(vmm), 0) >= 0 {
		return &Error{Code: ErrInvalidArgument, Message: "vmm cannot contain NUL"}
	}
	cVmm := toCString(string(vmm))
	defer C.free(unsafe.Pointer(cVmm))
	var cerr C.CBoxliteError
	if C.boxlite_advanced_options_set_vmm(a.handle, cVmm, &cerr) != C.Ok {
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
