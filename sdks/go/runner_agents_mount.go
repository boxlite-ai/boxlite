//go:build boxlite_runner

package boxlite

/*
#include "bridge.h"
extern void boxlite_internal_runner_agents(CBoxliteOptions*);
extern int boxlite_internal_runner_agent_mount(const CBoxHandle*);
extern enum BoxliteErrorCode boxlite_internal_runner_import(CBoxliteRuntime*, const char*, const char*, CRuntimeImportCb, void*, CBoxliteError*);
*/
import "C"
import (
	"context"
	"unsafe"
)

func WithRunnerAgents() BoxOption {
	return func(cfg *boxConfig) {
		cfg.runnerOptions = func(opts *C.CBoxliteOptions) { C.boxlite_internal_runner_agents(opts) }
	}
}

// RunnerAgentMount distinguishes saved intent from delivery on a running VM.
func (b *Box) RunnerAgentMount() (managed, verified bool) {
	handle, unlock, err := b.acquire()
	if err != nil {
		return false, false
	}
	defer unlock()
	state := C.boxlite_internal_runner_agent_mount(handle)
	return state != 0, state == 2
}

// ImportRunnerArchive is restricted to transfers authenticated by the platform.
func (r *Runtime) ImportRunnerArchive(ctx context.Context, path, name string) (*Box, error) {
	return r.importArchive(ctx, path, name, func(rt *C.CBoxliteRuntime, p, n *C.char, cb C.CRuntimeImportCb, data unsafe.Pointer, out *C.CBoxliteError) C.enum_BoxliteErrorCode {
		return C.boxlite_internal_runner_import(rt, p, n, cb, data, out)
	})
}
