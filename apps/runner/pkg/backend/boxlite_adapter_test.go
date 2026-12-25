// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package backend

import (
	"archive/tar"
	"context"
	"crypto/sha256"
	"encoding/binary"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"testing"

	sdk "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/pkg/api/dto"
	blclient "github.com/boxlite-ai/runner/pkg/boxlite"
	"github.com/boxlite-ai/runner/pkg/checkpoint"
	"github.com/boxlite-ai/runner/pkg/storage"
	"github.com/google/uuid"
)

type adapterDownload struct {
	storage.ArchiveStore
	data      []byte
	downloads int
}

func (s *adapterDownload) Download(_ context.Context, _ string, path string) error {
	s.downloads++
	return os.WriteFile(path, s.data, 0600)
}

func TestBoxliteAdapterExportCheckpoint(t *testing.T) {
	client, err := blclient.NewClient(t.Context(), blclient.ClientConfig{HomeDir: t.TempDir()})
	var runtimeErr *sdk.Error
	if errors.As(err, &runtimeErr) && runtimeErr.Code == sdk.ErrUnsupported {
		t.Skipf("runtime could not start (infrastructure prerequisite): %v", err)
	}
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = client.Close() })
	var adapter CheckpointExporter = NewBoxliteAdapter(client)

	const boxID = "checkpoint-source"
	image := "example.invalid/app@sha256:" + strings.Repeat("a", 64)
	if err := client.ImportBox(t.Context(), boxID, writeStoppedBoxArchive(t, image)); err != nil {
		t.Fatal(err)
	}

	t.Run("extended disk migration and redelivery", func(t *testing.T) {
		a := NewBoxliteAdapter(client)
		p := &dto.OutboundNetworkPolicy{Mode: "enabled", AllowNet: []string{"example.org:443"}, DenyNet: []string{"blocked.org"}}
		path := stoppedArchive(t, image, true)
		if err := a.ValidateDisk(path, p); err != nil {
			t.Fatal(err)
		}
		const target = "extended-migration"
		data, err := os.ReadFile(path)
		if err != nil {
			t.Fatal(err)
		}
		store := &adapterDownload{data: data}
		artifacts := checkpoint.Artifacts{Root: t.TempDir()}
		id := uuid.NewString()
		req := checkpoint.RestoreRequest{
			OperationID: id, Sequence: 1, Target: target, Mode: "create", Outbound: p,
			PlatformEnv: map[string]string{"BOXLITE_BOX_ID": target},
			Archive: checkpoint.Artifact{
				Reference:      checkpoint.Reference{CheckpointID: id, ExportJobID: uuid.NewString(), SourceBoxID: target, ArcPath: "gs://bucket/migrations/disk.boxlite"},
				SourceNativeID: "source-native", PinnedImage: image, SizeBytes: int64(len(data)), SHA256: fmt.Sprintf("%x", sha256.Sum256(data)),
			},
		}
		restore := func() error {
			_, err := a.RestoreCheckpoint(t.Context(), req, uuid.NewString(), artifacts, store)
			return err
		}
		for range 2 {
			if err := restore(); err != nil {
				t.Fatal(err)
			}
		}
		info, err := a.SavedBoxInfo(t.Context(), target)
		if err != nil || info == nil || !p.Matches(info.Network) {
			t.Fatalf("stored network after import: %v", err)
		}
		p.DenyNet = []string{"other.org"}
		if a.ValidateDisk(path, p) == nil || restore() == nil || store.downloads != 1 {
			t.Fatal("accepted mismatched disk or target")
		}
	})

	t.Run("disk export", func(t *testing.T) {
		dest := filepath.Join(t.TempDir(), "capture")
		result, err := adapter.ExportCheckpoint(t.Context(), boxID, dest, checkpoint.KindDisk)
		if err != nil {
			t.Fatal(err)
		}
		if filepath.Dir(result.ArchivePath) != dest || result.PinnedImage != image || result.MemorySizeBytes != nil {
			t.Fatalf("unexpected capture result: %+v", result)
		}
		info, err := os.Stat(result.ArchivePath)
		if err != nil || !info.Mode().IsRegular() || info.Size() == 0 {
			t.Fatalf("expected a nonempty archive at %q, got %v, %v", result.ArchivePath, info, err)
		}
	})

	t.Run("native lookup error", func(t *testing.T) {
		result, err := adapter.ExportCheckpoint(t.Context(), "missing-box", t.TempDir(), checkpoint.KindDisk)
		if !sdk.IsNotFound(err) || result != (checkpoint.CaptureResult{}) {
			t.Fatalf("expected not-found from client with no result, got %+v, %v", result, err)
		}
	})

	t.Run("full kind requires running source", func(t *testing.T) {
		result, err := adapter.ExportCheckpoint(t.Context(), boxID, t.TempDir(), checkpoint.KindFull)
		if err == nil || !strings.Contains(err.Error(), "must be running (got stopped)") || result != (checkpoint.CaptureResult{}) {
			t.Fatalf("expected full export to reject stopped source, got %+v, %v", result, err)
		}
	})

	t.Run("cancelled context", func(t *testing.T) {
		ctx, cancel := context.WithCancel(t.Context())
		cancel()
		result, err := adapter.ExportCheckpoint(ctx, boxID, t.TempDir(), checkpoint.KindDisk)
		if !errors.Is(err, context.Canceled) || result != (checkpoint.CaptureResult{}) {
			t.Fatalf("expected cancellation with no result, got %+v, %v", result, err)
		}
	})
}

func TestBoxliteAdapterMigrationCleanupRespectsCancellation(t *testing.T) {
	var cleaner MigrationCleaner = NewBoxliteAdapter(&blclient.Client{})
	ctx, cancel := context.WithCancel(t.Context())
	cancel()
	if err := cleaner.CancelMigration(ctx, checkpoint.RestoreRequest{Target: "candidate"}); !errors.Is(err, context.Canceled) {
		t.Fatalf("rollback started after cancellation: %v", err)
	}
	if err := cleaner.DiscardMigrationSource(ctx, "source", "captured"); !errors.Is(err, context.Canceled) {
		t.Fatalf("discard started after cancellation: %v", err)
	}
}

func TestBoxliteAdapterExportCheckpointRejectsInvalidKindWithoutRuntime(t *testing.T) {
	adapter := NewBoxliteAdapter(&blclient.Client{})
	res, err := adapter.ExportCheckpoint(t.Context(), "checkpoint-source", t.TempDir(), "invalid")
	if err == nil {
		t.Fatal("expected error for invalid checkpoint kind, got nil")
	}
	if res != (checkpoint.CaptureResult{}) {
		t.Fatalf("expected empty CaptureResult, got %+v", res)
	}
}

// An empty standalone QCOW2 v2 lets the real runtime import a stopped box
// without pulling an image or booting a VM.
func writeStoppedBoxArchive(t *testing.T, image string) string {
	t.Helper()
	return stoppedArchive(t, image, false)
}

func stoppedArchive(t *testing.T, image string, extended bool) string {
	t.Helper()
	const cluster = 1 << 16
	disk := make([]byte, 4*cluster)
	binary.BigEndian.PutUint32(disk[0:4], 0x514649fb)
	binary.BigEndian.PutUint32(disk[4:8], 2)
	binary.BigEndian.PutUint32(disk[20:24], 16)
	binary.BigEndian.PutUint64(disk[24:32], 1<<20)
	binary.BigEndian.PutUint32(disk[36:40], 1)
	binary.BigEndian.PutUint64(disk[40:48], 3*cluster)
	binary.BigEndian.PutUint64(disk[48:56], cluster)
	binary.BigEndian.PutUint32(disk[56:60], 1)
	binary.BigEndian.PutUint64(disk[cluster:cluster+8], 2*cluster)
	for i := range 4 {
		binary.BigEndian.PutUint16(disk[2*cluster+2*i:], 1)
	}
	format, network := `"version":3`, ""
	if extended {
		format = `"format":"disk","format_version":8`
		network = `"network":{"Enabled":{"allow_net":["example.org:443"]}},"deny_net":["blocked.org"],`
	}
	manifest := fmt.Appendf(nil, `{%s,"box_name":"source","image":%q,"box_options":{%s"rootfs":{"Image":%q},"cpus":1,"memory_mib":128,"detach":true,"auto_delete":0},"guest_disk_checksum":"","container_disk_checksum":"sha256:%x","exported_at":"2026-01-01T00:00:00Z"}`, format, image, network, image, sha256.Sum256(disk))

	path := filepath.Join(t.TempDir(), "source.boxlite")
	file, err := os.Create(path)
	if err != nil {
		t.Fatal(err)
	}
	defer file.Close()
	archive := tar.NewWriter(file)
	for _, member := range []struct {
		name string
		data []byte
	}{{"manifest.json", manifest}, {"disk.qcow2", disk}} {
		if err := archive.WriteHeader(&tar.Header{Name: member.name, Mode: 0600, Size: int64(len(member.data))}); err != nil {
			t.Fatal(err)
		}
		if _, err := archive.Write(member.data); err != nil {
			t.Fatal(err)
		}
	}
	if err := archive.Close(); err != nil {
		t.Fatal(err)
	}
	return path
}

// TestBoxliteAdapterPendingImageReport pins the CREATE_BOX completion's
// capability: the adapter must forward the owed-report lookup to the boxlite
// client rather than answer from its own state.
func TestBoxliteAdapterPendingImageReport(t *testing.T) {
	client, err := blclient.NewClient(t.Context(), blclient.ClientConfig{HomeDir: t.TempDir()})
	var runtimeErr *sdk.Error
	if errors.As(err, &runtimeErr) && runtimeErr.Code == sdk.ErrUnsupported {
		t.Skipf("runtime could not start (infrastructure prerequisite): %v", err)
	}
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = client.Close() })

	var reporter ImageDigestReporter = NewBoxliteAdapter(client)
	if _, owed := reporter.PendingImageReport("no-such-box"); owed {
		t.Fatal("fresh client owed an image report for a box it never created")
	}
}
