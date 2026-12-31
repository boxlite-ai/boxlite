//go:build boxlite_runner

package boxlite

/*
#include "runner_bridge.h"
#include <stdlib.h>
*/
import "C"
import (
	"context"
	"runtime/cgo"
	"unsafe"
)

// RunnerNetworkPolicy is the platform-resolved network policy a trusted
// Runner hands every managed create and restore task. It is not a public
// option: Runner HTTP requests never set it, only trusted job payloads do.
// Zero means unlimited; the runtime validates the combination and rejects a
// non-zero policy for a Box without network.
type RunnerNetworkPolicy struct {
	TxKbps               uint64
	RxKbps               uint64
	TxBurstBytes         uint64
	RxBurstBytes         uint64
	TxPps                uint64
	RxPps                uint64
	MaxActiveConnections uint64
	MaxNewCps            uint64
	CpsBurst             uint64
}

func (p RunnerNetworkPolicy) toC() C.CNetworkPolicy {
	return C.CNetworkPolicy{
		tx_kbps:                C.uint64_t(p.TxKbps),
		rx_kbps:                C.uint64_t(p.RxKbps),
		tx_burst_bytes:         C.uint64_t(p.TxBurstBytes),
		rx_burst_bytes:         C.uint64_t(p.RxBurstBytes),
		tx_pps:                 C.uint64_t(p.TxPps),
		rx_pps:                 C.uint64_t(p.RxPps),
		max_active_connections: C.uint64_t(p.MaxActiveConnections),
		max_new_cps:            C.uint64_t(p.MaxNewCps),
		cps_burst:              C.uint64_t(p.CpsBurst),
	}
}

// StartWithLimits reserves capacity on cold boot. Zero selects the local default.
func (b *Box) StartWithLimits(ctx context.Context, cpus uint8, memoryMiB uint32) error {
	if cpus == 0 && memoryMiB == 0 {
		return b.Start(ctx)
	}
	return b.start(ctx, func(handle *C.CBoxHandle, data unsafe.Pointer, err *C.CBoxliteError) C.enum_BoxliteErrorCode {
		return C.boxlite_internal_runner_start(handle, C.uint8_t(cpus), C.uint32_t(memoryMiB), C.cbStartBox(), data, err)
	})
}

// RunnerCreate persists the replacement key and policy with a fresh native Box.
func (r *Runtime) RunnerCreate(ctx context.Context, image, key string, policy RunnerNetworkPolicy, opts ...BoxOption) (*Box, error) {
	if err := validateArchiveArgument(key, "restore key", false); err != nil {
		return nil, err
	}
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	cfg := &boxConfig{}
	for _, option := range opts {
		option(cfg)
	}
	options, err := buildCOptions(image, cfg)
	if err != nil {
		return nil, err
	}
	origin := toCString(key)
	defer C.free(unsafe.Pointer(origin))
	cPolicy := policy.toC()
	r.ensureDrainRunning()
	result := make(chan handleResult[*C.CBoxHandle], 1)
	handle := registerHandleForDispatch(cgo.NewHandle(result))
	var cerr C.CBoxliteError
	if C.boxlite_internal_runner_create(r.handle, options, origin, &cPolicy, C.cbCreateBox(), handleToPtr(handle), &cerr) != C.Ok {
		deleteHandleForDispatch(handle)
		C.boxlite_options_free(options)
		return nil, freeError(&cerr)
	}

	// Only a fresh replacement can arrive on this callback, never an adopted Box.
	select {
	case completed := <-result:
		if completed.err != nil {
			return nil, completed.err
		}
		return newBoxFromHandle(r, completed.value, cfg.name), nil
	case <-ctx.Done():
		abandonAsync(result, handle, r.closing, r.forceRemoveOrphanBox)
		return nil, ctx.Err()
	case <-r.closing:
		abandonAsync(result, handle, r.closing, r.forceRemoveOrphanBox)
		return nil, ErrRuntimeClosed
	}
}

// RunnerRestore supplies provenance and policy from a trusted restore request,
// both outside the archive: the policy replaces the archived bandwidth before
// validation. Every attempt of one operation must pass the same policy.
func (r *Runtime) RunnerRestore(ctx context.Context, path, name, key string, policy RunnerNetworkPolicy) (*Box, error) {
	if err := validateArchiveArgument(key, "restore key", false); err != nil {
		return nil, err
	}
	origin := toCString(key)
	defer C.free(unsafe.Pointer(origin))
	cPolicy := policy.toC()
	return r.importArchive(ctx, path, name, func(file, candidate *C.char, data unsafe.Pointer, out *C.CBoxliteError) C.enum_BoxliteErrorCode {
		return C.boxlite_internal_runner_restore(r.handle, file, candidate, origin, &cPolicy, C.cbRuntimeImport(), data, out)
	})
}

// RunnerGetOrCreate is GetOrCreate for a trusted Runner task. A Box this call
// creates persists the policy; an adopted Box keeps its saved configuration.
func (r *Runtime) RunnerGetOrCreate(ctx context.Context, image string, policy RunnerNetworkPolicy, opts ...BoxOption) (*Box, bool, error) {
	cPolicy := policy.toC()
	return r.getOrCreate(ctx, image, opts, func(options *C.CBoxliteOptions, handle cgo.Handle, cerr *C.CBoxliteError) C.enum_BoxliteErrorCode {
		return C.boxlite_internal_runner_get_or_create(r.handle, options, &cPolicy, C.cbGetOrCreateBox(), handleToPtr(handle), cerr)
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
