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
	"errors"
	"fmt"
	"hash/crc32"
	"io"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strings"
	"sync"
	"testing"
	"time"

	sdk "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/cmd/runner/config"
	"github.com/boxlite-ai/runner/pkg/api/dto"
	"github.com/boxlite-ai/runner/pkg/checkpoint"
	"github.com/google/uuid"
	"github.com/klauspost/compress/zstd"
)

type archiveSource struct{ Path, SHA256, PinnedImage string }

func TestNativeStartupObservationDatabaseRead(t *testing.T) {
	home := t.TempDir()
	rt, err := sdk.NewRuntime(sdk.WithHomeDir(home))
	if err != nil {
		t.Fatal(err)
	}
	defer rt.Close()
	policy := &dto.OutboundNetworkPolicy{Mode: "enabled", AllowNet: []string{}, DenyNet: []string{"example.org:443"}}
	seed := checkpointPolicyFixture(t, "example.invalid/app@sha256:"+strings.Repeat("a", 64), "", policy)
	box, err := rt.Import(t.Context(), seed.Path, "target")
	if err != nil {
		t.Fatal(err)
	}
	defer box.Close()
	sql := func(query string) {
		t.Helper()
		if output, err := exec.Command("sqlite3", filepath.Join(home, "db", "boxlite.db"), query).CombinedOutput(); err != nil {
			t.Fatalf("test state: %v %s", err, output)
		}
	}
	sql("CREATE TABLE original AS SELECT id,json FROM box_state")
	for _, repair := range []bool{false, true} {
		sql("UPDATE box_state SET json = 'invalid'")
		calls := 0
		_, obs := dto.ObserveStartup(t.Context(), policy)
		err := obs.Before(t.Context(), observedRead(func(ctx context.Context) (*sdk.BoxInfo, error) {
			calls++
			info, err := box.Info(ctx)
			if calls == 1 || !repair {
				var native *sdk.Error
				if !errors.As(err, &native) || native.Code != sdk.ErrDatabase {
					t.Fatalf("native database error: %v", err)
				}
				if repair {
					sql("UPDATE box_state SET json = (SELECT json FROM original WHERE original.id=box_state.id)")
				}
			} else if err != nil || info.ID != box.ID() {
				t.Fatalf("identity after repair: %v %v", info, err)
			}
			return info, err
		}))
		if calls != 2 || (err == nil) != repair {
			t.Errorf("repair=%v reads=%d err=%v", repair, calls, err)
		}
	}
}

func checkpointDigest(data []byte) string {
	digest := sha256.Sum256(data)
	return hex.EncodeToString(digest[:])
}

func checkpointSourceFixture(t *testing.T, image string, volumes ...map[string]any) archiveSource {
	return checkpointFixtureWithOrigin(t, image, "", volumes...)
}

func checkpointFixtureWithOrigin(t *testing.T, image, forgedKey string, volumes ...map[string]any) archiveSource {
	return checkpointPolicyFixture(t, image, forgedKey, nil, volumes...)
}

func checkpointPolicyFixture(t *testing.T, image, forgedKey string, policy *dto.OutboundNetworkPolicy, volumes ...map[string]any) archiveSource {
	if volumes == nil {
		volumes = []map[string]any{}
	}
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
	metadata := map[string]any{
		"version": 3, "box_name": "source", "image": image, "restore_key": forgedKey,
		"box_options": map[string]any{
			"rootfs": map[string]string{"Image": image}, "cpus": 1, "memory_mib": 128,
			"env":    [][2]string{{"APP_MODE", "captured"}, {"BOXLITE_BOX_ID", "source"}},
			"detach": true, "auto_delete": 0, "volumes": volumes,
		},
		"guest_disk_checksum": "", "container_disk_checksum": "sha256:" + checkpointDigest(disk),
		"exported_at": time.Now().UTC().Format(time.RFC3339),
	}
	if policy != nil {
		delete(metadata, "version")
		metadata["format"], metadata["format_version"] = "disk", 8
		options := metadata["box_options"].(map[string]any)
		options["network"] = map[string]any{"Enabled": map[string]any{"allow_net": policy.AllowNet}}
		options["deny_net"] = policy.DenyNet
	}
	manifest, err := json.Marshal(metadata)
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

// Lose the return value after the native transaction commits.
type interruptedRestore struct {
	nativeCheckpointRecovery
	id string
}

func (r *interruptedRestore) Import(ctx context.Context, archive *checkpoint.DownloadedArchive, env map[string]string, name string) (string, error) {
	id, err := r.nativeCheckpointRecovery.Import(ctx, archive, env, name)
	if err != nil {
		return "", err
	}
	r.id = id
	return "", fmt.Errorf("lost import reply")
}

type pendingPredecessor struct{ nativeCheckpointRecovery }

func (p pendingPredecessor) Remove(context.Context, string) error {
	return fmt.Errorf("predecessor removal interrupted")
}

func TestCheckpointNativeCandidateOwnership(t *testing.T) {
	ctx := t.Context()
	image := "example.invalid/app@sha256:" + strings.Repeat("a", 64)
	target, operation := "source", uuid.NewString()
	name := "checkpoint-" + operation
	fixture := checkpointFixtureWithOrigin(t, image, target+"/1/"+operation)
	data, err := os.ReadFile(fixture.Path)
	if err != nil {
		t.Fatal(err)
	}
	for _, scenario := range []string{"occupied", "replaced", "restart", "destroy", "retire", "wrong-sequence", "reused-id", "reuse-recover", "reuse-public", "reuse-import", "reuse-unavailable", "reuse-same", "reuse-predecessor", "reuse-conflict", "create-alias", "create-failed-return", "create-replace", "create-lost-return", "create-lost-delete", "create-lost-native", "create-lost-native-vmm", "create-lost-native-delete", "create-failed-create", "create-conflict"} {
		t.Run(scenario, func(t *testing.T) {
			home := t.TempDir()
			previous := volumeMountBasePathOverride
			volumeMountBasePathOverride = t.TempDir()
			t.Cleanup(func() { volumeMountBasePathOverride = previous })
			open := func() *Client {
				rt, err := sdk.NewRuntime(sdk.WithHomeDir(home))
				if err != nil {
					t.Fatal(err)
				}
				return &Client{runtime: rt, homeDir: home, boxes: make(map[string]*sdk.Box), logger: slog.New(slog.NewTextHandler(io.Discard, nil))}
			}
			c := open()
			t.Cleanup(func() { _ = c.Close() })
			original, err := c.runtime.Import(ctx, fixture.Path, target)
			if err != nil {
				t.Fatal(err)
			}
			oldID := original.ID()
			original.Close()
			store := &nativeArchiveStore{data: data}
			artifacts := checkpoint.Artifacts{Root: t.TempDir()}
			req := checkpoint.RestoreRequest{
				OperationID: operation, Target: target, Sequence: 1, Mode: "recover",
				PlatformEnv: map[string]string{"BOXLITE_BOX_ID": target},
				Archive: checkpoint.Artifact{
					Reference:   checkpoint.Reference{CheckpointID: uuid.NewString(), SourceBoxID: target, ExportJobID: uuid.NewString(), ArcPath: "gs://bucket/archive.boxlite"},
					PinnedImage: image, SHA256: fixture.SHA256, SizeBytes: int64(len(data)),
				},
			}
			backend := &interruptedRestore{nativeCheckpointRecovery: nativeCheckpointRecovery{client: c, target: target}}
			r := checkpoint.Restorer{Operations: c.checkpointOperations(), Artifacts: artifacts, Store: store, Backend: backend}
			if strings.HasPrefix(scenario, "create-") {
				if err := c.runtime.Remove(ctx, oldID); err != nil {
					t.Fatal(err)
				}
				req.Mode = "create"
			}
			if scenario != "occupied" {
				if _, err := r.Restore(ctx, req, uuid.NewString()); err == nil || backend.id == "" {
					t.Fatalf("failed to interrupt after native import: id=%q err=%v", backend.id, err)
				}
			}
			if scenario == "restart" || strings.HasPrefix(scenario, "reuse") {
				if err := c.Close(); err != nil {
					t.Fatal(err)
				}
				c = open()
				replay, err := c.RestoreCheckpoint(ctx, req, uuid.NewString(), artifacts, store)
				if err != nil || replay.NativeID != backend.id || store.downloads != 1 {
					t.Fatalf("lost native import: %+v %v downloads=%d", replay, err, store.downloads)
				}
				if scenario == "reuse-unavailable" {
					if err := c.Close(); err != nil {
						t.Fatal(err)
					}
					if err := c.ImportBox(ctx, target, fixture.Path); err == nil {
						t.Error("unavailable runtime allowed a return import")
					}
					if err := c.Destroy(ctx, target); err == nil {
						t.Error("unavailable runtime reported cleanup success")
					}
					c = open()
					if id, err := c.nativeBoxID(target); err != nil || id != replay.NativeID {
						t.Fatalf("lost cleanup identity: %q %v", id, err)
					}
					if err := c.Destroy(ctx, target); err != nil {
						t.Fatal(err)
					}
					if _, err := c.runtime.GetInfo(ctx, replay.NativeID); !sdk.IsNotFound(err) {
						t.Fatalf("retry left the published Box behind: %v", err)
					}
					return
				}
				if scenario == "reuse-same" {
					next := req
					next.OperationID, next.Sequence = uuid.NewString(), 2
					next.Archive.SHA256 = strings.Repeat("f", 64)
					if _, err := c.RestoreCheckpoint(ctx, next, uuid.NewString(), artifacts, store); err == nil || !strings.Contains(err.Error(), "SHA-256") {
						t.Fatalf("expected download to fail before import: %v", err)
					}
					if err := c.ImportBox(ctx, target, fixture.Path); err != nil {
						t.Fatalf("published Box blocked its own replay: %v", err)
					}
					if id, err := c.nativeBoxID(target); err != nil || id != replay.NativeID {
						t.Fatalf("replay changed the published ID: %q %v", id, err)
					}
					return
				}
				if scenario == "reuse-predecessor" {
					next := req
					next.OperationID, next.Sequence = uuid.NewString(), 2
					r.Backend = pendingPredecessor{nativeCheckpointRecovery{client: c, target: target}}
					if _, err := r.Restore(ctx, next, uuid.NewString()); err == nil || !strings.Contains(err.Error(), "predecessor removal interrupted") {
						t.Fatalf("expected interrupted cleanup: %v", err)
					}
					// Destroy invalidates the journal and removes the published Box first.
					published, err := c.nativeBoxID(target)
					if err != nil || published == replay.NativeID {
						t.Fatalf("missing replacement: %q %v", published, err)
					}
					lease, err := c.checkpointOperations().Lock(ctx, target)
					if err != nil {
						t.Fatal(err)
					}
					err = lease.Invalidate()
					lease.Close()
					if err != nil {
						t.Fatal(err)
					}
					if err := c.runtime.Remove(ctx, published); err != nil {
						t.Fatal(err)
					}
					if err := c.ImportBox(ctx, target, fixture.Path); err == nil {
						t.Error("recreation discarded an outstanding predecessor")
					}
					if err := c.Destroy(ctx, target); err != nil {
						t.Fatal(err)
					}
					if _, err := c.runtime.GetInfo(ctx, replay.NativeID); !sdk.IsNotFound(err) {
						t.Fatalf("predecessor escaped cleanup: %v", err)
					}
					if err := c.ImportBox(ctx, target, fixture.Path); err != nil {
						t.Fatalf("recreation after cleanup failed: %v", err)
					}
					return
				}
				if scenario == "reuse-import" {
					if err := c.Destroy(ctx, target); err != nil {
						t.Fatal(err)
					}
					if err := c.ImportBox(ctx, target, fixture.Path); err != nil {
						t.Fatal(err)
					}
					returned, err := c.runtime.GetInfo(ctx, target)
					if err != nil || returned.ID == backend.id {
						t.Fatalf("expected a newly imported Box: %+v %v", returned, err)
					}
					if mapped, err := c.nativeBoxInfo(ctx, target); err != nil || mapped.ID != returned.ID {
						t.Errorf("return import invisible under the public ID: %+v %v", mapped, err)
					}
					if err := c.Destroy(ctx, target); err != nil {
						t.Fatal(err)
					}
					if _, err := c.runtime.GetInfo(ctx, returned.ID); !sdk.IsNotFound(err) {
						t.Fatalf("Destroy left the returned native Box %s: %v", returned.ID, err)
					}
					return
				}
				if scenario == "restart" {
					return
				}
				alias := target
				if scenario == "reuse-conflict" {
					if err := c.Destroy(ctx, target); err != nil {
						t.Fatal(err)
					}
				} else if scenario != "reuse-public" {
					alias = replay.NativeID
					if err := c.runtime.Remove(ctx, replay.NativeID); err != nil {
						t.Fatal(err)
					}
				}
				bx, err := c.runtime.Import(ctx, fixture.Path, alias)
				if err != nil {
					t.Fatal(err)
				}
				defer bx.Close()
				if scenario == "reuse-conflict" {
					for range 2 {
						if err := c.ImportBox(ctx, target, fixture.Path); err == nil {
							t.Error("return import adopted an unrelated public name")
						}
					}
				}
				if scenario == "reuse-recover" {
					if _, err := c.nativeBoxInfo(ctx, target); err == nil {
						t.Error("reported an alias as the published Box")
					}
					if _, err := c.getOrFetchBox(ctx, target); err == nil {
						t.Error("opened an alias as the published Box")
					}
					next := req
					next.Sequence++
					next.OperationID = uuid.NewString()
					if _, err := c.RestoreCheckpoint(ctx, next, uuid.NewString(), artifacts, store); err == nil {
						t.Error("recovered over an alias of the published Box")
					}
				} else {
					if err := c.RetireCheckpointTarget(ctx, target); err != nil {
						t.Fatal(err)
					}
					if err := c.Destroy(ctx, target); err != nil {
						t.Fatal(err)
					}
					if scenario == "reuse-public" {
						if _, err := c.runtime.GetInfo(ctx, replay.NativeID); !sdk.IsNotFound(err) {
							t.Errorf("retained published Box: %v", err)
						}
					}
				}
				if info, err := c.runtime.GetInfo(ctx, bx.ID()); err != nil || info.ID != bx.ID() {
					t.Fatalf("deleted an unrelated Box named %s: %v", alias, err)
				}
				return
			}
			if scenario == "create-replace" || strings.HasPrefix(scenario, "create-lost-") {
				lease, err := c.checkpointOperations().Lock(ctx, target)
				if err != nil {
					t.Fatal(err)
				}
				err = lease.Invalidate()
				lease.Close()
				if err != nil {
					t.Fatal(err)
				}
				path := filepath.Join(c.checkpointOperations().Root, fmt.Sprintf("%x.json", sha256.Sum256([]byte(target))))
				before, err := os.ReadFile(path)
				if err != nil {
					t.Fatal(err)
				}
				nativeCreate := strings.HasPrefix(scenario, "create-lost-native")
				skipStart, outbound := true, true
				create := dto.CreateBoxDTO{Id: target, Image: image, OutboundEnabled: &outbound, SkipStart: &skipStart}
				if nativeCreate {
					create.NativeVmm = scenario == "create-lost-native-vmm"
					if _, _, err := c.Create(ctx, create); err != nil {
						t.Fatal(err)
					}
				} else if err := c.ImportBox(ctx, target, fixture.Path); err != nil {
					t.Fatal(err)
				}
				returned, err := c.runtime.GetInfo(ctx, target)
				if err != nil {
					t.Fatal(err)
				}
				if strings.HasPrefix(scenario, "create-lost-") {
					if create.NativeVmm && returned.Vmm != sdk.VmmNative {
						t.Fatalf("expected a Native replacement, got %s", returned.Vmm)
					}
					// The native disk survived, but the Runner never published the ID.
					if err := c.Close(); err != nil {
						t.Fatal(err)
					}
					if err := os.WriteFile(path, before, 0600); err != nil {
						t.Fatal(err)
					}
					c = open()
					if strings.HasSuffix(scenario, "-delete") {
						if err := c.Destroy(ctx, target); err != nil {
							t.Fatal(err)
						}
						for _, id := range []string{backend.id, returned.ID} {
							if _, err := c.runtime.GetInfo(ctx, id); !sdk.IsNotFound(err) {
								t.Errorf("replacement escaped destroy: %s", id)
							}
						}
						return
					}
					if nativeCreate {
						create.NativeVmm = !create.NativeVmm
						if id, _, err := c.Create(ctx, create); err != nil || id != returned.ID {
							t.Fatalf("cannot reconcile committed create %s: %q %v", returned.ID, id, err)
						}
						if info, err := c.nativeBoxInfo(ctx, target); err != nil || info.Vmm != returned.Vmm {
							t.Fatalf("expected saved VMM %s after replay, got %+v: %v", returned.Vmm, info, err)
						}
					} else if err := c.ImportBox(ctx, target, fixture.Path); err != nil {
						t.Fatalf("cannot reconcile committed import: %v", err)
					}
					if id, err := c.nativeBoxID(target); err != nil || id != returned.ID {
						t.Fatalf("replay did not recover the native identity: %q, %v", id, err)
					}
				}
				// Only a stopped import can be recovered. SkipStart left a
				// newly created replacement configured, ready for deletion.
				if !nativeCreate {
					next := req
					next.Mode, next.Sequence, next.OperationID = "recover", 2, uuid.NewString()
					if _, err := c.RestoreCheckpoint(ctx, next, uuid.NewString(), artifacts, store); err != nil {
						t.Fatal(err)
					}
				}
				if err := c.Destroy(ctx, target); err != nil {
					t.Fatal(err)
				}
				for _, id := range []string{backend.id, returned.ID} {
					if _, err := c.runtime.GetInfo(ctx, id); !sdk.IsNotFound(err) {
						t.Errorf("replacement orphaned disk %s: %v", id, err)
					}
				}
				return
			}
			if scenario == "retire" || scenario == "create-alias" || strings.HasPrefix(scenario, "create-failed-") {
				var aliasID string
				if scenario != "retire" {
					if scenario == "create-failed-create" {
						outbound := true
						if _, _, err := c.Create(ctx, dto.CreateBoxDTO{Id: target, OutboundEnabled: &outbound}); err == nil || !strings.Contains(err.Error(), "failed to create box") {
							t.Fatalf("expected a failed native create: %v", err)
						}
					}
					if scenario == "create-failed-return" {
						if err := c.ImportBox(ctx, target, filepath.Join(home, "absent.boxlite")); err == nil {
							t.Fatal("missing archive succeeded")
						}
					}
					other, err := c.runtime.Import(ctx, fixture.Path, target)
					if err != nil {
						t.Fatal(err)
					}
					aliasID = other.ID()
					other.Close()
					if info, err := c.nativeBoxInfo(ctx, target); err == nil || info != nil {
						t.Errorf("unpublished create exposed public alias: %+v %v", info, err)
					}
					if bx, err := c.getOrFetchBox(ctx, target); err == nil || bx != nil {
						t.Errorf("unpublished create opened public alias: %v", err)
					}
					inventory, err := c.listPublicBoxes(ctx)
					if err != nil {
						t.Fatal(err)
					}
					for _, info := range inventory {
						if info.ID == aliasID {
							t.Error("unpublished create exposed public alias in inventory")
						}
					}
					if err := c.ImportBox(ctx, target, fixture.Path); err == nil {
						t.Error("ordinary import adopted an unrelated name during interrupted create")
					}
				}
				if err := c.RetireCheckpointTarget(ctx, target); err != nil {
					t.Fatal(err)
				}
				if err := c.Destroy(ctx, target); err != nil {
					t.Fatal(err)
				}
				if _, err := c.runtime.GetInfo(ctx, backend.id); !sdk.IsNotFound(err) {
					t.Fatalf("retained interrupted import %s: %v", backend.id, err)
				}
				if aliasID != "" {
					if other, err := c.runtime.GetInfo(ctx, aliasID); err != nil || other.ID != aliasID {
						t.Fatalf("retiring unpublished create removed unrelated Box %s: %v", aliasID, err)
					}
				}
				return
			}
			if scenario != "occupied" {
				if err := c.runtime.Remove(ctx, backend.id); err != nil {
					t.Fatal(err)
				}
			}
			var otherID string
			if scenario == "wrong-sequence" {
				other := req
				other.Sequence++
				r.Operations = checkpoint.Operations{Root: filepath.Join(t.TempDir(), "other")}
				backend.id = ""
				if _, err := r.Restore(ctx, other, uuid.NewString()); err == nil || backend.id == "" {
					t.Fatalf("failed to prepare another operation: %v", err)
				}
				otherID = backend.id
			} else {
				bx, err := c.runtime.Import(ctx, fixture.Path, name)
				if err != nil {
					t.Fatal(err)
				}
				otherID = bx.ID()
				bx.Close()
			}
			if scenario == "create-conflict" {
				outbound, skip := true, true
				_, _, err := c.Create(ctx, dto.CreateBoxDTO{Id: target, Image: image, OutboundEnabled: &outbound, SkipStart: &skip})
				if err == nil || !strings.Contains(err.Error(), "cannot verify checkpoint candidate") {
					t.Errorf("create must reject a conflicting candidate: %v", err)
				}
				if err := c.ImportBox(ctx, target, fixture.Path); err == nil || !strings.Contains(err.Error(), "cannot verify checkpoint candidate") {
					t.Errorf("import must reject a conflicting candidate: %v", err)
				}
				if _, err := c.runtime.GetInfo(ctx, target); !sdk.IsNotFound(err) {
					t.Errorf("unexpected replacement under the public name: %v", err)
				}
			} else if scenario == "destroy" {
				if err := c.RetireCheckpointTarget(ctx, target); err != nil {
					t.Fatal(err)
				}
				if err := c.Destroy(ctx, target); err == nil {
					t.Error("cleanup did not report a conflicting candidate")
				}
				if _, err := c.runtime.GetInfo(ctx, oldID); !sdk.IsNotFound(err) {
					t.Errorf("retired predecessor retained during candidate conflict: %v", err)
				}
			} else {
				if _, err := c.RestoreCheckpoint(ctx, req, uuid.NewString(), artifacts, store); err == nil {
					t.Error("adopted a different Box under the temporary name")
				}
				if info, err := c.nativeBoxInfo(ctx, target); err != nil || info.ID != oldID {
					t.Errorf("replaced the predecessor %s: %+v %v", oldID, info, err)
				}
			}
			if info, err := c.runtime.GetInfo(ctx, otherID); err != nil || info.ID != otherID {
				t.Fatalf("deleted unrelated native Box %s: %v", otherID, err)
			}
		})
	}
}

func TestCheckpointNativeCreatePublicationFailure(t *testing.T) {
	ctx := t.Context()
	home := t.TempDir()
	rt, err := sdk.NewRuntime(sdk.WithHomeDir(home))
	if err != nil {
		t.Fatal(err)
	}
	c := &Client{runtime: rt, homeDir: home, boxes: make(map[string]*sdk.Box), logger: slog.New(slog.NewTextHandler(io.Discard, nil))}
	defer c.Close()
	outbound, skip := true, true
	create := dto.CreateBoxDTO{
		Id: "source", Image: "example.invalid/app@sha256:" + strings.Repeat("a", 64),
		OutboundEnabled: &outbound, SkipStart: &skip,
	}
	// Block journal publication between the initial check and the native create.
	path := filepath.Join(c.checkpointOperations().Root, checkpointDigest([]byte(create.Id))+".json")
	c.clearPublishedRunner = func() error { return os.Mkdir(path, 0700) }
	if _, _, err := c.Create(ctx, create); err == nil || !strings.Contains(err.Error(), "record created Box") {
		t.Fatalf("expected journal failure: %v", err)
	}
	if _, err := rt.GetInfo(ctx, create.Id); !sdk.IsNotFound(err) {
		t.Fatalf("unpublished Box still present: %v", err)
	}
	if err := os.Remove(path); err != nil {
		t.Fatal(err)
	}
	c.clearPublishedRunner = nil
	if _, _, err := c.Create(ctx, create); err != nil {
		t.Fatalf("retry after journal repair: %v", err)
	}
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

func TestLegacyAgentNativeDiskTransfer(t *testing.T) {
	ctx := t.Context()
	home := t.TempDir()
	rt, err := sdk.NewRuntime(sdk.WithHomeDir(home))
	if err != nil {
		t.Fatal(err)
	}
	client := &Client{runtime: rt, homeDir: home, boxes: make(map[string]*sdk.Box),
		logger: slog.New(slog.NewTextHandler(io.Discard, nil)), testAgentRoot: t.TempDir()}
	defer client.Close()
	installOpenCodeFixture(t, client.testAgentRoot)
	image := "example.invalid/app@sha256:" + strings.Repeat("b", 64)
	seed := checkpointSourceFixture(t, image,
		map[string]any{"host_path": agentTarget + "/.bundles/" + strings.Repeat("a", 64), "guest_path": agentTarget, "read_only": true},
		map[string]any{"host_path": client.testAgentRoot, "guest_path": "/workspace", "read_only": false})
	// Round-trip through the native exporter so both paths see its actual compressed volume representation.
	original, err := rt.Import(ctx, seed.Path, "source")
	if err != nil {
		t.Fatal(err)
	}
	defer original.Close()
	path, err := original.Export(ctx, t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	if err := client.ImportBox(ctx, "migrated", path); err != nil {
		t.Fatal(err)
	}
	archive := &checkpoint.DownloadedArchive{Path: path, RestoreKey: "restored/1/" + uuid.NewString(), Artifact: checkpoint.Artifact{PinnedImage: image}}
	recovery := nativeCheckpointRecovery{client: client, target: "restored"}
	if _, err := recovery.Import(ctx, archive, map[string]string{"BOXLITE_BOX_ID": "restored"}, "restored"); err != nil {
		t.Fatal(err)
	}
	for _, name := range []string{"migrated", "restored"} {
		box, err := rt.Get(ctx, name)
		if err != nil {
			t.Fatal(err)
		}
		defer box.Close()
		exported, err := box.Export(ctx, t.TempDir())
		if err != nil {
			t.Fatal(err)
		}
		file, err := os.Open(exported)
		if err != nil {
			t.Fatal(err)
		}
		defer file.Close()
		reader, closeReader, err := checkpointArchiveReader(file)
		if err != nil {
			t.Fatal(err)
		}
		defer closeReader()
		_, manifest, err := readCheckpointManifest(reader)
		if err != nil {
			t.Fatal(err)
		}
		checkImportedAgent(t, manifest, client.testAgentRoot)
	}
}

// A split-layout export keeps the source host's versioned tool directories.
// The import copy binds this Runner's shared Agent directory instead.
func TestSplitAgentNativeDiskTransfer(t *testing.T) {
	ctx := t.Context()
	home := t.TempDir()
	rt, err := sdk.NewRuntime(sdk.WithHomeDir(home))
	if err != nil {
		t.Fatal(err)
	}
	root := t.TempDir()
	installMigrationCodex(t, root)
	installOpenCodeFixture(t, root)
	client := &Client{runtime: rt, homeDir: home, boxes: make(map[string]*sdk.Box),
		logger: slog.New(slog.NewTextHandler(io.Discard, nil)), testAgentRoot: root}
	defer client.Close()
	image := "example.invalid/app@sha256:" + strings.Repeat("b", 64)
	digest := strings.Repeat("a", 64)
	seed := checkpointSourceFixture(t, image,
		map[string]any{"host_path": filepath.Join(root, codexTarget, "0.177.4/linux-amd64-"+digest), "guest_path": codexTarget, "read_only": true},
		map[string]any{"host_path": filepath.Join(root, openCodeTarget, "2.2.2/linux-amd64"), "guest_path": openCodeTarget, "read_only": true})
	original, err := rt.Import(ctx, seed.Path, "source")
	if err != nil {
		t.Fatal(err)
	}
	defer original.Close()
	path, err := original.Export(ctx, t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	archive := &checkpoint.DownloadedArchive{Path: path, RestoreKey: "restored/1/" + uuid.NewString(), Artifact: checkpoint.Artifact{PinnedImage: image}}
	recovery := nativeCheckpointRecovery{client: client, target: "restored"}
	if _, err := recovery.Import(ctx, archive, map[string]string{"BOXLITE_BOX_ID": "restored"}, "restored"); err != nil {
		t.Fatal(err)
	}
	box, err := rt.Get(ctx, "restored")
	if err != nil {
		t.Fatal(err)
	}
	defer box.Close()
	exported, err := box.Export(ctx, t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	options, err := box.RunnerMigrationSource(ctx)
	if err != nil {
		t.Fatal(err)
	}
	var binds []migrationBind
	if err := json.Unmarshal(options["volumes"], &binds); err != nil || len(binds) != 1 || !binds[0].ReadOnly ||
		binds[0].Host != filepath.Join(root, agentTarget) || binds[0].Guest != agentTarget {
		t.Fatalf("source-host Agent paths survived: %v %v", binds, err)
	}
	file, err := os.Open(exported)
	if err != nil {
		t.Fatal(err)
	}
	defer file.Close()
	reader, closeReader, err := checkpointArchiveReader(file)
	if err != nil {
		t.Fatal(err)
	}
	defer closeReader()
	_, manifest, err := readCheckpointManifest(reader)
	if err != nil {
		t.Fatal(err)
	}
	var parsed struct {
		Options struct {
			Volumes []migrationBind `json:"volumes"`
		} `json:"box_options"`
	}
	if err := json.Unmarshal(manifest, &parsed); err != nil || len(parsed.Options.Volumes) != 1 || parsed.Options.Volumes[0].Host != filepath.Join(root, agentTarget) {
		t.Fatalf("re-export kept a source-host path: %v %v", parsed.Options.Volumes, err)
	}
}

// An unavailable writable source is refused before native restore, so no
// error-state candidate survives and the same operation can be replayed.
func TestCheckpointNativeRestoreRejectsMissingMountBeforeCandidate(t *testing.T) {
	ctx := t.Context()
	c := migrationRunner(t)
	image := "example.invalid/app@sha256:" + strings.Repeat("c", 64)
	missing := filepath.Join(t.TempDir(), "removed", "share")
	seed := checkpointSourceFixture(t, image, map[string]any{"host_path": missing, "guest_path": "/share", "read_only": false})
	data, err := os.ReadFile(seed.Path)
	if err != nil {
		t.Fatal(err)
	}
	artifacts := checkpoint.Artifacts{Root: t.TempDir()}
	store := &nativeArchiveStore{data: data}
	op, target := uuid.NewString(), uuid.NewString()
	artifact := checkpoint.Artifact{
		Reference: checkpoint.Reference{CheckpointID: op, ExportJobID: uuid.NewString(), SourceBoxID: target, ArcPath: "gs://test-bucket/" + op + ".boxlite"},
		SHA256:    seed.SHA256, SizeBytes: int64(len(data)), PinnedImage: image,
	}
	req := checkpoint.RestoreRequest{OperationID: op, Target: target, Sequence: 1, Mode: "create", Archive: artifact, PlatformEnv: map[string]string{"BOXLITE_BOX_ID": target}}
	if _, err := c.RestoreCheckpoint(ctx, req, uuid.NewString(), artifacts, store); err == nil || !strings.Contains(err.Error(), "/share") || strings.Contains(err.Error(), missing) {
		t.Fatalf("expected the missing mount to be refused without its host path, got %v", err)
	}
	for _, name := range []string{target, req.CandidateName()} {
		if _, err := c.runtime.GetInfo(ctx, name); !sdk.IsNotFound(err) {
			t.Fatalf("failed import left native Box %s: %v", name, err)
		}
	}
	if boxes, err := c.ListInfo(ctx); err != nil || len(boxes) != 0 {
		t.Fatalf("failed import published a Box: %#v %v", boxes, err)
	}
	if err := os.MkdirAll(missing, 0o755); err != nil {
		t.Fatal(err)
	}
	if result, err := c.RestoreCheckpoint(ctx, req, uuid.NewString(), artifacts, store); err != nil || result.NativeID == "" {
		t.Fatalf("replay after provisioning failed: %+v %v", result, err)
	}
}

// Migration jobs see two independent BOXLITE_HOME directories, the shared
// archive transport and the same public Box name on both sides of cutover.
type interruptedKeylessRecovery struct{ nativeCheckpointRecovery }

func (r interruptedKeylessRecovery) Import(ctx context.Context, archive *checkpoint.DownloadedArchive, _ map[string]string, name string) (string, error) {
	bx, err := r.client.runtime.Import(ctx, archive.Path, name)
	if err != nil {
		return "", err
	}
	bx.Close()
	return "", fmt.Errorf("lost keyless import result")
}

func migrationRef(id string) checkpoint.Reference {
	op := uuid.NewString()
	return checkpoint.Reference{CheckpointID: op, ExportJobID: uuid.NewString(), SourceBoxID: id, ArcPath: "gs://test-bucket/migrations/" + op + "/archive.boxlite"}
}

func TestMigrationNativeReclaimRequiresConfirmedAbsence(t *testing.T) {
	ctx := t.Context()
	c := migrationRunner(t)
	const target = "source"
	fixture := checkpointSourceFixture(t, "example.invalid/app@sha256:"+strings.Repeat("a", 64))
	bx, err := c.runtime.Import(ctx, fixture.Path, target)
	if err != nil {
		t.Fatal(err)
	}
	id := bx.ID()
	bx.Close()
	disk := filepath.Join(c.homeDir, "boxes", id, "disks", "disk.qcow2")
	if err := c.reclaimMigrationDirectory(ctx, id); err == nil || !strings.Contains(err.Error(), "still exists") {
		t.Fatalf("reclaimed a registered native disk: %v", err)
	}
	if err := c.DiscardMigrationSource(ctx, migrationRef(target), "../"+id); err == nil {
		t.Error("discard accepted a non-local native ID")
	}
	if err := c.Close(); err != nil {
		t.Fatal(err)
	}
	if err := c.DiscardMigrationSource(ctx, migrationRef(target), id); err == nil {
		t.Error("discard succeeded while the runtime was unavailable")
	}
	if err := c.reclaimMigrationDirectory(ctx, id); err == nil {
		t.Error("runtime lookup failure permitted physical deletion")
	}
	if stat, err := os.Stat(disk); err != nil || stat.Size() == 0 {
		t.Fatalf("lost the source disk: %v", err)
	}
}

func TestMigrationDiscardWithKeylessRecovery(t *testing.T) {
	ctx := t.Context()
	a := migrationRunner(t)
	target := uuid.NewString()
	fixture := checkpointSourceFixture(t, "example.invalid/app@sha256:"+strings.Repeat("a", 64))
	source, err := a.runtime.Import(ctx, fixture.Path, target)
	if err != nil {
		t.Fatal(err)
	}
	native := source.ID()
	source.Close()
	artifacts := checkpoint.Artifacts{Root: t.TempDir()}
	store := &migrationArchiveStore{}
	capture := func() checkpoint.Artifact {
		ref := checkpoint.Reference{CheckpointID: uuid.NewString(), ExportJobID: uuid.NewString(), SourceBoxID: target, ArcPath: "gs://test-bucket/migrations/" + uuid.NewString() + "/archive.boxlite"}
		archive, err := artifacts.Export(ctx, ref, func(ctx context.Context, dir string) (checkpoint.CaptureResult, error) {
			return a.ExportMigration(ctx, ref, dir, nil)
		})
		if err != nil || archive.SourceNativeID != native {
			t.Fatalf("expected original disk: %+v %v", archive, err)
		}
		if _, err := artifacts.Upload(ctx, archive, store); err != nil {
			t.Fatal(err)
		}
		return archive
	}
	request := checkpoint.RestoreRequest{
		OperationID: uuid.NewString(), Sequence: 1, Target: target, Mode: "recover",
		PlatformEnv: map[string]string{"BOXLITE_BOX_ID": target}, Archive: capture(),
	}
	r := checkpoint.Restorer{
		Operations: a.checkpointOperations(), Artifacts: artifacts, Store: store,
		Backend: interruptedKeylessRecovery{nativeCheckpointRecovery{client: a, target: target}},
	}
	if _, err := r.Restore(ctx, request, uuid.NewString()); err == nil || !strings.Contains(err.Error(), "lost keyless import result") {
		t.Fatalf("expected interrupted recovery: %v", err)
	}
	unverified, err := a.runtime.GetInfo(ctx, request.CandidateName())
	if err != nil {
		t.Fatal(err)
	}
	if err := a.ReleaseMigrationSource(ctx, request.Archive.Reference); err != nil {
		t.Fatal(err)
	}
	migration := capture()
	for range 2 {
		id, err := artifacts.RetireMigration(ctx, migration.Reference, store, true)
		if err != nil || id != native {
			t.Fatalf("discard identity: %q %v", id, err)
		}
		if err := a.DiscardMigrationSource(ctx, migration.Reference, id); err != nil {
			t.Fatal(err)
		}
	}
	if _, err := a.runtime.GetInfo(ctx, native); !sdk.IsNotFound(err) || store.data != nil {
		t.Fatalf("source or archive survived discard: %v", err)
	}
	if other, err := a.runtime.GetInfo(ctx, unverified.ID); err != nil || other.ID != unverified.ID {
		t.Fatalf("discard removed the unverified disk: %v", err)
	}
}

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
	fixture := checkpointSourceFixture(t, cachedMigrationImage(t, a))
	orig, err := a.runtime.Import(ctx, fixture.Path, publicID)
	if err != nil {
		t.Fatal(err)
	}
	native := orig.ID()
	orig.Close()
	artifacts := checkpoint.Artifacts{Root: filepath.Join(a.homeDir, "work", "checkpoints")}
	ref := checkpoint.Reference{CheckpointID: uuid.NewString(), ExportJobID: uuid.NewString(), SourceBoxID: publicID, ArcPath: "gs://test-bucket/migrations/" + uuid.NewString() + "/archive.boxlite"}
	archive, err := artifacts.Export(ctx, ref, func(ctx context.Context, dir string) (checkpoint.CaptureResult, error) {
		return a.ExportMigration(ctx, ref, dir, nil)
	})
	if err != nil || archive.SourceNativeID != native {
		t.Fatalf("capture: %+v %v", archive, err)
	}
	store := &migrationArchiveStore{}
	if _, err := artifacts.Upload(ctx, archive, store); err != nil {
		t.Fatal(err)
	}
	req := checkpoint.RestoreRequest{OperationID: ref.CheckpointID, Sequence: 1, Mode: "create", Target: publicID, Archive: archive, PlatformEnv: map[string]string{"BOXLITE_BOX_ID": publicID}}
	wrong := req
	wrong.Archive.PinnedImage = "example.invalid/app@sha256:" + strings.Repeat("b", 64)
	other := migrationRunner(t)
	if _, err := other.RestoreCheckpoint(ctx, wrong, uuid.NewString(), checkpoint.Artifacts{Root: t.TempDir()}, &nativeArchiveStore{data: store.data}); err == nil || !strings.Contains(err.Error(), "differs from the pinned image") {
		t.Fatalf("configuration from another build: %v", err)
	}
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
	settings := filepath.Join(b.homeDir, "boxes", first.NativeID, "runner-restart.json")
	if err := os.Rename(settings, settings+".lost"); err != nil {
		t.Fatal(err)
	}
	if _, err := b.RestoreCheckpoint(ctx, req, uuid.NewString(), dest, store); err == nil {
		t.Fatal("replay accepted a disk after losing its only restart configuration")
	}
	if err := os.Rename(settings+".lost", settings); err != nil {
		t.Fatal(err)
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
	if bytes.Contains(migrationManifest(t, captured.ArchivePath), []byte(`"runner_restart"`)) {
		t.Error("ordinary checkpoint exposed private restart settings")
	}
	sourceID, err := artifacts.RetireMigration(ctx, ref, store, true)
	if err != nil {
		t.Fatal(err)
	}
	if err := a.DiscardMigrationSource(ctx, ref, sourceID); err != nil {
		t.Fatal(err)
	}
	if _, err := a.runtime.GetInfo(ctx, native); !sdk.IsNotFound(err) {
		t.Fatalf("source cleanup: %v", err)
	}
	disk := filepath.Join(b.homeDir, "boxes", first.NativeID, "disks", "disk.qcow2")
	if _, err := os.Stat(disk); err != nil {
		t.Fatal(err)
	}
	var replacementID string
	if os.Geteuid() != 0 {
		if err := os.Chmod(filepath.Dir(disk), 0500); err != nil {
			t.Fatal(err)
		}
		cancelErr := b.CancelMigration(ctx, req)
		if err := os.Chmod(filepath.Dir(disk), 0700); err != nil {
			t.Fatal(err)
		}
		if cancelErr == nil {
			t.Error("rollback reported success with a read-only disk still present")
		}
		replacement, err := b.runtime.Import(ctx, fixture.Path, "checkpoint-"+req.OperationID)
		if err != nil {
			t.Fatal(err)
		}
		replacementID = replacement.ID()
		replacement.Close()
	}
	if err := b.CancelMigration(ctx, req); err != nil {
		t.Fatal(err)
	}
	if _, err := os.Stat(disk); !os.IsNotExist(err) {
		t.Fatalf("rollback retry left the candidate disk: %v", err)
	}
	if replacementID != "" {
		if _, err := b.runtime.GetInfo(ctx, replacementID); err != nil {
			t.Fatalf("rollback retry affected the replacement: %v", err)
		}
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

func migrationGuestImage() string {
	registry := os.Getenv("BOXLITE_TEST_REGISTRY")
	if registry == "" {
		registry = "docker.io"
	}
	return registry + "/library/alpine:3.21"
}

// Use a registry build with real, digest-verified defaults. The empty disk
// fixtures only test import and publication, so these tests need no VM.
func cachedMigrationImage(t *testing.T, source *Client) string {
	t.Helper()
	name := strings.TrimSuffix(migrationGuestImage(), ":3.21")
	if _, err := source.PullImage(t.Context(), migrationGuestImage()); err != nil {
		t.Fatal(err)
	}
	images, err := source.runtime.Images()
	if err != nil {
		t.Fatal(err)
	}
	defer images.Close()
	info, err := images.Get(t.Context(), name)
	if err != nil || len(info.Versions) != 1 {
		t.Fatalf("expected one cached build of %s: %+v, %v", name, info, err)
	}
	return name + "@" + info.Versions[0].Digest
}

func migrationRunner(t *testing.T) *Client {
	t.Helper()
	if volumeMountBasePathOverride == "" {
		useVolumeMountBasePath(t, t.TempDir())
	}
	return openMigrationRunner(t, t.TempDir())
}

func openMigrationRunner(t *testing.T, home string) *Client {
	t.Helper()
	opts := []sdk.RuntimeOption{sdk.WithHomeDir(home)}
	if host := os.Getenv("BOXLITE_TEST_REGISTRY"); host != "" {
		opts = append(opts, sdk.WithImageRegistry(sdk.ImageRegistry{Host: host, Transport: sdk.RegistryTransportHTTP, Search: true}))
	}
	rt, err := sdk.NewRuntime(opts...)
	if err != nil {
		t.Fatal(err)
	}
	c := &Client{
		runtime: rt, homeDir: home, boxes: make(map[string]*sdk.Box),
		pendingImageReports: make(map[string]PulledImage),
		logger:              slog.New(slog.NewTextHandler(io.Discard, nil)),
	}
	t.Cleanup(func() { _ = c.Close() })
	return c
}

type lostMigrationReceipt struct {
	nativeCheckpointRecovery
	id string
}

func (b *lostMigrationReceipt) Import(ctx context.Context, archive *checkpoint.DownloadedArchive, env map[string]string, name string) (string, error) {
	id, err := b.nativeCheckpointRecovery.Import(ctx, archive, env, name)
	if err != nil {
		return "", err
	}
	b.id = id
	return "", fmt.Errorf("interrupted after native import")
}

func TestMigrationReplayWithoutAgents(t *testing.T) {
	ctx := t.Context()
	image := cachedMigrationImage(t, migrationRunner(t))
	fixture := checkpointSourceFixture(t, image)
	data, err := os.ReadFile(fixture.Path)
	if err != nil {
		t.Fatal(err)
	}
	for _, scenario := range []string{"interrupted", "rollback", "retire", "replaced", "preexisting", "cancel-before-restore", "destroy-before-import"} {
		t.Run(scenario, func(t *testing.T) {
			c := migrationRunner(t)
			if scenario == "retire" || scenario == "destroy-before-import" {
				previous := volumeMountBasePathOverride
				volumeMountBasePathOverride = t.TempDir()
				t.Cleanup(func() { volumeMountBasePathOverride = previous })
			}
			id, op := uuid.NewString(), uuid.NewString()
			record := checkpoint.Artifact{
				Reference:      checkpoint.Reference{CheckpointID: op, ExportJobID: uuid.NewString(), SourceBoxID: id, ArcPath: "gs://test-bucket/migrations/" + op + "/archive.boxlite"},
				SourceNativeID: "source", SHA256: fixture.SHA256, SizeBytes: int64(len(data)), PinnedImage: image,
			}
			req := checkpoint.RestoreRequest{OperationID: op, Target: id, Sequence: 1, Mode: "create", Archive: record, PlatformEnv: map[string]string{"BOXLITE_BOX_ID": id}}
			artifacts := checkpoint.Artifacts{Root: t.TempDir()}
			store := &nativeArchiveStore{data: data}
			if scenario == "preexisting" || scenario == "cancel-before-restore" || scenario == "destroy-before-import" {
				bx, err := c.runtime.Import(ctx, fixture.Path, "checkpoint-"+op)
				if err != nil {
					t.Fatal(err)
				}
				defer bx.Close()
				if scenario != "cancel-before-restore" {
					if _, err := c.RestoreCheckpoint(ctx, req, uuid.NewString(), artifacts, store); err == nil {
						t.Fatal("adopted a candidate before the journal entered importing")
					}
				}
				if scenario == "destroy-before-import" {
					if err := c.Destroy(ctx, id); err == nil {
						t.Fatal("did not report unrelated candidate during destroy")
					}
					if info, err := c.runtime.GetInfo(ctx, bx.ID()); err != nil || info.ID != bx.ID() {
						t.Fatalf("destroy removed an unrelated disk %s: %v", bx.ID(), err)
					}
					return
				}
				for range 2 {
					if err := c.CancelMigration(ctx, req); err != nil {
						t.Fatal(err)
					}
					if info, err := c.runtime.GetInfo(ctx, bx.ID()); err != nil || info.ID != bx.ID() {
						t.Fatalf("rollback removed an unrelated disk %s: %v", bx.ID(), err)
					}
				}
				return
			}
			backend := &lostMigrationReceipt{nativeCheckpointRecovery: nativeCheckpointRecovery{client: c, target: id, migration: true}}
			first := checkpoint.Restorer{Operations: c.checkpointOperations(), Backend: backend, Artifacts: artifacts, Store: store}
			if _, err := first.Restore(ctx, req, uuid.NewString()); err == nil || backend.id == "" {
				t.Fatalf("failed to interrupt after import: id=%s err=%v", backend.id, err)
			}
			if scenario == "retire" {
				if err := c.RetireCheckpointTarget(ctx, id); err != nil {
					t.Fatal(err)
				}
				if err := c.Destroy(ctx, id); err != nil {
					t.Fatal(err)
				}
				if _, err := c.runtime.GetInfo(ctx, backend.id); !sdk.IsNotFound(err) {
					t.Fatalf("destroy missed interrupted import %s: %v", backend.id, err)
				}
				return
			}
			if scenario == "replaced" {
				if err := c.runtime.Remove(ctx, backend.id); err != nil {
					t.Fatal(err)
				}
				other, err := c.runtime.Import(ctx, fixture.Path, "checkpoint-"+op)
				if err != nil {
					t.Fatal(err)
				}
				defer other.Close()
				if _, err := c.RestoreCheckpoint(ctx, req, uuid.NewString(), artifacts, store); err == nil {
					t.Error("published a replacement disk with another native ID")
				}
				if err := c.CancelMigration(ctx, req); err == nil {
					t.Fatal("rollback did not report an unverified candidate")
				}
				if info, err := c.runtime.GetInfo(ctx, other.ID()); err != nil || info.ID != other.ID() {
					t.Fatalf("rollback removed replacement %s: %v", other.ID(), err)
				}
				return
			}
			if scenario == "rollback" {
				if err := c.CancelMigration(ctx, req); err != nil {
					t.Fatal(err)
				}
				if _, err := c.runtime.GetInfo(ctx, backend.id); !sdk.IsNotFound(err) {
					t.Fatalf("rollback left the interrupted import %s: %v", backend.id, err)
				}
				return
			}
			replay, err := c.RestoreCheckpoint(ctx, req, uuid.NewString(), artifacts, store)
			if err != nil || replay.NativeID != backend.id || store.downloads != 1 {
				t.Fatalf("failed to recover original candidate %s: %+v err=%v downloads=%d", backend.id, replay, err, store.downloads)
			}
		})
	}
}

func TestMigrationAgentBinding(t *testing.T) {
	ctx := t.Context()
	root := t.TempDir()
	installMigrationCodex(t, root)
	installOpenCodeFixture(t, root)
	image := cachedMigrationImage(t, migrationRunner(t))
	host := filepath.Join(root, agentTarget, ".bundles", strings.Repeat("a", 64))
	fixture := checkpointSourceFixture(t, image, map[string]any{"host_path": host, "guest_path": agentTarget, "read_only": true})
	data, err := os.ReadFile(fixture.Path)
	if err != nil {
		t.Fatal(err)
	}
	for _, scenario := range []string{"publish", "interrupted", "preflight", "target changed", "rollback", "discard"} {
		t.Run(scenario, func(t *testing.T) {
			c := migrationRunner(t)
			c.testAgentRoot = root
			artifacts := checkpoint.Artifacts{Root: t.TempDir()}
			store := &nativeArchiveStore{data: data}
			id, op := uuid.NewString(), uuid.NewString()
			record := checkpoint.Artifact{
				Reference:      checkpoint.Reference{CheckpointID: op, ExportJobID: uuid.NewString(), SourceBoxID: id, ArcPath: "gs://test-bucket/migrations/" + op + "/archive.boxlite"},
				SourceNativeID: "source", SHA256: fixture.SHA256, SizeBytes: int64(len(data)), PinnedImage: image,
			}
			record.RequiresAgents = true
			req := checkpoint.RestoreRequest{OperationID: op, Target: id, Sequence: 1, Mode: "create", Archive: record, PlatformEnv: map[string]string{"BOXLITE_BOX_ID": id}}
			if scenario == "interrupted" {
				bx, err := c.runtime.RunnerRestore(ctx, fixture.Path, "checkpoint-"+op, req.RestoreKey())
				if err != nil {
					t.Fatal(err)
				}
				defer bx.Close()
				if _, err := c.RestoreCheckpoint(ctx, req, uuid.NewString(), artifacts, store); err == nil || !strings.Contains(err.Error(), "destination Agent directory") {
					t.Fatalf("expected rejection for a stale bundle, got %v", err)
				}
				return
			}
			if scenario == "target changed" {
				backend := &lostMigrationReceipt{nativeCheckpointRecovery: nativeCheckpointRecovery{client: c, target: id, migration: true, requiresAgents: true}}
				first := checkpoint.Restorer{Operations: c.checkpointOperations(), Backend: backend, Artifacts: artifacts, Store: store}
				if _, err := first.Restore(ctx, req, uuid.NewString()); err == nil || backend.id == "" {
					t.Fatalf("failed to interrupt after import: id=%s err=%v", backend.id, err)
				}
				dir := filepath.Join(root, codexTarget)
				if err := os.Chmod(dir, 0o777); err != nil {
					t.Fatal(err)
				}
				defer os.Chmod(dir, 0o755)
				if _, err := c.RestoreCheckpoint(ctx, req, uuid.NewString(), artifacts, store); err == nil || !strings.Contains(err.Error(), "unsafe agent directory") {
					t.Fatalf("expected rejection on replay with an unsafe destination: %v", err)
				}
				if err := os.Chmod(dir, 0o755); err != nil {
					t.Fatal(err)
				}
				again, err := c.RestoreCheckpoint(ctx, req, uuid.NewString(), artifacts, store)
				if err != nil || again.NativeID != backend.id || store.downloads != 1 {
					t.Fatalf("failed to resume %s after repair: %+v err=%v downloads=%d", backend.id, again, err, store.downloads)
				}
				return
			}
			if scenario == "preflight" {
				dir := filepath.Join(root, codexTarget)
				if err := os.Chmod(dir, 0o777); err != nil {
					t.Fatal(err)
				}
				defer os.Chmod(dir, 0o755)
				if _, err := c.RestoreCheckpoint(ctx, req, uuid.NewString(), artifacts, store); err == nil {
					t.Fatal("accepted unsafe Codex installation")
				}
				if _, err := c.runtime.GetInfo(ctx, "checkpoint-"+op); !sdk.IsNotFound(err) {
					t.Fatalf("created candidate before preflight: %v", err)
				}
				return
			}
			result, err := c.RestoreCheckpoint(ctx, req, uuid.NewString(), artifacts, store)
			if err != nil {
				t.Fatal(err)
			}
			bx, err := c.runtime.Get(ctx, result.NativeID)
			if err != nil {
				t.Fatal(err)
			}
			options, err := bx.RunnerMigrationSource(ctx)
			bx.Close()
			if err != nil {
				t.Fatal(err)
			}
			var binds []migrationBind
			if err := json.Unmarshal(options["volumes"], &binds); err != nil || len(binds) != 1 || !binds[0].ReadOnly || binds[0].Host != filepath.Join(root, agentTarget) || binds[0].Guest != agentTarget {
				t.Fatalf("unexpected destination bind: %v %v", binds, err)
			}
			switch scenario {
			case "publish":
				again, err := c.RestoreCheckpoint(ctx, req, uuid.NewString(), artifacts, store)
				if err != nil || again != result || store.downloads != 1 {
					t.Fatalf("unexpected replay: %+v %v", again, err)
				}
			case "rollback", "discard":
				if scenario == "rollback" {
					err = c.CancelMigration(ctx, req)
				} else {
					ref := migrationRef(id)
					if _, err := c.ExportMigration(ctx, ref, t.TempDir(), nil); err != nil {
						t.Fatal(err)
					}
					err = c.DiscardMigrationSource(ctx, ref, result.NativeID)
				}
				if err != nil {
					t.Fatal(err)
				}
				if _, err := c.runtime.GetInfo(ctx, result.NativeID); !sdk.IsNotFound(err) {
					t.Fatalf("left native Box after cleanup: %v", err)
				}
				if err := c.CheckMigrationAgents(); err != nil {
					t.Fatalf("removed the shared Agent directory: %v", err)
				}
			}
		})
	}
}

func TestMigrationDirectAgentSource(t *testing.T) {
	ctx := t.Context()
	c := migrationRunner(t)
	root, err := filepath.EvalSymlinks(t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	c.testAgentRoot = root
	dir := filepath.Join(root, agentTarget)
	writeAgentFixture(t, dir, "opencode/opencode", "codex/bin/codex")
	bx, err := c.runtime.Create(ctx, "alpine:3.21", sdk.WithAutoRemove(false), sdk.WithBindMountReadOnly(dir, agentTarget))
	if err != nil {
		t.Fatal(err)
	}
	defer bx.Close()
	fields, err := bx.RunnerMigrationSource(ctx)
	if err != nil {
		t.Fatal(err)
	}
	if binds, err := c.checkMigrationBindings(fields, nil, targetDisk); err != nil || len(binds) != 1 {
		t.Fatalf("direct Agent mount rejected at source: binds=%v, err=%v", binds, err)
	}
	recovery := nativeCheckpointRecovery{client: c, migration: true}
	if err := recovery.verifyMigrationCandidate(ctx, bx, false); err == nil || !strings.Contains(err.Error(), "differ from the archive") {
		t.Fatalf("replay accepted a bind absent from the archive: %v", err)
	}
	if err := bx.Close(); err != nil {
		t.Fatal(err)
	}
	if err := recovery.verifyMigrationCandidate(ctx, bx, false); err == nil {
		t.Fatal("replay treated an unreadable mount list as empty")
	}
}

func TestDrainPreflightSourceMounts(t *testing.T) {
	if os.Getenv("BOXLITE_TEST_MIGRATION_VM") != "1" {
		t.Skip("requires a virtualization-capable host")
	}
	ctx := t.Context()
	c := migrationRunner(t)
	root, err := filepath.EvalSymlinks(t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	c.testAgentRoot = root
	release := installOpenCodeFixture(t, root)
	id := uuid.NewString()
	bx, err := c.runtime.Create(ctx, migrationGuestImage(), sdk.WithName(id),
		sdk.WithCmd("sleep", "240"), sdk.WithAutoRemove(false), sdk.WithBindMountReadOnly(release, openCodeTarget))
	if err != nil {
		t.Fatal(err)
	}
	defer bx.Close()
	if err := bx.Start(ctx); err != nil {
		t.Fatal(err)
	}
	defer bx.Stop(ctx)
	check, err := c.MigrationSource(ctx, id, nil)
	if err != nil || check.PinnedImage != "" || check.AgentMounts != "unsupported" {
		t.Errorf("OpenCode alone allowed past preflight: %+v err=%v", check, err)
	}
	info, err := bx.Info(ctx)
	if err != nil || info.State != sdk.StateRunning {
		t.Fatalf("source did not stay up: %+v, %v", info, err)
	}
	if err := bx.Stop(ctx); err != nil {
		t.Fatal(err)
	}
	if _, err := c.ExportMigration(ctx, migrationRef(id), t.TempDir(), nil); err == nil || !strings.Contains(err.Error(), "mount") {
		t.Fatalf("unsupported stopped source allowed to export: %v", err)
	}
}

func TestDrainGuestFileRoundTrip(t *testing.T) {
	if os.Getenv("BOXLITE_TEST_MIGRATION_VM") != "1" {
		t.Skip("set BOXLITE_TEST_MIGRATION_VM=1 on a virtualization-capable host")
	}
	for _, layout := range []string{"direct", "bundle", "separate releases"} {
		t.Run(layout, func(t *testing.T) { drainGuestFileRoundTrip(t, layout) })
	}
}

func TestCheckpointNativePlatformEnvironment(t *testing.T) {
	for _, migrate := range []bool{false, true} {
		for _, endpoint := range []string{"", "https://collector.example/v1"} {
			t.Run(fmt.Sprintf("migration=%v/otel=%v", migrate, endpoint != ""), func(t *testing.T) {
				ctx := t.Context()
				client := migrationRunner(t)
				id, sourceID, op := uuid.NewString(), uuid.NewString(), uuid.NewString()
				fixture := checkpointSourceFixture(t, cachedMigrationImage(t, client))
				path, err := prepareImportArchive(fixture.Path, func(raw []byte) ([]byte, error) {
					var manifest map[string]any
					if err := json.Unmarshal(raw, &manifest); err != nil {
						return nil, err
					}
					manifest["box_options"].(map[string]any)["env"] = [][2]string{
						{"APP_MODE", "keep"}, {"BOXLITE_BOX_ID", "old"}, {"BOXLITE_ORGANIZATION_ID", "old"},
						{"BOXLITE_REGION_ID", "old"}, {"BOXLITE_OTEL_ENDPOINT", "old"},
						{"BOXLITE_TRACEPARENT", "stale"}, {"BOXLITE_TRACESTATE", "stale"},
					}
					return json.Marshal(manifest)
				})
				if err != nil {
					t.Fatal(err)
				}
				data, err := os.ReadFile(path)
				if err != nil {
					t.Fatal(err)
				}
				native := ""
				if migrate {
					sourceID = id
					native = "original"
				}
				env := map[string]string{"BOXLITE_BOX_ID": id, "BOXLITE_ORGANIZATION_ID": "org", "BOXLITE_REGION_ID": "region"}
				if endpoint != "" {
					env["BOXLITE_OTEL_ENDPOINT"] = endpoint
				}
				req := checkpoint.RestoreRequest{OperationID: op, Sequence: 1, Target: id, Mode: "create", PlatformEnv: env,
					Archive: checkpoint.Artifact{Reference: checkpoint.Reference{CheckpointID: op, SourceBoxID: sourceID,
						ExportJobID: uuid.NewString(), ArcPath: "gs://bucket/archive.boxlite"}, SourceNativeID: native,
						PinnedImage: fixture.PinnedImage, SHA256: checkpointDigest(data), SizeBytes: int64(len(data))}}
				_, err = client.RestoreCheckpoint(ctx, req, uuid.NewString(), checkpoint.Artifacts{Root: t.TempDir()}, &nativeArchiveStore{data: data})
				if err != nil {
					t.Fatal(err)
				}
				result, err := client.ExportBox(ctx, id, t.TempDir())
				if err != nil {
					t.Fatal(err)
				}
				var saved struct {
					Options struct {
						Env [][2]string `json:"env"`
					} `json:"box_options"`
				}
				if err := json.Unmarshal(migrationManifest(t, result), &saved); err != nil {
					t.Fatal(err)
				}
				got := map[string]string{}
				for _, pair := range saved.Options.Env {
					got[pair[0]] = pair[1]
				}
				if len(got) != len(env)+1 || len(got) != len(saved.Options.Env) || got["APP_MODE"] != "keep" {
					t.Fatalf("unexpected native environment: %#v", got)
				}
				for key, value := range env {
					if got[key] != value {
						t.Errorf("incorrect %s: %q", key, got[key])
					}
				}
			})
		}
	}
}

// A flattened disk contains the application, but the runtime still needs
// the image defaults to start it. Neither destination trusts the source's
// HTTP registry and each opens an empty image store.
func TestMigrationOfflineRestart(t *testing.T) {
	testMigrationOfflineRestart(t, sdk.StateStopped, false)
}

func TestMigrationFailedSource(t *testing.T) {
	testMigrationOfflineRestart(t, sdk.StateFailed, false)
}

func TestMigrationWrittenLegacy(t *testing.T) {
	testMigrationOfflineRestart(t, sdk.StateFailed, true)
}

func TestMigrationStartBeforeSourceRollback(t *testing.T) {
	ctx, id := t.Context(), uuid.NewString()
	client := migrationRunner(t)
	fixture := checkpointSourceFixture(t, "example.invalid/app:1")
	bx, err := client.runtime.Import(ctx, fixture.Path, id)
	if err != nil {
		t.Fatal(err)
	}
	defer bx.Close()
	ref := migrationRef(id)
	if _, err := bx.RunnerExport(ctx, t.TempDir(), ref.MigrationKey()); err != nil {
		t.Fatal(err)
	}
	// Stop at mount validation to exercise admission without booting the synthetic disk.
	opts := dto.StartBoxOptions{Metadata: map[string]string{"volumes": `[{"volumeId":"vol-a","mountPath":"/data","filestore":{}}]`}}
	for _, test := range []string{"no authorization", "denied", "stale key", "canceled"} {
		t.Run(test, func(t *testing.T) {
			startCtx, cancel := context.WithCancel(ctx)
			defer cancel()
			rejected := opts
			if test != "no authorization" {
				rejected.AuthorizeMigrationStart = func(context.Context) (string, error) {
					switch test {
					case "denied":
						return "", errors.New("not assigned")
					case "stale key":
						return ref.CheckpointID + ":" + uuid.NewString(), nil
					default:
						cancel()
						return ref.MigrationKey(), nil
					}
				}
			}
			if _, err := client.Start(startCtx, id, rejected); err == nil || isFilestoreVolumePreparationError(err) {
				t.Fatalf("unauthorized start passed admission: %v", err)
			}
			if err := bx.RunnerCheckMigration(ctx, ref.MigrationKey()); err != nil {
				t.Fatalf("source lost its migration guard: %v", err)
			}
		})
	}
	opts.AuthorizeMigrationStart = func(context.Context) (string, error) { return ref.MigrationKey(), nil }
	if _, err := client.Start(ctx, id, opts); !isFilestoreVolumePreparationError(err) {
		t.Fatalf("authorized start did not reach volume preparation before rollback: %v", err)
	}
	if err := bx.RunnerCheckStart(ctx); err != nil {
		t.Fatalf("authorized start left the source held: %v", err)
	}
	opts.AuthorizeMigrationStart = func(context.Context) (string, error) {
		t.Fatal("ordinary start requested migration authorization")
		return "", nil
	}
	if _, err := client.Start(ctx, id, opts); !isFilestoreVolumePreparationError(err) {
		t.Fatalf("ordinary start failed admission: %v", err)
	}
}

func TestMigrationSourceRestartProtection(t *testing.T) {
	if os.Getenv("BOXLITE_TEST_MIGRATION_VM") != "1" || os.Getenv("BOXLITE_TEST_REGISTRY") == "" {
		t.Skip("requires the migration VM and local registry")
	}
	t.Run("rollback first", func(t *testing.T) { testMigrationSourceRestart(t, false) })
	t.Run("authorized start first", func(t *testing.T) { testMigrationSourceRestart(t, true) })
}

func testMigrationSourceRestart(t *testing.T, startFirst bool) {
	ctx, id := t.Context(), uuid.NewString()
	a := migrationRunner(t)
	bx, err := a.runtime.Create(ctx, migrationGuestImage(), sdk.WithName(id), sdk.WithAutoRemove(false))
	if err != nil {
		t.Fatal(err)
	}
	if err = bx.Start(ctx); err != nil {
		t.Fatal(err)
	}
	if err = bx.Stop(ctx); err != nil {
		t.Fatal(err)
	}
	bx.Close()
	ref := migrationRef(id)
	if _, err := a.ExportMigration(ctx, ref, t.TempDir(), nil); err != nil {
		t.Fatal(err)
	}
	if err := a.Close(); err != nil {
		t.Fatal(err)
	}
	a = openMigrationRunner(t, a.homeDir)
	bx, err = a.runtime.Get(ctx, id)
	if err != nil {
		t.Fatal(err)
	}
	defer bx.Close()
	if _, err := bx.Exec(ctx, "touch", "/after-export"); err == nil || !strings.Contains(err.Error(), "migration") {
		t.Errorf("implicit boot was not blocked by the migration: %v", err)
	}
	if err := bx.Start(ctx); err == nil || !strings.Contains(err.Error(), "migration") {
		t.Errorf("delayed start was not blocked by the migration: %v", err)
	}
	stale := ref
	stale.ExportJobID = uuid.NewString()
	if err := a.ReleaseMigrationSource(ctx, stale); err != nil {
		t.Fatal(err)
	}
	if err := bx.RunnerCheckMigration(ctx, ref.MigrationKey()); err != nil {
		t.Fatalf("stale rollback cleared current restriction: %v", err)
	}
	if startFirst {
		opts := dto.StartBoxOptions{AuthorizeMigrationStart: func(context.Context) (string, error) {
			return ref.MigrationKey(), nil
		}}
		if _, err := a.Start(ctx, id, opts); err != nil {
			t.Fatalf("authorized start before rollback: %v", err)
		}
	}
	for range 2 {
		if err := a.ReleaseMigrationSource(ctx, ref); err != nil {
			t.Fatal(err)
		}
	}
	if startFirst {
		if info, err := bx.Info(ctx); err != nil || info.State != sdk.StateRunning {
			t.Fatalf("late rollback disrupted the running source: %+v, %v", info, err)
		}
	} else if err := bx.Start(ctx); err != nil {
		t.Fatalf("matching rollback did not restore start: %v", err)
	}
	if result, err := bx.Exec(ctx, "test", "!", "-e", "/after-export"); err != nil || result.ExitCode != 0 {
		t.Fatalf("source changed while held offline: %+v, %v", result, err)
	}
	if err := bx.Stop(ctx); err != nil {
		t.Fatal(err)
	}
}

func testMigrationOfflineRestart(t *testing.T, state sdk.State, unmarked bool) {
	t.Helper()
	failed := state == sdk.StateFailed
	if os.Getenv("BOXLITE_TEST_MIGRATION_VM") != "1" || os.Getenv("BOXLITE_TEST_REGISTRY") == "" {
		t.Skip("requires the migration VM and local registry")
	}
	ctx := t.Context()
	id := uuid.NewString()
	a := migrationRunner(t)
	opts := []sdk.BoxOption{sdk.WithName(id), sdk.WithAutoRemove(false),
		sdk.WithCmd("sleep", "240"), sdk.WithEnv("APP", "kept")}
	if unmarked {
		opts = append(opts, sdk.WithDiskSize(2))
	}
	bx, err := a.runtime.Create(ctx, migrationGuestImage(), opts...)
	if err != nil {
		t.Fatal(err)
	}
	defer bx.Close()
	if err := bx.Start(ctx); err != nil {
		t.Fatal(err)
	}
	proof := "printf '%s' \"$(id -u)|$PATH|$APP\""
	before, err := bx.Exec(ctx, "sh", "-c", proof+" > /original && cat /original")
	if err != nil || before.ExitCode != 0 || !strings.HasSuffix(before.Stdout, "|kept") {
		t.Fatalf("source: %+v, %v", before, err)
	}
	if failed {
		result, err := a.ExportMigration(ctx, migrationRef(id), t.TempDir(), nil)
		if err == nil || !strings.Contains(err.Error(), "running") || result.ArchivePath != "" {
			t.Errorf("expected refusal identifying a live source, got %+v, %v", result, err)
		}
	}
	if err := bx.Stop(ctx); err != nil {
		t.Fatal(err)
	}
	if failed {
		native := bx.ID()
		bx.Close()
		if err := a.Close(); err != nil {
			t.Fatal(err)
		}
		// Exercise the runtime's crash recovery with an actual guest disk.
		home := filepath.Join(a.homeDir, "boxes", native)
		if unmarked {
			// This closed, isolated runtime contains just the test Box.
			const clearHistory = `UPDATE box_state SET json=json_remove(json,
				'$.rootfs_initialized', '$.resolved_image', '$.started_at'); SELECT changes();`
			db := filepath.Join(a.homeDir, "db", "boxlite.db")
			if out, err := exec.CommandContext(ctx, "sqlite3", "-bail", db, clearHistory).CombinedOutput(); err != nil || strings.TrimSpace(string(out)) != "1" {
				t.Fatalf("clear initialization history: %s, %v", out, err)
			}
		}
		exit := []byte(`{"type":"signal","exit_code":134,"signal":"SIGABRT"}`)
		if err := os.WriteFile(filepath.Join(home, "exit"), exit, 0600); err != nil {
			t.Fatal(err)
		}
		a = openMigrationRunner(t, a.homeDir)
		info, err := a.nativeBoxInfo(ctx, id)
		if err != nil || info.ID != native || info.State != sdk.StateFailed || info.PID != 0 {
			t.Fatalf("expected failed source with no PID: %+v, %v", info, err)
		}
		if _, err := a.ExportCheckpoint(ctx, id, t.TempDir(), checkpoint.KindDisk); err == nil {
			t.Fatal("public checkpoint accepted a failed source")
		}
		pid := filepath.Join(home, "shim.pid")
		if err := os.WriteFile(pid, []byte("incomplete"), 0600); err != nil {
			t.Fatal(err)
		}
		result, err := a.ExportMigration(ctx, migrationRef(id), t.TempDir(), nil)
		if err == nil || !strings.Contains(err.Error(), "failed") || !strings.Contains(err.Error(), "shim") || result.ArchivePath != "" {
			t.Errorf("expected unverified shim on failed source, got %+v, %v", result, err)
		}
		if err := os.Remove(pid); err != nil {
			t.Fatal(err)
		}
		if unmarked {
			checkDamagedMigrationDisks(t, a, id, filepath.Join(home, "disks", "disk.qcow2"))
		}
	}

	t.Setenv("BOXLITE_TEST_REGISTRY", "")
	for hop := range 2 {
		ref := checkpoint.Reference{CheckpointID: uuid.NewString(), ExportJobID: uuid.NewString(), SourceBoxID: id, ArcPath: "gs://test-bucket/migrations/" + uuid.NewString() + "/archive.boxlite"}
		artifacts := checkpoint.Artifacts{Root: t.TempDir()}
		record, err := artifacts.Export(ctx, ref, func(ctx context.Context, dir string) (checkpoint.CaptureResult, error) {
			return a.ExportMigration(ctx, ref, dir, nil)
		})
		if err != nil {
			t.Fatal(err)
		}
		store := &migrationArchiveStore{}
		if _, err = artifacts.Upload(ctx, record, store); err != nil {
			t.Fatal(err)
		}
		b := migrationRunner(t)
		if _, err := b.PullImage(ctx, record.PinnedImage); err == nil {
			t.Fatal("test destination unexpectedly has access to the source image")
		}
		req := checkpoint.RestoreRequest{OperationID: ref.CheckpointID, Sequence: 1, Mode: "create", Target: id, Archive: record, PlatformEnv: map[string]string{"BOXLITE_BOX_ID": id}}
		result, err := b.RestoreCheckpoint(ctx, req, uuid.NewString(), checkpoint.Artifacts{Root: t.TempDir()}, store)
		if err != nil {
			t.Fatalf("offline migration %d failed: %v", hop, err)
		}
		if failed && hop == 0 {
			info, err := b.nativeBoxInfo(ctx, id)
			if err != nil || info.ID != result.NativeID || info.State != sdk.StateStopped || info.PID != 0 {
				t.Fatalf("expected inactive import: %+v, %v", info, err)
			}
			pid := filepath.Join(a.homeDir, "boxes", record.SourceNativeID, "shim.pid")
			if err := os.WriteFile(pid, []byte("incomplete"), 0600); err != nil {
				t.Fatal(err)
			}
			if err := a.Close(); err != nil {
				t.Fatal(err)
			}
			a = openMigrationRunner(t, a.homeDir)
			if err := a.DiscardMigrationSource(ctx, ref, record.SourceNativeID); err == nil || !strings.Contains(err.Error(), "shim") {
				t.Fatalf("discard ignored an uncertain shutdown: %v", err)
			}
			if err := os.Remove(pid); err != nil {
				t.Fatal(err)
			}
			for range 2 {
				native, err := artifacts.RetireMigration(ctx, ref, store, true)
				if err != nil || native != record.SourceNativeID {
					t.Fatalf("source identity: %q, %v", native, err)
				}
				if err := a.DiscardMigrationSource(ctx, ref, native); err != nil {
					t.Fatal(err)
				}
			}
			if _, err := a.runtime.GetInfo(ctx, record.SourceNativeID); !sdk.IsNotFound(err) || store.data != nil {
				t.Fatalf("source or archive survived cleanup: %v", err)
			}
			if _, err := os.Stat(filepath.Join(a.homeDir, "boxes", record.SourceNativeID)); !os.IsNotExist(err) {
				t.Fatalf("source directory survived cleanup: %v", err)
			}
		}
		dest, err := b.runtime.Get(ctx, result.NativeID)
		if err != nil {
			t.Fatal(err)
		}
		defer dest.Close()
		if err := dest.Start(ctx); err != nil {
			t.Fatalf("offline restart %d required unavailable image: %v", hop, err)
		}
		current, err := dest.Exec(ctx, "sh", "-c", proof+" | cmp - /original && cat /original")
		if err != nil || current.ExitCode != 0 || current.Stdout != before.Stdout {
			t.Fatalf("offline restart %d lost disk or settings: %+v, %v", hop, current, err)
		}
		if err := dest.Stop(ctx); err != nil {
			t.Fatal(err)
		}
		a = b
	}
}

// Mutate the stopped guest's real overlay in its private test directory.
// Each rejected export must leave the bytes untouched and allow a retry.
func checkDamagedMigrationDisks(t *testing.T, a *Client, id, path string) {
	t.Helper()
	disk, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	const cluster = 1 << 16
	const copied = 1 << 63
	l2 := int(binary.BigEndian.Uint64(disk[cluster:]) ^ copied)
	data := int(binary.BigEndian.Uint64(disk[l2:]) ^ copied)
	free := l2 + 8
	for free < l2+cluster && binary.BigEndian.Uint64(disk[free:]) != 0 {
		free += 8
	}
	if free == l2+cluster {
		t.Fatal("test guest has no free L2 entry")
	}
	padding := cluster + 8*int(binary.BigEndian.Uint32(disk[36:]))
	sb := data + 1024
	for _, tc := range []struct {
		name   string
		offset int
		value  uint64
	}{
		{"metadata alias", cluster, copied | 2*cluster},
		{"duplicate data", free, copied | uint64(data)},
		{"past end", l2, copied | uint64(len(disk))},
		{"reserved bit", l2, copied | uint64(data) | 2},
		{"zero root", l2, 1},
		{"past capacity", padding, copied | uint64(len(disk))},
		{"unreferenced tail", len(disk), 0},
		{"missing refcounts", 3 * cluster, 0},
		{"extra refcounts", 4*cluster - 8, 1},
		{"changed header", 256, 1},
		{"changed reference table", 2*cluster + 8, 1},
		{"bad checksum", sb + 1016, 0},
		{"wrong UUID", sb + 104, 0},
		{"no mount", sb + 52, 0},
		{"no mount time", sb + 44, 0},
		{"wrong capacity", sb + 4, 1},
	} {
		t.Run(tc.name, func(t *testing.T) {
			damaged := bytes.Clone(disk)
			if tc.offset == len(disk) || tc.offset == padding {
				damaged = append(damaged, make([]byte, cluster)...)
			}
			if tc.offset == padding {
				// Point at a new, correctly referenced L2 outside the virtual disk.
				damaged[3*cluster+2*(len(disk)/cluster)+1] = 1
			}
			if tc.offset == l2 && tc.value == 1 {
				// Keep the data cluster reachable despite the zero at guest offset 0.
				copy(damaged[free:free+8], disk[l2:l2+8])
			}
			switch tc.offset {
			case sb + 4, sb + 104:
				damaged[tc.offset] ^= 1
			case sb + 52:
				clear(damaged[sb+52 : sb+54])
			case sb + 44:
				clear(damaged[sb+44 : sb+48])
				damaged[sb+0x275] = 0
			case sb + 1016:
				damaged[sb+1023] ^= 1
			default:
				binary.BigEndian.PutUint64(damaged[tc.offset:], tc.value)
			}
			if tc.offset >= sb && tc.offset < sb+1016 {
				sum := ^crc32.Checksum(damaged[sb:sb+1020], crc32.MakeTable(crc32.Castagnoli))
				binary.LittleEndian.PutUint32(damaged[sb+1020:], sum)
			}
			if bytes.Equal(disk, damaged) {
				t.Fatal("damage did not alter the disk")
			}
			if err := os.WriteFile(path, damaged, 0600); err != nil {
				t.Fatal(err)
			}
			result, err := a.ExportMigration(t.Context(), migrationRef(id), t.TempDir(), nil)
			if err == nil || !strings.Contains(err.Error(), "cannot verify initial image disk") || result.ArchivePath != "" {
				t.Fatalf("expected disk refusal, got %+v, %v", result, err)
			}
			if current, err := os.ReadFile(path); err != nil || !bytes.Equal(current, damaged) {
				t.Fatalf("source disk changed on refusal: %v", err)
			}
		})
	}
	if err := os.WriteFile(path, disk, 0600); err != nil {
		t.Fatal(err)
	}
}

func TestMigrationPinnedIndex(t *testing.T) {
	ctx := t.Context()
	config := fmt.Sprintf(`{"architecture":%q,"os":"linux","rootfs":{"type":"layers","diff_ids":[]},"config":{"Cmd":["sleep","240"]}}`, runtime.GOARCH)
	digest := func(s string) string { return "sha256:" + checkpointDigest([]byte(s)) }
	const imageType = "application/vnd.oci.image.manifest.v1+json"
	const indexType = "application/vnd.oci.image.index.v1+json"
	image := fmt.Sprintf(`{"schemaVersion":2,"mediaType":%q,"config":{"mediaType":"application/vnd.oci.image.config.v1+json","digest":%q,"size":%d},"layers":[]}`,
		imageType, digest(config), len(config))
	index := fmt.Sprintf(`{"schemaVersion":2,"mediaType":%q,"manifests":[{"mediaType":%q,"digest":%q,"size":%d,"platform":{"os":"linux","architecture":%q}}]}`,
		indexType, imageType, digest(image), len(image), runtime.GOARCH)
	objects := map[string]struct{ kind, contents string }{
		"/v2/":                               {"application/json", "{}"},
		"/v2/app/manifests/" + digest(index): {indexType, index},
		"/v2/app/manifests/" + digest(image): {imageType, image},
		"/v2/app/blobs/" + digest(config):    {"application/octet-stream", config},
	}
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		obj, ok := objects[r.URL.Path]
		if !ok {
			http.NotFound(w, r)
			return
		}
		w.Header().Set("Content-Type", obj.kind)
		w.Header().Set("Docker-Content-Digest", digest(obj.contents))
		_, _ = io.WriteString(w, obj.contents)
	}))
	defer server.Close()
	host := strings.TrimPrefix(server.URL, "http://")
	t.Setenv("BOXLITE_TEST_REGISTRY", host)
	pin := host + "/app@" + digest(index)
	fixture := checkpointSourceFixture(t, pin)
	c := migrationRunner(t)
	if err := c.CheckMigrationTarget(ctx, false, pin, nil); err != nil {
		t.Fatal(err)
	}
	tagged := host + "/app:pinned@" + digest(index)
	other := migrationRunner(t)
	if _, err := other.PullImage(ctx, tagged); err != nil {
		t.Fatal(err)
	}
	server.Close()

	for _, tc := range []struct {
		runner *Client
		ref    string
	}{{c, pin}, {other, tagged}} {
		id := uuid.NewString()
		source, err := tc.runner.runtime.Import(ctx, checkpointSourceFixture(t, tc.ref).Path, id)
		if err != nil {
			t.Fatal(err)
		}
		source.Close()
		capture, err := tc.runner.ExportMigration(ctx, migrationRef(id), t.TempDir(), nil)
		if err != nil || capture.PinnedImage != pin || capture.RequiresImage {
			t.Errorf("source dropped the verified defaults for %s: pin=%q requiresImage=%v err=%v", tc.ref, capture.PinnedImage, capture.RequiresImage, err)
		}
	}
	importDisk := func() error {
		name := uuid.NewString()
		bx, err := c.runtime.RunnerMigrate(ctx, fixture.Path, name, name+"/1/"+uuid.NewString(), pin)
		if err == nil {
			bx.Close()
		}
		return err
	}
	if err := importDisk(); err != nil {
		t.Errorf("preflight passed but import rejected the selected platform: %v", err)
	}

	// Keep the cached platform image, but break its link to the pinned index.
	path := filepath.Join(c.homeDir, "images", "manifests", strings.Replace(digest(index), ":", "-", 1)+".json")
	if err := os.WriteFile(path, []byte(strings.Replace(index, digest(image), digest("other"), 1)), 0600); err != nil {
		t.Fatal(err)
	}
	if err := c.CheckMigrationTarget(ctx, false, pin, nil); err == nil {
		t.Error("preflight accepted a build outside the pinned index")
	}
	if err := importDisk(); err == nil {
		t.Error("import accepted a build outside the pinned index")
	}
}

func TestMigrationUnavailableBuild(t *testing.T) {
	ctx := t.Context()
	id, op := uuid.NewString(), uuid.NewString()
	c := migrationRunner(t)
	fixture := checkpointSourceFixture(t, "127.0.0.1:1/app@sha256:"+strings.Repeat("c", 64))
	data, err := os.ReadFile(fixture.Path)
	if err != nil {
		t.Fatal(err)
	}
	ref := checkpoint.Reference{CheckpointID: op, ExportJobID: uuid.NewString(), SourceBoxID: id, ArcPath: "gs://test-bucket/migrations/" + op + "/archive.boxlite"}
	req := checkpoint.RestoreRequest{OperationID: op, Sequence: 1, Mode: "create", Target: id, PlatformEnv: map[string]string{"BOXLITE_BOX_ID": id},
		Archive: checkpoint.Artifact{Reference: ref, PinnedImage: fixture.PinnedImage, SHA256: fixture.SHA256, SizeBytes: int64(len(data)), SourceNativeID: "disk"}}
	if _, err := c.RestoreCheckpoint(ctx, req, uuid.NewString(), checkpoint.Artifacts{Root: t.TempDir()}, &nativeArchiveStore{data: data}); err == nil {
		t.Fatal("accepted a disk without readable restart settings")
	}
	if _, err := c.runtime.GetInfo(ctx, req.CandidateName()); !sdk.IsNotFound(err) {
		t.Fatalf("published a disk with missing restart settings: %v", err)
	}
}

func TestMigrationRequiresOriginalDisk(t *testing.T) {
	ctx := t.Context()
	source := migrationRunner(t)
	id := uuid.NewString()
	assertBlocked := func() {
		t.Helper()
		result, err := source.ExportMigration(ctx, migrationRef(id), t.TempDir(), nil)
		if err == nil || result.ArchivePath != "" || result.SourceNativeID != "" {
			t.Fatalf("missing source produced a capture: %+v, %v", result, err)
		}
	}
	assertBlocked()
	fixture := checkpointSourceFixture(t, cachedMigrationImage(t, source))
	bx, err := source.runtime.Import(ctx, fixture.Path, id)
	if err != nil {
		t.Fatal(err)
	}
	native := bx.ID()
	bx.Close()
	disk := filepath.Join(source.homeDir, "boxes", native, "disks", "disk.qcow2")
	if err := os.Rename(disk, disk+".offline"); err != nil {
		t.Fatal(err)
	}
	assertBlocked()
	if _, err := os.Stat(disk); !os.IsNotExist(err) {
		t.Fatalf("expected the original disk to remain absent: %v", err)
	}
	if err := os.Rename(disk+".offline", disk); err != nil {
		t.Fatal(err)
	}
	result, err := source.ExportMigration(ctx, migrationRef(id), t.TempDir(), nil)
	if err != nil || result.SourceNativeID != native || result.ArchivePath == "" {
		t.Fatalf("could not retry with the original disk: %+v, %v", result, err)
	}
}

func TestMigrationNativeDiskExport(t *testing.T) {
	ctx := t.Context()
	a := migrationRunner(t)
	id := uuid.NewString()
	secret := dto.SecretDTO{Name: "key", Value: uuid.NewString(), Hosts: []string{"example.test"},
		Headers: map[string]string{"Authorization": "Bearer {value}"}, Placeholder: "guest-placeholder"}
	host := t.TempDir()
	source := checkpointSourceFixture(t, "example.invalid/app:1", map[string]any{
		"host_path": host, "guest_path": "/mnt/data", "read_only": true,
	})
	path, err := prepareImportArchive(source.Path, func(raw []byte) ([]byte, error) {
		var manifest map[string]any
		if err := json.Unmarshal(raw, &manifest); err != nil {
			return nil, err
		}
		manifest["box_options"].(map[string]any)["secrets"] = []dto.SecretDTO{secret}
		return json.Marshal(manifest)
	})
	if err != nil {
		t.Fatal(err)
	}
	bx, err := a.runtime.Import(ctx, path, id)
	if err != nil {
		t.Fatal(err)
	}
	defer bx.Close()
	exported, err := bx.RunnerExport(ctx, t.TempDir(), migrationRef(bx.ID()).MigrationKey())
	if err != nil {
		t.Fatal(err)
	}
	manifest := migrationManifest(t, exported)
	if bytes.Contains(manifest, []byte(secret.Value)) || bytes.Contains(manifest, []byte(host)) {
		t.Fatal("native migration export copied secret material or a host path")
	}
}

func TestMigrationProtectsNativeSecret(t *testing.T) {
	ctx := t.Context()
	a := migrationRunner(t)
	id := uuid.NewString()
	secret := dto.SecretDTO{Name: "key", Value: uuid.NewString(), Hosts: []string{"example.test"},
		Headers: map[string]string{"Authorization": "Bearer {value}"}, Placeholder: "guest-placeholder"}
	source := checkpointSourceFixture(t, cachedMigrationImage(t, a))
	path, err := prepareImportArchive(source.Path, func(raw []byte) ([]byte, error) {
		var manifest map[string]any
		if err := json.Unmarshal(raw, &manifest); err != nil {
			return nil, err
		}
		manifest["box_options"].(map[string]any)["secrets"] = []dto.SecretDTO{secret}
		return json.Marshal(manifest)
	})
	if err != nil {
		t.Fatal(err)
	}
	bx, err := a.runtime.Import(ctx, path, id)
	if err != nil {
		t.Fatal(err)
	}
	defer bx.Close()
	bindings := &checkpoint.MigrationBindings{SecretNames: []string{secret.Name}}
	ref := checkpoint.Reference{CheckpointID: uuid.NewString(), ExportJobID: uuid.NewString(), SourceBoxID: id, ArcPath: "gs://fixture/migrations/" + uuid.NewString() + "/archive.boxlite"}
	artifacts := checkpoint.Artifacts{Root: filepath.Join(a.homeDir, "work", "checkpoints")}
	archive, err := artifacts.Export(ctx, ref, func(ctx context.Context, dir string) (checkpoint.CaptureResult, error) {
		capture, err := a.ExportMigration(ctx, ref, dir, bindings)
		if err == nil && bytes.Contains(migrationManifest(t, capture.ArchivePath), []byte(secret.Value)) {
			t.Fatal("native secret reached the migration archive")
		}
		return capture, err
	})
	if err != nil {
		t.Fatal(err)
	}
	store := &migrationArchiveStore{}
	if _, err := artifacts.Upload(ctx, archive, store); err != nil {
		t.Fatal(err)
	}
	b := migrationRunner(t)
	req := checkpoint.RestoreRequest{OperationID: ref.CheckpointID, Sequence: 1, Mode: "create", Target: id, Archive: archive, Bindings: bindings, PlatformEnv: map[string]string{"BOXLITE_BOX_ID": id}}
	work := checkpoint.Artifacts{Root: filepath.Join(b.homeDir, "work", "checkpoints")}
	if _, err := b.RestoreCheckpoint(ctx, req, uuid.NewString(), work, store); err == nil {
		t.Fatal("accepted a migration without the required secret")
	}
	issued := secret
	issued.Value = uuid.NewString()
	req.Secrets = []dto.SecretDTO{issued}
	first, err := b.RestoreCheckpoint(ctx, req, uuid.NewString(), work, store)
	if err != nil {
		t.Fatal(err)
	}
	retry, err := b.RestoreCheckpoint(ctx, req, uuid.NewString(), work, store)
	if err != nil || retry != first {
		t.Fatalf("could not replay accepted secret import: %v", err)
	}
	journal, err := os.ReadFile(filepath.Join(b.checkpointOperations().Root, checkpointDigest([]byte(id))+".json"))
	if err != nil || bytes.Contains(journal, []byte(issued.Value)) || bytes.Contains(journal, []byte(secret.Value)) {
		t.Fatal("restore journal missing or contains secret material")
	}
	dest, err := b.runtime.Get(ctx, first.NativeID)
	if err != nil {
		t.Fatal(err)
	}
	defer dest.Close()
	ordinary, err := dest.Export(ctx, t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	manifest := migrationManifest(t, ordinary)
	if !bytes.Contains(manifest, []byte(issued.Value)) || bytes.Contains(manifest, []byte(secret.Value)) {
		t.Fatal("target did not use its authorized secret")
	}
}

func migrationManifest(t *testing.T, path string) []byte {
	t.Helper()
	f, err := os.Open(path)
	if err != nil {
		t.Fatal(err)
	}
	defer f.Close()
	input, closeReader, err := checkpointArchiveReader(f)
	if err != nil {
		t.Fatal(err)
	}
	defer closeReader()
	_, data, err := readCheckpointManifest(input)
	if err != nil {
		t.Fatal(err)
	}
	return data
}

func TestNativeMigrationBindingChecks(t *testing.T) {
	ctx := t.Context()
	a := migrationRunner(t)
	backend := volumeBackendGCS
	id := uuid.NewString()
	base, err := filepath.EvalSymlinks(t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	useVolumeMountBasePath(t, base)
	path := os.Getenv("PATH")
	installFakeMountpoint(t, 0)
	t.Setenv("PATH", os.Getenv("PATH")+string(os.PathListSeparator)+path)
	installFakeFindmnt(t, "10.0.0.7:/vol1")
	a.volumeBackend = backend
	a.volumeMutexes = make(map[string]*sync.Mutex)
	a.testProbeRunner = func(context.Context, string) (bool, error) { return true, nil }
	sub, writable := "team", "reports/jan"
	volumes := []dto.VolumeDTO{
		{VolumeId: uuid.NewString(), MountPath: "/models", ReadOnly: true, Subpath: &sub},
		{VolumeId: uuid.NewString(), MountPath: "/shared", Filestore: &dto.FilestoreRef{Instance: "ml", Server: "10.0.0.7", Export: "/vol1"}},
		{VolumeId: uuid.NewString(), MountPath: "/reports", Subpath: &writable},
	}
	root := filepath.Join(base, volumeMountPrefix+volumes[0].VolumeId)
	nfs := filepath.Join(base, filestoreMountPrefix+"ml")
	legacyRoot := filepath.Join(base, volumeMountPrefix+volumes[2].VolumeId)
	for _, dir := range []string{filepath.Join(root, sub), filepath.Join(nfs, volumes[1].VolumeId), filepath.Join(legacyRoot, writable)} {
		if err := os.MkdirAll(dir, 0755); err != nil {
			t.Fatal(err)
		}
	}
	mounts, err := a.getVolumeMounts(ctx, id, volumes)
	if err != nil {
		t.Fatal(err)
	}
	bx, err := a.runtime.Create(ctx, "example.invalid/app:1", sdk.WithName(id), sdk.WithAutoRemove(false),
		sdk.WithCmd("sleep", "240"), bindMountOption(mounts[0]), bindMountOption(mounts[1]),
		sdk.WithBindMount(filepath.Join(legacyRoot, writable), "/reports"))
	if err != nil {
		t.Fatal(err)
	}
	defer bx.Close()
	bindings := &checkpoint.MigrationBindings{Volumes: volumes, VolumeBackend: backend}
	fields, err := bx.RunnerMigrationSource(ctx)
	if err != nil {
		t.Fatal(err)
	}
	assertMigrationBindingChecks(t, a, fields, bindings)
}

func assertMigrationBindingChecks(t *testing.T, a *Client, fields map[string]json.RawMessage, bindings *checkpoint.MigrationBindings) {
	t.Helper()
	volumes := bindings.Volumes
	if _, err := a.checkMigrationBindings(fields, bindings, sourceDisk); err != nil {
		t.Fatal(err)
	}
	if _, err := a.checkMigrationBindings(fields, bindings, targetDisk); !errors.Is(err, checkpoint.ErrMigrationMounts) {
		t.Fatal("target accepted a legacy joined host path")
	}
	for _, change := range []string{"volume", "read only", "guest", "subpath", "instance", "foreign backend", "extra", "missing", "secret", "escape", "other directory", "writable parent", "legacy as readonly", "legacy traversal"} {
		altered := *bindings
		altered.Volumes = append([]dto.VolumeDTO(nil), volumes...)
		v := &altered.Volumes[0]
		switch change {
		case "volume":
			v.VolumeId = uuid.NewString()
		case "read only":
			v.ReadOnly = false
		case "guest":
			v.MountPath = "/other"
		case "subpath":
			v.Subpath = nil
		case "instance":
			altered.Volumes[1].Filestore = &dto.FilestoreRef{Instance: "other", Server: "10.0.0.7", Export: "/vol1"}
		case "foreign backend":
			altered.VolumeBackend = "other"
		case "extra":
			altered.Volumes = append(altered.Volumes, *v)
		case "missing":
			altered.Volumes = altered.Volumes[1:]
		case "secret":
			altered.SecretNames = []string{"unexpected"}
		case "escape":
			v.VolumeId = "../escape"
		case "other directory":
			other := "reports/feb"
			altered.Volumes[2].Subpath = &other
		case "writable parent":
			altered.Volumes[2].Subpath = nil
		case "legacy as readonly":
			altered.Volumes[2].ReadOnly = true
		case "legacy traversal":
			// filepath.Join would turn this back into the authorized path.
			path := "reports/private/../jan"
			altered.Volumes[2].Subpath = &path
		}
		if _, err := a.checkMigrationBindings(fields, &altered, sourceDisk); !errors.Is(err, checkpoint.ErrMigrationMounts) {
			t.Errorf("accepted wrong binding %s: %v", change, err)
		}
	}
}

func TestMigrationStartWithUpdatedVolumes(t *testing.T) {
	if os.Getenv("BOXLITE_TEST_MIGRATION_VM") != "1" {
		t.Skip("requires a virtualization-capable host")
	}
	ctx := t.Context()
	id := uuid.NewString()
	a := migrationRunner(t)
	liveMounts := runtime.GOOS == "linux" && runtime.GOARCH == "amd64"
	options := []sdk.BoxOption{sdk.WithName(id), sdk.WithAutoRemove(false), sdk.WithCmd("sleep", "240")}
	if liveMounts {
		advanced, err := sdk.NewAdvancedBoxOptions()
		if err != nil {
			t.Fatal(err)
		}
		defer advanced.Close()
		if err := advanced.SetVmm(sdk.VmmNative); err != nil {
			t.Fatal(err)
		}
		options = append(options, sdk.WithAdvancedOptions(advanced))
	}
	bx, err := a.runtime.Create(ctx, migrationGuestImage(), options...)
	if err != nil {
		t.Fatal(err)
	}
	defer bx.Close()
	if err := bx.Start(ctx); err != nil {
		t.Fatal(err)
	}
	if err := bx.Stop(ctx); err != nil {
		t.Fatal(err)
	}
	ref := checkpoint.Reference{CheckpointID: uuid.NewString(), ExportJobID: uuid.NewString(), SourceBoxID: id, ArcPath: "gs://fixture/migrations/" + uuid.NewString() + "/archive.boxlite"}
	artifacts := checkpoint.Artifacts{Root: t.TempDir()}
	record, err := artifacts.Export(ctx, ref, func(ctx context.Context, dir string) (checkpoint.CaptureResult, error) {
		return a.ExportMigration(ctx, ref, dir, nil)
	})
	if err != nil {
		t.Fatal(err)
	}
	store := &migrationArchiveStore{}
	if _, err := artifacts.Upload(ctx, record, store); err != nil {
		t.Fatal(err)
	}

	for _, change := range []string{"first volume", "last volume removed", "replacement"} {
		t.Run(change, func(t *testing.T) {
			b := migrationRunner(t)
			base, err := filepath.EvalSymlinks(t.TempDir())
			if err != nil {
				t.Fatal(err)
			}
			useVolumeMountBasePath(t, base)
			path := os.Getenv("PATH")
			installFakeMountpoint(t, 0)
			t.Setenv("PATH", os.Getenv("PATH")+string(os.PathListSeparator)+path)
			b.volumeBackend = volumeBackendGCS
			b.volumeCleanup.dryRun = true
			b.volumeMutexes = make(map[string]*sync.Mutex)
			b.testProbeRunner = func(context.Context, string) (bool, error) { return true, nil }
			bind := func() *checkpoint.MigrationBindings {
				vol := dto.VolumeDTO{VolumeId: uuid.NewString(), MountPath: "/data", ReadOnly: true}
				if err := os.MkdirAll(filepath.Join(base, volumeMountPrefix+vol.VolumeId), 0755); err != nil {
					t.Fatal(err)
				}
				return &checkpoint.MigrationBindings{Volumes: []dto.VolumeDTO{vol}, VolumeBackend: b.volumeBackend}
			}
			previous, current := bind(), bind()
			if change == "first volume" {
				previous = nil
			}
			if change == "last volume removed" {
				current = nil
			}
			req := checkpoint.RestoreRequest{OperationID: ref.CheckpointID, Sequence: 1, Mode: "create", Target: id, Archive: record, Bindings: previous, PlatformEnv: map[string]string{"BOXLITE_BOX_ID": id}}
			work := checkpoint.Artifacts{Root: t.TempDir()}
			// The journal always holds the import request. On hosts without live
			// directory changes, construct the effective native disk at restore.
			native := current
			if liveMounts {
				native = previous
			}
			restorer := checkpoint.Restorer{Operations: b.checkpointOperations(), Artifacts: work, Store: store,
				Backend: nativeCheckpointRecovery{client: b, target: id, migration: true, bindings: native, restartPin: record.PinnedImage, restoreKey: req.RestoreKey()}}
			if _, err := restorer.Restore(ctx, req, uuid.NewString()); err != nil {
				t.Fatal(err)
			}
			if liveMounts {
				if previous != nil {
					if err := b.UnmountVolume(ctx, id, "/data"); err != nil {
						t.Fatal(err)
					}
				}
				if current != nil {
					if _, err := b.MountVolume(ctx, id, current.Volumes[0]); err != nil {
						t.Fatal(err)
					}
				}
			}
			start := func(bindings *checkpoint.MigrationBindings) error {
				var opts dto.StartBoxOptions
				if bindings != nil {
					raw, err := json.Marshal(bindings.Volumes)
					if err != nil {
						t.Fatal(err)
					}
					opts.Metadata = map[string]string{"volumes": string(raw)}
				}
				_, err := b.Start(ctx, id, opts)
				return err
			}
			if previous == nil {
				b.volumeBackend = volumeBackendS3
				if err := start(current); !errors.Is(err, checkpoint.ErrMigrationMounts) {
					t.Fatalf("accepted a changed backend for a newly attached volume: %v", err)
				}
				b.volumeBackend = volumeBackendGCS
			}
			if err := start(previous); !errors.Is(err, checkpoint.ErrMigrationMounts) {
				t.Fatalf("stale start declaration: %v", err)
			}
			if err := start(current); err != nil {
				t.Fatalf("start after authorized change: %v", err)
			}
			if err := b.Stop(ctx, id, false); err != nil {
				t.Fatal(err)
			}
			if _, err := b.RestoreCheckpoint(ctx, req, uuid.NewString(), work, store); !errors.Is(err, checkpoint.ErrMigrationMounts) {
				t.Fatalf("replay with stale bindings: %v", err)
			}
			capture, err := b.ExportMigration(ctx, migrationRef(id), t.TempDir(), current)
			if err != nil {
				t.Fatal(err)
			}
			if bytes.Contains(migrationManifest(t, capture.ArchivePath), []byte(base)) {
				t.Fatal("second export leaked a mount root")
			}
		})
	}
}

func TestDrainVolumeRoundTrip(t *testing.T) {
	if os.Getenv("BOXLITE_TEST_MIGRATION_VM") != "1" {
		t.Skip("requires a virtualization-capable host")
	}
	for _, backend := range []string{volumeBackendGCS, volumeBackendS3} {
		t.Run(backend, func(t *testing.T) { drainVolumeRoundTrip(t, backend) })
	}
}

func drainVolumeRoundTrip(t *testing.T, backend string) {
	ctx, cancel := context.WithTimeout(t.Context(), 3*time.Minute)
	defer cancel()
	a, b := migrationRunner(t), migrationRunner(t)
	id := uuid.NewString()
	base, err := filepath.EvalSymlinks(t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	useVolumeMountBasePath(t, base)
	path := os.Getenv("PATH")
	installFakeMountpoint(t, 0)
	t.Setenv("PATH", os.Getenv("PATH")+string(os.PathListSeparator)+path)
	installFakeFindmnt(t, "10.0.0.7:/vol1")
	for _, c := range []*Client{a, b} {
		c.volumeBackend = backend
		c.volumeMutexes = make(map[string]*sync.Mutex)
		c.testProbeRunner = func(context.Context, string) (bool, error) { return true, nil }
	}
	sub, writable := "team", "reports/jan"
	volumes := []dto.VolumeDTO{
		{VolumeId: uuid.NewString(), MountPath: "/models", ReadOnly: true, Subpath: &sub},
		{VolumeId: uuid.NewString(), MountPath: "/shared", Filestore: &dto.FilestoreRef{Instance: "ml", Server: "10.0.0.7", Export: "/vol1"}},
		{VolumeId: uuid.NewString(), MountPath: "/reports", Subpath: &writable},
	}
	root := filepath.Join(base, volumeMountPrefix+volumes[0].VolumeId)
	nfs := filepath.Join(base, filestoreMountPrefix+"ml")
	legacyRoot := filepath.Join(base, volumeMountPrefix+volumes[2].VolumeId)
	for _, dir := range []string{filepath.Join(root, sub), filepath.Join(nfs, volumes[1].VolumeId), filepath.Join(legacyRoot, writable)} {
		if err := os.MkdirAll(dir, 0755); err != nil {
			t.Fatal(err)
		}
	}
	for _, file := range []string{filepath.Join(root, sub, "input"), filepath.Join(root, "outside"), filepath.Join(legacyRoot, "outside")} {
		if err := os.WriteFile(file, []byte("read-only"), 0644); err != nil {
			t.Fatal(err)
		}
	}
	mounts, err := a.getVolumeMounts(ctx, id, volumes)
	if err != nil {
		t.Fatal(err)
	}
	bx, err := a.runtime.Create(ctx, migrationGuestImage(), sdk.WithName(id), sdk.WithAutoRemove(false),
		sdk.WithCmd("sleep", "240"), bindMountOption(mounts[0]), bindMountOption(mounts[1]),
		sdk.WithBindMount(filepath.Join(legacyRoot, writable), "/reports"))
	if err != nil {
		t.Fatal(err)
	}
	defer bx.Close()
	if err := bx.Start(ctx); err != nil {
		t.Fatal(err)
	}
	if out, err := bx.Exec(ctx, "sh", "-c", "printf disk >/sentinel && printf source >/shared/output && printf old >/reports/file"); err != nil || out.ExitCode != 0 {
		t.Fatalf("source write failed: %+v %v", out, err)
	}
	if err := bx.Stop(ctx); err != nil {
		t.Fatal(err)
	}
	ref := checkpoint.Reference{CheckpointID: uuid.NewString(), ExportJobID: uuid.NewString(), SourceBoxID: id, ArcPath: "gs://fixture/migrations/" + uuid.NewString() + "/archive.boxlite"}
	artifacts := checkpoint.Artifacts{Root: filepath.Join(a.homeDir, "work", "checkpoints")}
	bindings := &checkpoint.MigrationBindings{Volumes: volumes, VolumeBackend: backend}
	fields, err := bx.RunnerMigrationSource(ctx)
	if err != nil {
		t.Fatal(err)
	}
	assertMigrationBindingChecks(t, a, fields, bindings)
	record, err := artifacts.Export(ctx, ref, func(ctx context.Context, dir string) (checkpoint.CaptureResult, error) {
		capture, err := a.ExportMigration(ctx, ref, dir, bindings)
		if err == nil && bytes.Contains(migrationManifest(t, capture.ArchivePath), []byte(base)) {
			t.Error("source mount root leaked into the archive")
		}
		return capture, err
	})
	if err != nil {
		t.Fatalf("refused managed source mounts: %v", err)
	}
	store := &migrationArchiveStore{}
	if _, err := artifacts.Upload(ctx, record, store); err != nil {
		t.Fatal(err)
	}
	other, err := filepath.EvalSymlinks(t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	for _, dir := range []string{root, nfs, legacyRoot} {
		if err := os.Rename(dir, filepath.Join(other, filepath.Base(dir))); err != nil {
			t.Fatal(err)
		}
	}
	useVolumeMountBasePath(t, other)
	req := checkpoint.RestoreRequest{OperationID: ref.CheckpointID, Sequence: 1, Mode: "create", Target: id, Archive: record, Bindings: bindings, PlatformEnv: map[string]string{"BOXLITE_BOX_ID": id}}
	work := checkpoint.Artifacts{Root: filepath.Join(b.homeDir, "work", "checkpoints")}
	if _, err := b.RestoreCheckpoint(ctx, req, uuid.NewString(), work, store); err != nil {
		t.Fatal(err)
	}
	again, err := b.RestoreCheckpoint(ctx, req, uuid.NewString(), work, store)
	if err != nil || again.NativeID == "" {
		t.Fatalf("could not verify existing candidate: %v", err)
	}
	b.RecoverVolumeMounts(ctx)
	if record, err := b.readBoxVolumeMountRecord(id); err != nil || len(record.Entries) != len(volumes) {
		t.Fatalf("startup lost the published Box's volume references: %v %v", record, err)
	}
	start := func(vols []dto.VolumeDTO) error {
		raw, err := json.Marshal(vols)
		if err != nil {
			t.Fatal(err)
		}
		_, err = b.Start(ctx, id, dto.StartBoxOptions{Metadata: map[string]string{"volumes": string(raw)}})
		return err
	}
	wrong := append([]dto.VolumeDTO(nil), volumes...)
	wrong[0].ReadOnly = false
	if start(nil) == nil || start(wrong) == nil {
		t.Fatal("start allowed missing or changed volume metadata")
	}
	b.testProbeRunner = func(context.Context, string) (bool, error) { return false, fmt.Errorf("object store unavailable") }
	if _, err := b.RestoreCheckpoint(ctx, req, uuid.NewString(), work, store); err == nil {
		t.Fatal("replayed success with a missing volume")
	}
	if start(volumes) == nil {
		t.Fatal("start ignored a failed volume probe")
	}
	b.testProbeRunner = func(context.Context, string) (bool, error) { return true, nil }
	if err := start(volumes); err != nil {
		t.Fatal(err)
	}
	dest, err := b.getOrFetchBox(ctx, id)
	if err != nil {
		t.Fatal(err)
	}
	defer dest.Close()
	out, err := dest.Exec(ctx, "sh", "-c", "cat /sentinel /models/input /shared/output /reports/file && test ! -e /models/outside && test ! -e /reports/outside && ! touch /models/forbidden && printf dest >>/shared/output && printf new >>/reports/file")
	if err != nil || out.ExitCode != 0 || out.Stdout != "diskread-onlysourceold" {
		t.Fatalf("destination mounts: %+v %v", out, err)
	}
	if err := dest.Stop(ctx); err != nil {
		t.Fatal(err)
	}
	neighbor := uuid.NewString()
	shared, err := b.getVolumeMounts(ctx, neighbor, volumes)
	if err != nil {
		t.Fatal(err)
	}
	if err := b.recordBoxVolumeMounts(ctx, neighbor, shared); err != nil {
		t.Fatal(err)
	}
	if err := b.CancelMigration(ctx, req); err != nil {
		t.Fatal(err)
	}
	if err := b.CancelMigration(ctx, req); err != nil {
		t.Fatal(err)
	}
	for owner, count := range map[string]int{id: 0, neighbor: len(volumes)} {
		record, err := b.readBoxVolumeMountRecord(owner)
		if err != nil || len(record.Entries) != count {
			t.Fatalf("volume references for %s: %v %v", owner, record, err)
		}
	}
	data, err := os.ReadFile(filepath.Join(other, filepath.Base(nfs), volumes[1].VolumeId, "output"))
	if err != nil || string(data) != "sourcedest" {
		t.Fatalf("shared write lost: %s %v", data, err)
	}
	data, err = os.ReadFile(filepath.Join(other, filepath.Base(legacyRoot), writable, "file"))
	if err != nil || string(data) != "oldnew" {
		t.Fatalf("lost subpath data: %s %v", data, err)
	}
}

func drainGuestFileRoundTrip(t *testing.T, layout string) {
	t.Helper()
	ctx, cancel := context.WithTimeout(t.Context(), 3*time.Minute)
	defer cancel()
	a, b := migrationRunner(t), migrationRunner(t)
	id := uuid.NewString()
	root, err := filepath.EvalSymlinks(t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	a.testAgentRoot, b.testAgentRoot = root, root
	opts := []sdk.BoxOption{sdk.WithName(id), sdk.WithAutoRemove(false), sdk.WithCmd("sleep", "240")}
	switch layout {
	case "direct":
		installMigrationCodex(t, root)
		installOpenCodeFixture(t, root)
		source, err := a.planAgentMounts(nil)
		if err != nil {
			t.Fatal(err)
		}
		opts = append(opts, source.bind())
	case "bundle":
		bundle := filepath.Join(root, agentTarget, ".bundles", strings.Repeat("a", 64))
		writeAgentFixture(t, bundle, "codex/bin/codex", "opencode/opencode")
		opts = append(opts, sdk.WithBindMountReadOnly(bundle, agentTarget))
	case "separate releases":
		codex := filepath.Join(root, codexTarget, "0.177.4/linux-amd64-"+strings.Repeat("c", 64))
		openCode := filepath.Join(root, openCodeTarget, "2.2.2/linux-amd64")
		writeAgentFixture(t, codex, "bin/codex")
		writeAgentFixture(t, openCode, "opencode")
		opts = append(opts, sdk.WithBindMountReadOnly(codex, codexTarget), sdk.WithBindMountReadOnly(openCode, openCodeTarget))
	}
	bx, err := a.runtime.Create(ctx, migrationGuestImage(), opts...)
	if err != nil {
		t.Fatal(err)
	}
	defer bx.Close()
	if err := bx.Start(ctx); err != nil {
		t.Fatal(err)
	}
	value := uuid.NewString()
	check, err := a.MigrationSource(ctx, id, nil)
	verified, mounts := check.PinnedImage, check.AgentMounts
	if err != nil || !strings.Contains(verified, "@sha256:") {
		t.Fatalf("running source was not pinnable: %q %v", verified, err)
	}
	if mounts != "required" {
		t.Errorf("missing agent requirement: %q %v", mounts, err)
	}
	if result, err := a.ExportMigration(ctx, migrationRef(id), t.TempDir(), nil); err == nil || result.ArchivePath != "" {
		t.Fatalf("exported a running source: %+v, %v", result, err)
	}
	if info, err := bx.Info(ctx); err != nil || info.State != sdk.StateRunning {
		t.Fatalf("export disturbed the running guest: %+v, %v", info, err)
	}
	wrote, err := bx.Exec(ctx, "sh", "-c", `umask 077 && mkdir -p /root/.codex && printf %s "$1" > /drain-proof && cp /drain-proof /root/.codex/auth.json`, "sh", value)
	if err != nil || wrote.ExitCode != 0 {
		t.Fatalf("write: %+v %v", wrote, err)
	}
	if err := bx.Stop(ctx); err != nil {
		t.Fatal(err)
	}
	ref := checkpoint.Reference{CheckpointID: uuid.NewString(), ExportJobID: uuid.NewString(), SourceBoxID: id, ArcPath: "gs://local-fixture/migrations/" + uuid.NewString() + "/archive.boxlite"}
	artifacts := checkpoint.Artifacts{Root: filepath.Join(a.homeDir, "work", "checkpoints")}
	rec, err := artifacts.Export(ctx, ref, func(ctx context.Context, dir string) (checkpoint.CaptureResult, error) {
		return a.ExportMigration(ctx, ref, dir, nil)
	})
	if err != nil {
		t.Fatal(err)
	}
	raw, err := json.Marshal(rec)
	if err != nil || !bytes.Contains(raw, []byte(`"requiresAgents":true`)) {
		t.Fatal("export lost the agent requirement")
	}
	if verified != rec.PinnedImage {
		t.Fatalf("preflight and export disagree: %q, %q", verified, rec.PinnedImage)
	}
	// Plain archive imports retain the mutable tag but lack the resolved build.
	plain, err := a.ExportBox(ctx, id, t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	legacy := migrationRunner(t)
	legacy.testAgentRoot = root
	imported, err := legacy.runtime.Import(ctx, plain, id)
	if err != nil {
		t.Fatal(err)
	}
	defer imported.Close()
	if _, err := legacy.ExportMigration(ctx, migrationRef(id), t.TempDir(), nil); !errors.Is(err, checkpoint.ErrImageDigest) {
		t.Fatalf("tag-only disk without local restart configuration: %v", err)
	}
	if err := imported.Start(ctx); err != nil {
		t.Fatal(err)
	}
	source, err := legacy.MigrationSource(ctx, id, nil)
	if err != nil || source.PinnedImage != verified || source.RequiresImage {
		t.Errorf("cached restart pin = %+v, want %q: %v", source, verified, err)
	}
	for _, stale := range []checkpoint.DrainStop{
		{Source: check}, // Same public ID and contents, different native disk.
		{Source: source, ExpiresAt: time.Now().Add(-time.Minute).UnixMilli()},
	} {
		if err := legacy.StopForMigration(ctx, id, stale); !errors.Is(err, checkpoint.ErrDrainChanged) {
			t.Fatalf("accepted stale stop: %v", err)
		}
	}
	if result, err := imported.Exec(ctx, "cat", "/drain-proof"); err != nil || result.ExitCode != 0 || result.Stdout != value {
		t.Fatalf("preflight interrupted the live source: %+v %v", result, err)
	}
	if err := legacy.StopForMigration(ctx, id, checkpoint.DrainStop{Source: source}); err != nil {
		t.Fatal(err)
	}
	artifacts = checkpoint.Artifacts{Root: filepath.Join(legacy.homeDir, "work", "checkpoints")}
	rec, err = artifacts.Export(ctx, ref, func(ctx context.Context, dir string) (checkpoint.CaptureResult, error) {
		return legacy.ExportMigration(ctx, ref, dir, nil)
	})
	if err != nil || rec.SourceNativeID != imported.ID() || rec.PinnedImage != verified {
		t.Fatalf("stopped source lost its cached restart image: %+v %v", rec, err)
	}
	// Simulate B's filesystem at the same installation path, with different inodes.
	if err := os.RemoveAll(filepath.Join(root, agentTarget)); err != nil {
		t.Fatal(err)
	}
	installMigrationCodex(t, root)
	release := filepath.Join(root, openCodeTarget)
	if err := os.MkdirAll(release, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(release, "opencode"), []byte("runner-b"), 0o555); err != nil {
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
	agent, err := dest.Exec(ctx, "sh", "-c", `cd /opt/boxlite/agents/opencode && cat opencode && ! touch unexpected`)
	if err != nil || agent.ExitCode != 0 || agent.Stdout != "runner-b" {
		t.Fatalf("expected B's read-only Agent directory: %+v %v", agent, err)
	}
	read, err := dest.Exec(ctx, "sh", "-c", `cmp /root/.codex/auth.json /drain-proof && cat /drain-proof`)
	if err != nil || read.ExitCode != 0 || read.Stdout != value {
		t.Fatalf("target read: %+v %v", read, err)
	}
	if err := dest.Stop(ctx); err != nil {
		t.Fatal(err)
	}
	if again, err := b.ExportMigration(ctx, migrationRef(id), t.TempDir(), nil); err != nil || again.PinnedImage != rec.PinnedImage {
		t.Fatalf("second migration lost the image pin: %+v %v", again, err)
	}
}
