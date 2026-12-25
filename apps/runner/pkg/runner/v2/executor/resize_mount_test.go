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
	"github.com/boxlite-ai/runner/pkg/models"
)

type resizeMountStubBackend struct {
	gotResizeBoxID string
	gotResizeOpts  boxlite.ResizeOptions
	resizeResult   boxlite.BoxResources
	resizeErr      error

	gotMountBoxID   string
	gotMountVol     dto.VolumeDTO
	mountResult     boxlite.MountInfo
	mountErr        error
	gotUnmountBoxID string
	gotUnmountPath  string
	unmountErr      error
}

func (b *resizeMountStubBackend) Create(context.Context, dto.CreateBoxDTO) (string, string, error) {
	return "", "", nil
}
func (b *resizeMountStubBackend) Start(context.Context, string, *string, map[string]string) (string, error) {
	return "", nil
}
func (b *resizeMountStubBackend) Stop(context.Context, string, bool) error { return nil }
func (b *resizeMountStubBackend) Destroy(context.Context, string) error    { return nil }
func (b *resizeMountStubBackend) RecoverBox(context.Context, string, dto.RecoverBoxDTO) error {
	return nil
}
func (b *resizeMountStubBackend) UpdateNetworkSettings(context.Context, string, dto.UpdateNetworkSettingsDTO) error {
	return nil
}
func (b *resizeMountStubBackend) GetBoxInfo(context.Context, string) (models.BoxInfo, error) {
	return models.BoxInfo{}, nil
}
func (b *resizeMountStubBackend) Ping(context.Context) error { return nil }

func (b *resizeMountStubBackend) Resize(_ context.Context, boxId string, opts boxlite.ResizeOptions) (boxlite.BoxResources, error) {
	b.gotResizeBoxID = boxId
	b.gotResizeOpts = opts
	return b.resizeResult, b.resizeErr
}

func (b *resizeMountStubBackend) MountVolume(_ context.Context, boxId string, vol dto.VolumeDTO) (boxlite.MountInfo, error) {
	b.gotMountBoxID = boxId
	b.gotMountVol = vol
	return b.mountResult, b.mountErr
}

func (b *resizeMountStubBackend) UnmountVolume(_ context.Context, boxId string, mountPath string) error {
	b.gotUnmountBoxID = boxId
	b.gotUnmountPath = mountPath
	return b.unmountErr
}

func TestExecutorResizeBoxJob(t *testing.T) {
	cpus := 4.0
	mem := uint32(2048)
	stub := &resizeMountStubBackend{
		resizeResult: boxlite.BoxResources{
			DiskSizeGB: 20,
			CPUs:       &cpus,
			MaxCPUs:    8,
			MemoryMiB:  &mem,
		},
	}
	exec := &Executor{
		log:     slog.New(slog.NewTextHandler(io.Discard, nil)),
		backend: stub,
	}
	payload := `{"cpus":4,"memoryMib":2048,"diskSizeGb":20}`
	job := &apiclient.Job{
		Id:           "job-resize-1",
		Type:         apiclient.JOBTYPE_RESIZE_BOX,
		ResourceType: "BOX",
		ResourceId:   "box-1",
		Payload:      &payload,
	}

	meta, err := exec.executeJob(t.Context(), job)
	if err != nil {
		t.Fatalf("executeJob(RESIZE_BOX) failed: %v", err)
	}
	if stub.gotResizeBoxID != "box-1" || stub.gotResizeOpts.CPUs == nil || *stub.gotResizeOpts.CPUs != 4 || stub.gotResizeOpts.MemoryMiB == nil || *stub.gotResizeOpts.MemoryMiB != 2048 || stub.gotResizeOpts.DiskSizeGB == nil || *stub.gotResizeOpts.DiskSizeGB != 20 {
		t.Fatalf("unexpected resize args: box=%q opts=%+v", stub.gotResizeBoxID, stub.gotResizeOpts)
	}
	raw, err := json.Marshal(meta)
	if err != nil {
		t.Fatal(err)
	}
	var decoded map[string]any
	if err := json.Unmarshal(raw, &decoded); err != nil {
		t.Fatal(err)
	}
	if decoded["cpus"] != float64(4) || decoded["memory_mib"] != float64(2048) || decoded["disk_size_gb"] != float64(20) || decoded["effective_at"] == "" {
		t.Fatalf("unexpected resize metadata: %+v", decoded)
	}
}

func TestExecutorMountAndUnmountVolumeJobs(t *testing.T) {
	stub := &resizeMountStubBackend{
		mountResult: boxlite.MountInfo{
			Target:   "/mnt/data",
			ReadOnly: true,
			State:    boxlite.MountMounted,
		},
	}
	exec := &Executor{
		log:     slog.New(slog.NewTextHandler(io.Discard, nil)),
		backend: stub,
	}

	mountPayload := `{"volumeId":"vol-1","mountPath":"/mnt/data","subpath":"team/app","readOnly":true}`
	mountJob := &apiclient.Job{
		Id:           "job-mount-1",
		Type:         apiclient.JOBTYPE_MOUNT_VOLUME,
		ResourceType: "BOX",
		ResourceId:   "box-1",
		Payload:      &mountPayload,
	}
	meta, err := exec.executeJob(t.Context(), mountJob)
	if err != nil {
		t.Fatalf("executeJob(MOUNT_VOLUME) failed: %v", err)
	}
	if stub.gotMountBoxID != "box-1" || stub.gotMountVol.VolumeId != "vol-1" || stub.gotMountVol.MountPath != "/mnt/data" || stub.gotMountVol.Subpath == nil || *stub.gotMountVol.Subpath != "team/app" || !stub.gotMountVol.ReadOnly {
		t.Fatalf("unexpected mount args: box=%q vol=%+v", stub.gotMountBoxID, stub.gotMountVol)
	}
	m := meta.(map[string]any)
	if m["state"] != "mounted" || m["target"] != "/mnt/data" {
		t.Fatalf("unexpected mount metadata: %+v", m)
	}

	unmountPayload := `{"mountPath":"/mnt/data","volumeId":"vol-1"}`
	unmountJob := &apiclient.Job{
		Id:           "job-unmount-1",
		Type:         apiclient.JOBTYPE_UNMOUNT_VOLUME,
		ResourceType: "BOX",
		ResourceId:   "box-1",
		Payload:      &unmountPayload,
	}
	if _, err := exec.executeJob(t.Context(), unmountJob); err != nil {
		t.Fatalf("executeJob(UNMOUNT_VOLUME) failed: %v", err)
	}
	if stub.gotUnmountBoxID != "box-1" || stub.gotUnmountPath != "/mnt/data" {
		t.Fatalf("unexpected unmount args: box=%q path=%q", stub.gotUnmountBoxID, stub.gotUnmountPath)
	}
}
