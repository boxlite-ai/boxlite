// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package executor

import (
	"context"
	"encoding/json"
	"io"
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
	exec := &Executor{log: slog.New(slog.NewTextHandler(io.Discard, nil)), backend: stub}

	resizePayload := `{"cpus":4,"memoryMib":2048,"diskSizeGb":20}`
	meta, err := exec.executeJob(t.Context(), &apiclient.Job{
		Id: "j1", Type: apiclient.JOBTYPE_RESIZE_BOX, ResourceType: "BOX", ResourceId: "box-1", Payload: &resizePayload,
	})
	if err != nil {
		t.Fatalf("RESIZE_BOX failed: %v", err)
	}
	raw, _ := json.Marshal(meta)
	var decoded map[string]any
	_ = json.Unmarshal(raw, &decoded)
	if stub.gotResizeBoxID != "box-1" || *stub.gotResizeOpts.CPUs != 4 || decoded["disk_size_gb"] != float64(20) {
		t.Fatalf("unexpected resize result: opts=%+v meta=%+v", stub.gotResizeOpts, decoded)
	}

	mountPayload := `{"volumeId":"vol-1","mountPath":"/mnt/data","subpath":"team/app","readOnly":true}`
	meta, err = exec.executeJob(t.Context(), &apiclient.Job{
		Id: "j2", Type: apiclient.JOBTYPE_MOUNT_VOLUME, ResourceType: "BOX", ResourceId: "box-1", Payload: &mountPayload,
	})
	if err != nil {
		t.Fatalf("MOUNT_VOLUME failed: %v", err)
	}
	if stub.gotMountBoxID != "box-1" || stub.gotMountVol.VolumeId != "vol-1" || *stub.gotMountVol.Subpath != "team/app" || meta.(map[string]any)["state"] != "mounted" {
		t.Fatalf("unexpected mount result: vol=%+v meta=%+v", stub.gotMountVol, meta)
	}

	unmountPayload := `{"mountPath":"/mnt/data","volumeId":"vol-1"}`
	if _, err := exec.executeJob(t.Context(), &apiclient.Job{
		Id: "j3", Type: apiclient.JOBTYPE_UNMOUNT_VOLUME, ResourceType: "BOX", ResourceId: "box-1", Payload: &unmountPayload,
	}); err != nil {
		t.Fatalf("UNMOUNT_VOLUME failed: %v", err)
	}
	if stub.gotUnmountBoxID != "box-1" || stub.gotUnmountPath != "/mnt/data" {
		t.Fatalf("unexpected unmount args: box=%q path=%q", stub.gotUnmountBoxID, stub.gotUnmountPath)
	}
}
