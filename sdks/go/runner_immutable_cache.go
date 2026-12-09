//go:build boxlite_runner

package boxlite

/*
#include "bridge.h"
#include <stdlib.h>
extern enum BoxliteErrorCode boxlite_internal_runner_cache(CBoxliteRuntime*, const char*, char**, CBoxliteError*);
*/
import "C"

import (
	"encoding/json"
	"unsafe"
)

// RunnerRecoveryRef identifies the protected object version and, for checkpoint archives, its checksum.
type RunnerRecoveryRef struct {
	Scope         string  `json:"scope"`
	Digest        string  `json:"digest"`
	URI           string  `json:"uri"`
	ObjectVersion string  `json:"object_version"`
	ArchiveSHA    *string `json:"archive_sha"`
}

// RunnerFileStamp binds eviction to the inode inspected by the native runtime.
type RunnerFileStamp struct {
	Device    uint64 `json:"device"`
	Inode     uint64 `json:"inode"`
	Size      uint64 `json:"size"`
	Ctime     int64  `json:"ctime"`
	CtimeNsec int64  `json:"ctime_nsec"`
}

// RunnerCacheMember identifies one verified disk.
type RunnerCacheMember struct {
	Scope          string             `json:"scope"`
	Version        string             `json:"version"`
	Digest         string             `json:"digest"`
	Size           uint64             `json:"size"`
	Path           string             `json:"path"`
	AllocatedBytes uint64             `json:"allocated_bytes"`
	Stamp          *RunnerFileStamp   `json:"stamp"`
	Source         *RunnerRecoveryRef `json:"source"`
	Recovery       *RunnerRecoveryRef `json:"recovery"`
}

func (m RunnerCacheMember) Resident() bool { return m.Stamp != nil }

type RunnerEviction struct {
	Status        string `json:"status"`
	Reason        string `json:"reason"`
	ReleasedBytes uint64 `json:"released_bytes"`
}

type RunnerCacheAccess string

const (
	CacheBound RunnerCacheAccess = "bound"
	CacheStart RunnerCacheAccess = "start"
	CacheGuest RunnerCacheAccess = "guest"
)

type cacheRequest struct {
	Op        string             `json:"op"`
	Scope     string             `json:"scope,omitempty"`
	Version   string             `json:"version,omitempty"`
	ID        string             `json:"id,omitempty"`
	Access    RunnerCacheAccess  `json:"access,omitempty"`
	Candidate *RunnerCacheMember `json:"candidate,omitempty"`
	Recovery  *RunnerRecoveryRef `json:"recovery,omitempty"`
	Path      string             `json:"path,omitempty"`
}

func (r *Runtime) callRunnerCache(req cacheRequest, result any) error {
	input, err := json.Marshal(req)
	if err != nil {
		return err
	}
	data := toCString(string(input))
	defer C.free(unsafe.Pointer(data))
	r.agentMu.RLock()
	defer r.agentMu.RUnlock()
	if r.agentClosed || r.handle == nil {
		return ErrRuntimeClosed
	}
	var out *C.char
	var ce C.CBoxliteError
	if C.boxlite_internal_runner_cache(r.handle, data, &out, &ce) != C.Ok {
		return freeError(&ce)
	}
	defer C.boxlite_free_string(out)
	if result == nil {
		return nil
	}
	return json.Unmarshal([]byte(C.GoString(out)), result)
}

// CacheDownloadsDir returns the staging directory on the immutable cache filesystem.
func (r *Runtime) CacheDownloadsDir() (string, error) {
	var dir string
	err := r.callRunnerCache(cacheRequest{Op: "downloads_dir"}, &dir)
	return dir, err
}

// LocalCacheMembers inventories resident disks, without recording a use.
func (r *Runtime) LocalCacheMembers() ([]RunnerCacheMember, error) {
	var members []RunnerCacheMember
	err := r.callRunnerCache(cacheRequest{Op: "inventory"}, &members)
	return members, err
}

// PrepareCacheParent resolves the actual Box dependency. A first start consumes the prepared OCI resolution.
func (r *Runtime) PrepareCacheParent(id string, access RunnerCacheAccess) (*RunnerCacheMember, error) {
	var member *RunnerCacheMember
	err := r.callRunnerCache(cacheRequest{Op: "parent", ID: id, Access: access}, &member)
	return member, err
}

func (r *Runtime) FinishCachePreparation(id string) error {
	return r.callRunnerCache(cacheRequest{Op: "finish", ID: id}, nil)
}

func (r *Runtime) EvictLocal(candidate RunnerCacheMember, recovery RunnerRecoveryRef) (RunnerEviction, error) {
	var result RunnerEviction
	err := r.callRunnerCache(cacheRequest{Op: "evict_local", Candidate: &candidate, Recovery: &recovery}, &result)
	return result, err
}

func (r *Runtime) RegisterLocal(candidate RunnerCacheMember, recovery RunnerRecoveryRef, path string) error {
	return r.callRunnerCache(cacheRequest{Op: "register_local", Candidate: &candidate, Recovery: &recovery, Path: path}, nil)
}

func (r *Runtime) InspectLocal(scope, version string) (*RunnerCacheMember, error) {
	var member *RunnerCacheMember
	err := r.callRunnerCache(cacheRequest{Op: "inspect", Scope: scope, Version: version}, &member)
	return member, err
}

func (r *Runtime) CanEvictLocal(candidate RunnerCacheMember) (bool, error) {
	var eligible bool
	err := r.callRunnerCache(cacheRequest{Op: "eligible", Candidate: &candidate}, &eligible)
	return eligible, err
}
