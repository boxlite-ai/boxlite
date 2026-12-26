// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package executor

import (
	"context"
	"log/slog"
	"testing"

	apiclient "github.com/boxlite-ai/boxlite/libs/api-client-go"
	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/pkg/api/dto"
	"github.com/boxlite-ai/runner/pkg/backend"
)

type resizeMountStubBackend struct {
	backend.BoxBackend
	gotResizeBoxID  string
	gotResizeOpts   boxlite.ResizeOptions
	resizeResult    boxlite.BoxResources
	gotMountBoxID   string
	gotMountVol     dto.VolumeDTO
	mountResult     boxlite.MountInfo
	gotUnmountBoxID string
	gotUnmountPath  string
}

func (b *resizeMountStubBackend) Resize(_ context.Context, boxId string, opts boxlite.ResizeOptions) (boxlite.BoxResources, error) {
	b.gotResizeBoxID, b.gotResizeOpts = boxId, opts
	return b.resizeResult, nil
}
func (b *resizeMountStubBackend) MountVolume(_ context.Context, boxId string, vol dto.VolumeDTO) (boxlite.MountInfo, error) {
	b.gotMountBoxID, b.gotMountVol = boxId, vol
	return b.mountResult, nil
}
func (b *resizeMountStubBackend) UnmountVolume(_ context.Context, boxId string, mountPath string) error {
	b.gotUnmountBoxID, b.gotUnmountPath = boxId, mountPath
	return nil
}

func TestExecutorResizeAndMountJobs(t *testing.T) {
	cpus, mem := 4.0, uint32(2048)
	stub := &resizeMountStubBackend{
		resizeResult: boxlite.BoxResources{DiskSizeGB: 20, CPUs: &cpus, MemoryMiB: &mem},
		mountResult:  boxlite.MountInfo{Target: "/mnt/data", ReadOnly: true, State: boxlite.MountMounted},
	}
	exec := &Executor{log: slog.Default(), backend: stub}
	run := func(kind apiclient.JobType, payload string) any {
		t.Helper()
		meta, err := exec.executeJob(t.Context(), &apiclient.Job{Type: kind, ResourceType: "BOX", ResourceId: "box-1", Payload: &payload})
		if err != nil {
			t.Fatalf("%s: %v", kind, err)
		}
		return meta
	}
	res := run(apiclient.JOBTYPE_RESIZE_BOX, `{"cpus":4,"memoryMib":2048,"diskSizeGb":20}`).(map[string]any)
	if stub.gotResizeBoxID != "box-1" || *stub.gotResizeOpts.CPUs != 4 || res["disk_size_gb"] != uint64(20) {
		t.Fatalf("resize: %+v, %v", stub.gotResizeOpts, res)
	}
	mount := run(apiclient.JOBTYPE_MOUNT_VOLUME, `{"volumeId":"vol-1","mountPath":"/mnt/data","subpath":"team/app","readOnly":true}`).(map[string]any)
	if stub.gotMountBoxID != "box-1" || stub.gotMountVol.VolumeId != "vol-1" || *stub.gotMountVol.Subpath != "team/app" || mount["state"] != "mounted" {
		t.Fatalf("mount: %+v, %v", stub.gotMountVol, mount)
	}
	run(apiclient.JOBTYPE_UNMOUNT_VOLUME, `{"mountPath":"/mnt/data","volumeId":"vol-1"}`)
	if stub.gotUnmountBoxID != "box-1" || stub.gotUnmountPath != "/mnt/data" {
		t.Fatalf("unexpected unmount args: box=%q path=%q", stub.gotUnmountBoxID, stub.gotUnmountPath)
	}
}
