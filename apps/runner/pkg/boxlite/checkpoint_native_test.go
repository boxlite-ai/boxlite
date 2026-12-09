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
	"github.com/boxlite-ai/runner/pkg/storage"
	"github.com/minio/minio-go/v7"
	"github.com/minio/minio-go/v7/pkg/credentials"
	"io"
	"log/slog"
	"net/url"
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
	"golang.org/x/sys/unix"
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
func (s *nativeArchiveStore) DownloadWithVersion(ctx context.Context, uri, path string) (string, error) {
	return "41", s.Download(ctx, uri, path)
}

func (s *nativeArchiveStore) Download(_ context.Context, _ string, path string) error {
	s.downloads++
	return os.WriteFile(path, s.data, 0600)
}

// Read the backing filename from the private qcow2 header produced by the native import.
func checkpointParent(t *testing.T, path string) string {
	t.Helper()
	file, err := os.Open(path)
	if err != nil {
		t.Fatal(err)
	}
	defer file.Close()
	header := make([]byte, 20)
	if _, err = io.ReadFull(file, header); err != nil {
		t.Fatal(err)
	}
	offset := binary.BigEndian.Uint64(header[8:16])
	length := binary.BigEndian.Uint32(header[16:20])
	if length == 0 || length > 4096 {
		t.Fatalf("invalid backing name length %d", length)
	}
	name := make([]byte, length)
	if _, err = file.ReadAt(name, int64(offset)); err != nil {
		t.Fatal(err)
	}
	return string(name)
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
			downloads := checkpoint.NewDownloads(artifacts.Root, store)
			result, err := client.RestoreCheckpoint(ctx, request, uuid.NewString(), downloads)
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
			replay, err := client.RestoreCheckpoint(ctx, request, uuid.NewString(), downloads)
			if err != nil || replay.NativeID != result.NativeID || store.downloads != 1 {
				t.Fatalf("replay imported again: %#v %v downloads=%d", replay, err, store.downloads)
			}
			privateDisk := func(id string) string { return filepath.Join(home, "boxes", id, "disks", "disk.qcow2") }
			firstPath := privateDisk(result.NativeID)
			parent := checkpointParent(t, firstPath)
			infoBefore, err := os.Stat(firstPath)
			if err != nil {
				t.Fatal(err)
			}
			cacheRoot, err := filepath.EvalSymlinks(filepath.Join(home, "immutable"))
			if err != nil {
				t.Fatal(err)
			}
			parentInfo, err := os.Stat(parent)
			if err != nil || parentInfo.Mode().Perm()&0222 != 0 || !strings.HasPrefix(parent, cacheRoot+string(os.PathSeparator)) {
				t.Fatalf("expected sealed immutable parent, got %s: %v", parent, err)
			}
			request.OperationID, request.Sequence = uuid.NewString(), 2
			second, err := client.RestoreCheckpoint(ctx, request, uuid.NewString(), downloads)
			if err != nil || second.NativeID == result.NativeID {
				t.Fatalf("second replacement: %#v %v", second, err)
			}
			secondPath := privateDisk(second.NativeID)
			infoAfter, err := os.Stat(secondPath)
			if err != nil {
				t.Fatal(err)
			}
			if checkpointParent(t, secondPath) != parent || os.SameFile(infoBefore, infoAfter) {
				t.Fatal("two checkpoint restores must use one sealed parent and distinct writable disks")
			}
			if _, err := rt.GetInfo(ctx, result.NativeID); !sdk.IsNotFound(err) {
				t.Fatalf("previous candidate retained: %v", err)
			}
			t.Run("cold parent reopens for offline export", func(t *testing.T) {
				var stats unix.Statfs_t
				if err := unix.Statfs(home, &stats); err != nil {
					t.Fatal(err)
				}
				used := uint8((uint64(stats.Blocks) - uint64(stats.Bavail)) * 100 / uint64(stats.Blocks))
				if used < 2 {
					t.Skip("filesystem usage is below the smallest configurable high watermark")
				}
				reads := 0
				foreignHold := true
				cold := testColdStore{
					onProtect: func(_ context.Context, m sdk.RunnerCacheMember) (sdk.RunnerRecoveryRef, error) {
						if m.Source == nil || m.Source.URI != ref.ArcPath || m.Source.ObjectVersion != "41" || *m.Source.ArchiveSHA != artifact.SHA256 {
							return sdk.RunnerRecoveryRef{}, fmt.Errorf("wrong checkpoint receipt")
						}
						if foreignHold {
							return sdk.RunnerRecoveryRef{}, fmt.Errorf("foreign hold")
						}
						return *m.Source, nil
					},
					onFetch: func(_ context.Context, m sdk.RunnerCacheMember, path string) error {
						if m.Recovery.URI != ref.ArcPath || m.Recovery.ObjectVersion != "41" {
							return fmt.Errorf("wrong download generation")
						}
						reads++
						return os.WriteFile(path, store.data, 0600)
					},
				}
				tier, err := openTier(ctx, rt, cold, filepath.Join(home, "work", "immutable-cache"), client.logger)
				if err != nil {
					t.Fatal(err)
				}
				client.cacheTier = tier
				sweep := func() (uint64, error) { return tier.sweep(ctx, 2, 1, func() (uint8, error) { return used, nil }) }
				if freed, err := sweep(); err == nil || freed != 0 {
					t.Fatalf("foreign hold authorized eviction: freed=%d err=%v", freed, err)
				}
				foreignHold = false
				bx, err := rt.Get(ctx, second.NativeID)
				if err != nil {
					t.Fatal(err)
				}
				defer bx.Close()
				if _, err = client.ExportBox(ctx, target, t.TempDir()); err != nil || reads != 0 {
					t.Fatalf("Box failed to open locally after foreign hold release: reads=%d err=%v", reads, err)
				}
				if freed, err := sweep(); err != nil || freed == 0 {
					t.Fatalf("reclaim stopped checkpoint parent: %d %v", freed, err)
				}
				if _, err = os.Stat(parent); !os.IsNotExist(err) {
					t.Fatalf("parent still local: %v", err)
				}
				if _, err = client.ExportBox(ctx, target, t.TempDir()); err != nil {
					t.Fatal(err)
				}
				if _, err = os.Stat(parent); err != nil || reads != 1 {
					t.Fatalf("restored parent: reads=%d stat=%v", reads, err)
				}
				if checkpointParent(t, secondPath) != parent {
					t.Fatal("cold restore replaced the private disk parent")
				}
			})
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

// The endpoint is dedicated to this test. Each run uses its own versioned S3 bucket.
func TestCheckpointNativeS3ColdRestore(t *testing.T) {
	endpoint := os.Getenv("BOXLITE_TEST_MINIO_ENDPOINT")
	if endpoint == "" {
		t.Skip("set BOXLITE_TEST_MINIO_ENDPOINT to a local disposable MinIO endpoint")
	}
	addr, err := url.Parse(endpoint)
	if err != nil || addr.Scheme != "http" || addr.Hostname() != "127.0.0.1" {
		t.Fatal("expected loopback MinIO endpoint")
	}
	ctx := t.Context()
	bucket := "checkpoint-" + uuid.NewString()
	raw, err := minio.New(addr.Host, &minio.Options{Region: "us-east-1", Creds: credentials.NewStaticV4("localtest", "local-test-password", "")})
	if err != nil {
		t.Fatal(err)
	}
	if err = raw.MakeBucket(ctx, bucket, minio.MakeBucketOptions{}); err != nil {
		t.Fatal(err)
	}
	if err = raw.EnableVersioning(ctx, bucket); err != nil {
		t.Fatal(err)
	}
	s3, err := storage.NewS3ArchiveStore(storage.S3ArchiveStoreConfig{EndpointUrl: endpoint, Region: "us-east-1", Bucket: bucket, AccessKeyId: "localtest", SecretAccessKey: "local-test-password"})
	if err != nil {
		t.Fatal(err)
	}
	registry := &storage.SchemeArchiveStore{S3: s3}
	cold, err := registry.ColdStore("s3://" + bucket + "/cache")
	if err != nil {
		t.Fatal(err)
	}
	home := t.TempDir()
	rt, err := sdk.NewRuntime(sdk.WithHomeDir(home))
	if err != nil {
		t.Fatal(err)
	}
	client := &Client{runtime: rt, homeDir: home, boxes: make(map[string]*sdk.Box), logger: slog.New(slog.NewTextHandler(io.Discard, nil))}
	t.Cleanup(func() { _ = client.Close() })
	capture := checkpointSourceFixture(t, "example.invalid/app@sha256:"+strings.Repeat("a", 64))
	uri := "s3://" + bucket + "/archive.boxlite"
	if err = s3.Upload(ctx, uri, capture.Path); err != nil {
		t.Fatal(err)
	}
	path := filepath.Join(t.TempDir(), "import.boxlite")
	version, err := registry.DownloadWithVersion(ctx, uri, path)
	if err != nil {
		t.Fatal(err)
	}
	b, err := rt.ImportCheckpoint(ctx, path, "child", uri, "capture", capture.SHA256, version)
	if err != nil {
		t.Fatal(err)
	}
	defer b.Close()
	tier, err := openTier(ctx, rt, diskColdStore{store: cold}, filepath.Join(home, "work", "immutable-cache"), client.logger)
	if err != nil {
		t.Fatal(err)
	}
	client.cacheTier = tier
	freed, err := tier.sweep(ctx, 90, 80, func() (uint8, error) { return 95, nil })
	if err != nil || freed == 0 {
		t.Fatalf("S3 eviction: freed=%d err=%v", freed, err)
	}
	members, err := rt.LocalCacheMembers()
	if err != nil {
		t.Fatal(err)
	}
	if len(members) != 0 {
		t.Fatal("evicted checkpoint still resident")
	}
	if err = cold.DeleteSource(ctx, storage.ColdObject{ObjectVersion: storage.ObjectVersion{URI: uri, ID: version}, SHA256: capture.SHA256}); err != nil {
		t.Fatal(err)
	}
	if err = client.withCacheParent(ctx, b.ID(), sdk.CacheBound, func() error { _, err := b.Export(ctx, t.TempDir()); return err }); err != nil {
		t.Fatalf("export after source release: %v", err)
	}
	members, err = rt.LocalCacheMembers()
	if err != nil || len(members) != 1 || members[0].Recovery == nil || members[0].Recovery.ObjectVersion != version {
		t.Fatalf("restored object version: %+v %v", members, err)
	}
}
