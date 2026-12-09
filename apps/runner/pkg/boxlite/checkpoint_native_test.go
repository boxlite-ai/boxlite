//go:build boxlite_dev && boxlite_integration

package boxlite

import (
	"archive/tar"
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/binary"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"io"
	"log/slog"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	sdk "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/cmd/runner/config"
	"github.com/boxlite-ai/runner/pkg/checkpoint"
	"github.com/google/uuid"
	"github.com/klauspost/compress/zstd"
)

type archiveSource struct{ Path, SHA256, PinnedImage string }

func checkpointDigest(data []byte) string {
	digest := sha256.Sum256(data)
	return hex.EncodeToString(digest[:])
}

func checkpointSourceFixture(t *testing.T, image string) archiveSource {
	t.Helper()
	// Empty standalone QCOW2 v2: header, refcount table, refcount block and L1
	// occupy four clusters; no guest data is allocated. This tests the archive
	// adapter without a VM. Format: https://www.qemu.org/docs/master/interop/qcow2.html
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
	for i := 0; i < 4; i++ {
		binary.BigEndian.PutUint16(disk[2*cluster+2*i:], 1)
	}
	manifest, err := json.Marshal(map[string]any{
		"version": 3, "box_name": "source", "image": image,
		"box_options": map[string]any{
			"rootfs": map[string]string{"Image": image}, "cpus": 1, "memory_mib": 128,
			"env":    [][2]string{{"APP_MODE", "captured"}, {"BOXLITE_BOX_ID", "source"}},
			"detach": true, "auto_delete": 0,
		},
		"guest_disk_checksum": "", "container_disk_checksum": "sha256:" + checkpointDigest(disk),
		"exported_at": time.Now().UTC().Format(time.RFC3339),
	})
	if err != nil {
		t.Fatal(err)
	}
	path := filepath.Join(t.TempDir(), "source.boxlite")
	file, err := os.Create(path)
	if err != nil {
		t.Fatal(err)
	}
	writer := tar.NewWriter(file)
	for _, member := range []struct {
		name string
		data []byte
	}{{"manifest.json", manifest}, {"disk.qcow2", disk}} {
		if err := writer.WriteHeader(&tar.Header{Name: member.name, Mode: 0600, Size: int64(len(member.data))}); err != nil {
			t.Fatal(err)
		}
		if _, err := writer.Write(member.data); err != nil {
			t.Fatal(err)
		}
	}
	if err := writer.Close(); err != nil {
		t.Fatal(err)
	}
	if err := file.Close(); err != nil {
		t.Fatal(err)
	}
	data, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	return archiveSource{Path: path, SHA256: checkpointDigest(data), PinnedImage: image}
}

type nativeArchiveStore struct {
	data      []byte
	downloads int
}

func (s *nativeArchiveStore) Upload(context.Context, string, string) error {
	return fmt.Errorf("unexpected upload")
}
func (s *nativeArchiveStore) Remove(context.Context, string) error {
	return fmt.Errorf("unexpected removal")
}
func (s *nativeArchiveStore) Download(_ context.Context, _ string, path string) error {
	s.downloads++
	return os.WriteFile(path, s.data, 0600)
}

func TestCheckpointNativeRestoreKeepsFailedImportAndPersistsReplacement(t *testing.T) {
	t.Setenv("ENVIRONMENT", "development")
	t.Setenv("BOXLITE_API_URL", "http://127.0.0.1:1")
	t.Setenv("BOXLITE_RUNNER_TOKEN", "test-token")
	t.Setenv("RUNNER_DOMAIN", "127.0.0.1")
	if _, err := config.GetConfig(); err != nil {
		t.Fatal(err)
	}
	for _, corrupt := range []bool{true, false} {
		t.Run(fmt.Sprint(corrupt), func(t *testing.T) {
			ctx := context.Background()
			home := t.TempDir()
			rt, err := sdk.NewRuntime(sdk.WithHomeDir(home))
			if err != nil {
				t.Fatal(err)
			}
			client := &Client{runtime: rt, homeDir: home, boxes: make(map[string]*sdk.Box), logger: slog.New(slog.NewTextHandler(io.Discard, nil))}
			t.Cleanup(func() { _ = client.Close() })
			target := uuid.NewString()
			image := "example.invalid/app@sha256:" + strings.Repeat("a", 64)
			seed := checkpointSourceFixture(t, image)
			original, err := rt.Import(ctx, seed.Path, target)
			if err != nil {
				t.Fatal(err)
			}
			originalID := original.ID()
			artifacts := checkpoint.Artifacts{Root: filepath.Join(home, "work", "archives")}
			ref := checkpoint.Reference{CheckpointID: uuid.NewString(), ExportJobID: uuid.NewString(), SourceBoxID: target, ArcPath: "gs://archives/" + uuid.NewString() + ".boxlite"}
			store := &nativeArchiveStore{}
			artifact, err := artifacts.Export(ctx, ref, func(ctx context.Context, dir string) (checkpoint.CaptureResult, error) {
				path, err := original.Export(ctx, dir)
				if err != nil {
					return checkpoint.CaptureResult{}, err
				}
				data, err := os.ReadFile(path)
				if err != nil {
					return checkpoint.CaptureResult{}, err
				}
				if corrupt {
					decoder, err := zstd.NewReader(nil)
					if err != nil {
						return checkpoint.CaptureResult{}, err
					}
					raw, err := decoder.DecodeAll(data, nil)
					decoder.Close()
					if err != nil {
						return checkpoint.CaptureResult{}, err
					}
					reader := tar.NewReader(bytes.NewReader(raw))
					if _, err := reader.Next(); err != nil {
						return checkpoint.CaptureResult{}, err
					}
					manifest, err := io.ReadAll(reader)
					if err != nil {
						return checkpoint.CaptureResult{}, err
					}
					var metadata struct {
						Checksum string `json:"container_disk_checksum"`
					}
					if err := json.Unmarshal(manifest, &metadata); err != nil {
						return checkpoint.CaptureResult{}, err
					}
					raw = bytes.Replace(raw, []byte(metadata.Checksum), []byte("sha256:"+strings.Repeat("0", 64)), 1)
					encoder, err := zstd.NewWriter(nil)
					if err != nil {
						return checkpoint.CaptureResult{}, err
					}
					data = encoder.EncodeAll(raw, nil)
					encoder.Close()
					if err := os.WriteFile(path, data, 0600); err != nil {
						return checkpoint.CaptureResult{}, err
					}
				}
				store.data = data
				return checkpoint.CaptureResult{ArchivePath: path, PinnedImage: image}, nil
			})
			original.Close()
			if err != nil {
				t.Fatal(err)
			}
			request := checkpoint.RestoreRequest{OperationID: uuid.NewString(), Sequence: 1, Target: target, Mode: "recover", Archive: artifact, PlatformEnv: map[string]string{"BOXLITE_BOX_ID": target}}
			result, err := client.RestoreCheckpoint(ctx, request, uuid.NewString(), artifacts, store)
			if corrupt {
				if err == nil {
					t.Fatal("native disk checksum failure was hidden")
				}
				info, lookupErr := client.nativeBoxInfo(ctx, target)
				if lookupErr != nil || info.ID != originalID {
					t.Fatalf("failed import changed original: %#v %v", info, lookupErr)
				}
				if _, err := rt.GetInfo(ctx, originalID); err != nil {
					t.Fatalf("old box removed: %v", err)
				}
				return
			}
			if err != nil {
				t.Fatal(err)
			}
			if _, err := rt.GetInfo(ctx, originalID); !sdk.IsNotFound(err) {
				t.Fatalf("old box retained after success: %v", err)
			}
			info, err := client.nativeBoxInfo(ctx, target)
			if err != nil || info.ID != result.NativeID || info.Name != target {
				t.Fatalf("published lookup: %#v %v", info, err)
			}
			boxes, err := client.ListInfo(ctx)
			if err != nil || len(boxes) != 1 || boxes[0].Name != target || boxes[0].ID != result.NativeID {
				t.Fatalf("public inventory: %#v %v", boxes, err)
			}
			if _, err := client.getOrFetchBox(ctx, target); err != nil {
				t.Fatal(err)
			}
			if err := client.Close(); err != nil {
				t.Fatal(err)
			}
			rt, err = sdk.NewRuntime(sdk.WithHomeDir(home))
			if err != nil {
				t.Fatal(err)
			}
			client = &Client{runtime: rt, homeDir: home, boxes: make(map[string]*sdk.Box), logger: slog.New(slog.NewTextHandler(io.Discard, nil))}
			info, err = client.nativeBoxInfo(ctx, target)
			if err != nil || info.ID != result.NativeID {
				t.Fatalf("restart lost mapping: %#v %v", info, err)
			}
			replay, err := client.RestoreCheckpoint(ctx, request, uuid.NewString(), artifacts, store)
			if err != nil || replay.NativeID != result.NativeID || store.downloads != 1 {
				t.Fatalf("replay imported again: %#v %v downloads=%d", replay, err, store.downloads)
			}
			request.OperationID, request.Sequence = uuid.NewString(), 2
			second, err := client.RestoreCheckpoint(ctx, request, uuid.NewString(), artifacts, store)
			if err != nil || second.NativeID == result.NativeID {
				t.Fatalf("second replacement: %#v %v", second, err)
			}
			if _, err := rt.GetInfo(ctx, result.NativeID); !sdk.IsNotFound(err) {
				t.Fatalf("previous candidate retained: %v", err)
			}
			if err := client.RetireCheckpointTarget(ctx, target); err != nil {
				t.Fatal(err)
			}
			if err := client.Destroy(ctx, target); err != nil {
				t.Fatal(err)
			}
			boxes, err = client.ListInfo(ctx)
			if err != nil || len(boxes) != 0 {
				t.Fatalf("destroy did not resolve mapping: %#v %v", boxes, err)
			}
		})
	}
}

// Migration jobs see two independent BOXLITE_HOME directories, the shared
// archive transport and the same public Box name on both sides of cutover.
func TestMigrationNativeDiskAcrossIndependentRunners(t *testing.T) {
	t.Setenv("ENVIRONMENT", "development")
	t.Setenv("BOXLITE_API_URL", "http://127.0.0.1:1")
	t.Setenv("BOXLITE_RUNNER_TOKEN", "test-token")
	t.Setenv("RUNNER_DOMAIN", "127.0.0.1")
	if _, err := config.GetConfig(); err != nil {
		t.Fatal(err)
	}

	ctx := t.Context()
	a, b := migrationRunner(t), migrationRunner(t)
	publicID := uuid.NewString()
	fixture := checkpointSourceFixture(t, "example.invalid/app@sha256:"+strings.Repeat("a", 64))
	orig, err := a.runtime.Import(ctx, fixture.Path, publicID)
	if err != nil {
		t.Fatal(err)
	}
	native := orig.ID()
	orig.Close()
	artifacts := checkpoint.Artifacts{Root: filepath.Join(a.homeDir, "work", "checkpoints")}
	ref := checkpoint.Reference{CheckpointID: uuid.NewString(), ExportJobID: uuid.NewString(), SourceBoxID: publicID, ArcPath: "gs://test-bucket/migrations/" + uuid.NewString() + "/archive.boxlite"}
	archive, err := artifacts.Export(ctx, ref, func(ctx context.Context, dir string) (checkpoint.CaptureResult, error) {
		return a.ExportCheckpoint(ctx, publicID, dir, checkpoint.KindDisk)
	})
	if err != nil || archive.SourceNativeID != native {
		t.Fatalf("capture: %+v %v", archive, err)
	}
	store := &migrationArchiveStore{}
	if _, err := artifacts.Upload(ctx, archive, store); err != nil {
		t.Fatal(err)
	}
	req := checkpoint.RestoreRequest{OperationID: ref.CheckpointID, Sequence: 1, Mode: "create", Target: publicID, Archive: archive, PlatformEnv: map[string]string{"BOXLITE_BOX_ID": publicID}}
	dest := checkpoint.Artifacts{Root: filepath.Join(b.homeDir, "work", "checkpoints")}
	first, err := b.RestoreCheckpoint(ctx, req, uuid.NewString(), dest, store)
	if err != nil {
		t.Fatal(err)
	}
	replay, err := b.RestoreCheckpoint(ctx, req, uuid.NewString(), dest, store)
	if err != nil || replay != first || store.downloads != 1 {
		t.Fatalf("replay: %+v %v, downloads %d", replay, err, store.downloads)
	}
	if info, err := b.nativeBoxInfo(ctx, publicID); err != nil || info.ID != first.NativeID || info.State != sdk.StateStopped {
		t.Fatalf("target: %+v %v", info, err)
	}
	before := migrationDiskDigest(t, store.data)
	captured, err := b.ExportCheckpoint(ctx, publicID, t.TempDir(), checkpoint.KindDisk)
	if err != nil {
		t.Fatal(err)
	}
	data, err := os.ReadFile(captured.ArchivePath)
	if err != nil {
		t.Fatal(err)
	}
	if after := migrationDiskDigest(t, data); before != after {
		t.Fatalf("restored disk differs: %s != %s", before, after)
	}
	sourceID, err := artifacts.RetireMigration(ctx, ref, store, true)
	if err != nil {
		t.Fatal(err)
	}
	if err := a.DiscardMigrationSource(ctx, publicID, sourceID); err != nil {
		t.Fatal(err)
	}
	if _, err := a.runtime.GetInfo(ctx, native); !sdk.IsNotFound(err) {
		t.Fatalf("source cleanup: %v", err)
	}
	if err := b.CancelMigration(ctx, req); err != nil {
		t.Fatal(err)
	}
	if _, err := b.runtime.GetInfo(ctx, first.NativeID); !sdk.IsNotFound(err) {
		t.Fatalf("candidate cleanup: %v", err)
	}
	if _, err := b.RestoreCheckpoint(ctx, req, uuid.NewString(), dest, store); err == nil {
		t.Fatal("cancelled import was accepted")
	}
}

type migrationArchiveStore struct{ nativeArchiveStore }

func (s *migrationArchiveStore) Upload(_ context.Context, _ string, path string) error {
	data, err := os.ReadFile(path)
	s.data = data
	return err
}
func (s *migrationArchiveStore) Remove(context.Context, string) error { s.data = nil; return nil }
func migrationDiskDigest(t *testing.T, archive []byte) string {
	t.Helper()
	decoder, err := zstd.NewReader(bytes.NewReader(archive))
	if err != nil {
		t.Fatal(err)
	}
	defer decoder.Close()
	reader := tar.NewReader(decoder)
	for {
		file, err := reader.Next()
		if err != nil {
			t.Fatalf("disk.qcow2 absent: %v", err)
		}
		if file.Name == "disk.qcow2" {
			digest := sha256.New()
			if _, err := io.Copy(digest, reader); err != nil {
				t.Fatal(err)
			}
			return hex.EncodeToString(digest.Sum(nil))
		}
	}
}

func migrationRunner(t *testing.T) *Client {
	t.Helper()
	home := t.TempDir()
	rt, err := sdk.NewRuntime(sdk.WithHomeDir(home))
	if err != nil {
		t.Fatal(err)
	}
	c := &Client{runtime: rt, homeDir: home, boxes: make(map[string]*sdk.Box), logger: slog.New(slog.NewTextHandler(io.Discard, nil))}
	t.Cleanup(func() { _ = c.Close() })
	return c
}

func TestDrainGuestFileRoundTrip(t *testing.T) {
	if os.Getenv("BOXLITE_TEST_MIGRATION_VM") != "1" {
		t.Skip("set BOXLITE_TEST_MIGRATION_VM=1 on a virtualization-capable host")
	}
	ctx, cancel := context.WithTimeout(t.Context(), 3*time.Minute)
	defer cancel()
	a, b := migrationRunner(t), migrationRunner(t)
	id := uuid.NewString()
	bx, err := a.runtime.Create(ctx, "docker.io/library/alpine:3.21", sdk.WithName(id), sdk.WithAutoRemove(false), sdk.WithCmd("sleep", "240"))
	if err != nil {
		t.Fatal(err)
	}
	defer bx.Close()
	if err := bx.Start(ctx); err != nil {
		t.Fatal(err)
	}
	value := uuid.NewString()
	wrote, err := bx.Exec(ctx, "sh", "-c", `printf %s "$1" > /drain-proof`, "sh", value)
	if err != nil || wrote.ExitCode != 0 {
		t.Fatalf("write: %+v %v", wrote, err)
	}
	if err := bx.Stop(ctx); err != nil {
		t.Fatal(err)
	}
	ref := checkpoint.Reference{CheckpointID: uuid.NewString(), ExportJobID: uuid.NewString(), SourceBoxID: id, ArcPath: "gs://local-fixture/migrations/" + uuid.NewString() + "/archive.boxlite"}
	artifacts := checkpoint.Artifacts{Root: filepath.Join(a.homeDir, "work", "checkpoints")}
	rec, err := artifacts.Export(ctx, ref, func(ctx context.Context, dir string) (checkpoint.CaptureResult, error) {
		return a.ExportCheckpoint(ctx, id, dir, checkpoint.KindDisk)
	})
	if err != nil {
		t.Fatal(err)
	}
	store := &migrationArchiveStore{}
	if _, err := artifacts.Upload(ctx, rec, store); err != nil {
		t.Fatal(err)
	}
	req := checkpoint.RestoreRequest{OperationID: ref.CheckpointID, Sequence: 1, Mode: "create", Target: id, Archive: rec, PlatformEnv: map[string]string{"BOXLITE_BOX_ID": id}}
	if _, err := b.RestoreCheckpoint(ctx, req, uuid.NewString(), checkpoint.Artifacts{Root: filepath.Join(b.homeDir, "work", "checkpoints")}, store); err != nil {
		t.Fatal(err)
	}
	dest, err := b.getOrFetchBox(ctx, id)
	if err != nil {
		t.Fatal(err)
	}
	if err := dest.Start(ctx); err != nil {
		t.Fatal(err)
	}
	read, err := dest.Exec(ctx, "cat", "/drain-proof")
	if err != nil || read.ExitCode != 0 || read.Stdout != value {
		t.Fatalf("target read: %+v %v", read, err)
	}
	if err := dest.Stop(ctx); err != nil {
		t.Fatal(err)
	}
}
