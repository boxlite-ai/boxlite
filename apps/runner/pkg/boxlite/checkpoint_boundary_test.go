// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package boxlite

import (
	"archive/tar"
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"sync/atomic"
	"testing"

	sdk "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/pkg/api/dto"
	"github.com/boxlite-ai/runner/pkg/checkpoint"
	"github.com/google/uuid"
)

func checkpointRESTClient(t *testing.T, handler http.HandlerFunc) *Client {
	if volumeMountBasePathOverride == "" {
		useVolumeMountBasePath(t, t.TempDir())
	}
	t.Helper()
	server := httptest.NewServer(handler)
	t.Cleanup(server.Close)
	runtime, err := sdk.NewRest(sdk.BoxliteRestOptions{URL: server.URL})
	if err != nil {
		t.Fatal(err)
	}
	client := &Client{runtime: runtime, homeDir: t.TempDir(), logger: slog.New(slog.NewTextHandler(io.Discard, nil)), boxes: make(map[string]*sdk.Box)}
	// REST fixtures implement the public lifecycle but cannot hold a local disk.
	client.testCheckStart = func() error { return nil }
	t.Cleanup(func() { _ = client.Close() })
	return client
}

func TestCheckpointClientLifecycleRefusesCorruptJournalAndCancelledAdmission(t *testing.T) {
	for _, scenario := range []string{"cancelled", "corrupt-journal"} {
		t.Run(scenario, func(t *testing.T) {
			client := checkpointRESTClient(t, func(w http.ResponseWriter, r *http.Request) {
				t.Errorf("rejected lifecycle operation reached native REST: %s %s", r.Method, r.URL)
				w.WriteHeader(http.StatusInternalServerError)
			})
			ctx, cancel := context.WithCancel(t.Context())
			defer cancel()
			if scenario == "cancelled" {
				cancel()
			} else {
				if err := client.RetireCheckpointTarget(ctx, "target"); err != nil {
					t.Fatal(err)
				}
				paths, err := filepath.Glob(filepath.Join(client.checkpointOperations().Root, "*.json"))
				if err != nil || len(paths) != 1 {
					t.Fatalf("retirement did not persist its journal: %v %v", paths, err)
				}
				if err := os.WriteFile(paths[0], []byte("corrupt journal"), 0600); err != nil {
					t.Fatal(err)
				}
			}
			enabled := true
			calls := map[string]func() error{
				"create": func() error {
					_, _, err := client.Create(ctx, dto.CreateBoxDTO{Id: "target", OutboundEnabled: &enabled})
					return err
				},
				"start":   func() error { _, err := client.Start(ctx, "target", dto.StartBoxOptions{}); return err },
				"stop":    func() error { return client.Stop(ctx, "target", false) },
				"destroy": func() error { return client.Destroy(ctx, "target") },
				"export":  func() error { _, err := client.ExportBox(ctx, "target", t.TempDir()); return err },
				"capture": func() error { _, err := client.ExportCheckpoint(ctx, "target", t.TempDir(), ""); return err },
				"import":  func() error { return client.ImportBox(ctx, "target", "missing.boxlite") },
			}
			if scenario == "cancelled" {
				calls["retire"] = func() error { return client.RetireCheckpointTarget(ctx, "target") }
			}
			for name, call := range calls {
				t.Run(name, func(t *testing.T) {
					if err := call(); err == nil {
						t.Fatal("lifecycle call bypassed checkpoint coordination")
					}
				})
			}
		})
	}
}

func writeDiskArchive(t *testing.T, volumes string) string {
	t.Helper()
	path := filepath.Join(t.TempDir(), "source.boxlite")
	var archive bytes.Buffer
	writer := tar.NewWriter(&archive)
	manifest := []byte(`{"version":3,"image":"alpine:old","box_options":{"env":[],"rootfs":{"Image":"alpine:old"},"volumes":` + volumes + `}}`)
	if err := writer.WriteHeader(&tar.Header{Name: "manifest.json", Mode: 0600, Size: int64(len(manifest))}); err != nil {
		t.Fatal(err)
	}
	if _, err := writer.Write(manifest); err != nil {
		t.Fatal(err)
	}
	if err := writer.Close(); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(path, archive.Bytes(), 0600); err != nil {
		t.Fatal(err)
	}
	return path
}

func legacyAgentArchive(t *testing.T, root string) string {
	installOpenCodeFixture(t, root)
	return writeDiskArchive(t, `[{"host_path":"/opt/boxlite/agents/.bundles/`+strings.Repeat("a", 64)+`","guest_path":"/opt/boxlite/agents","read_only":true,"cloud_volume":false},{"host_path":"/user","guest_path":"/workspace","read_only":false}]`)
}

func checkImportedAgent(t *testing.T, data []byte, root string) {
	t.Helper()
	var manifest struct {
		Options struct {
			Volumes []map[string]any `json:"volumes"`
		} `json:"box_options"`
	}
	if err := json.Unmarshal(data, &manifest); err != nil {
		t.Error(err)
		return
	}
	volumes := manifest.Options.Volumes
	if len(volumes) != 2 || volumes[0]["host_path"] != filepath.Join(root, agentTarget) ||
		volumes[0]["guest_path"] != agentTarget || volumes[0]["read_only"] != true ||
		volumes[1]["host_path"] != "/user" || volumes[1]["read_only"] != false {
		t.Errorf("unexpected imported mounts: %v", volumes)
	}
}

func TestCheckpointClientOrdinaryImportUsesNativePresenceAndCachesSuccess(t *testing.T) {
	for _, scenario := range []string{"success", "already-present", "lookup-error", "import-error"} {
		t.Run(scenario, func(t *testing.T) {
			var imports atomic.Int32
			root := t.TempDir()
			client := checkpointRESTClient(t, func(w http.ResponseWriter, r *http.Request) {
				w.Header().Set("Content-Type", "application/json")
				if r.URL.Path == "/v1/config" {
					_, _ = io.WriteString(w, `{"capabilities":{"import_enabled":true}}`)
					return
				}
				if r.Method == http.MethodGet {
					if scenario == "already-present" {
						_, _ = io.WriteString(w, checkpointWireBox("existing", "target", "stopped", "alpine:latest"))
					} else if scenario == "lookup-error" {
						w.WriteHeader(http.StatusConflict)
						_, _ = io.WriteString(w, `{"error":{"code":"invalid_state","message":"lookup failed"}}`)
					} else {
						w.WriteHeader(http.StatusNotFound)
						_, _ = io.WriteString(w, `{"error":{"code":"not_found","message":"missing"}}`)
					}
					return
				}
				_, data, err := readCheckpointManifest(r.Body)
				if err != nil {
					t.Error(err)
				}
				checkImportedAgent(t, data, root)
				imports.Add(1)
				if r.Method != http.MethodPost || r.URL.Path != "/v1/boxes/import" || r.URL.Query().Get("name") != "target" {
					t.Errorf("unexpected import: %s %s", r.Method, r.URL)
				}
				if scenario == "import-error" {
					w.WriteHeader(http.StatusConflict)
					_, _ = io.WriteString(w, `{"error":{"code":"invalid_state","message":"import failed"}}`)
					return
				}
				_, _ = io.WriteString(w, checkpointWireBox("accepted", "target", "stopped", "alpine:latest"))
			})
			client.testAgentRoot = root
			archive := legacyAgentArchive(t, root)
			err := client.ImportBox(t.Context(), "target", archive)
			if scenario == "lookup-error" || scenario == "import-error" {
				if err == nil || client.boxes["target"] != nil {
					t.Fatalf("failed import cached a box: %v", err)
				}
			} else if err != nil {
				t.Fatal(err)
			}
			if scenario == "success" && (client.boxes["target"] == nil || client.boxes["target"].ID() != "accepted") {
				t.Fatal("accepted native handle was not cached")
			}
			wantImports := int32(1)
			if scenario == "already-present" || scenario == "lookup-error" {
				wantImports = 0
			}
			if got := imports.Load(); got != wantImports {
				t.Fatalf("native import count: got %d, want %d; result: %v", got, wantImports, err)
			}
		})
	}
}

func TestCheckpointClientRestorePropagatesInvalidAdmission(t *testing.T) {
	client := checkpointRESTClient(t, func(w http.ResponseWriter, r *http.Request) {
		t.Error("invalid restore reached native REST")
		w.WriteHeader(http.StatusInternalServerError)
	})
	if _, err := client.RestoreCheckpoint(t.Context(), checkpoint.RestoreRequest{}, "bad-attempt", checkpoint.Artifacts{}, nil); err == nil {
		t.Fatal("client accepted invalid checkpoint restore")
	}
}

func TestCheckpointDestroyWithoutHistorySkipsLookup(t *testing.T) {
	useVolumeMountBasePath(t, t.TempDir())
	var deletes atomic.Int32
	client := checkpointRESTClient(t, func(w http.ResponseWriter, r *http.Request) {
		if r.Method != http.MethodDelete || r.URL.Path != "/v1/boxes/public" || r.URL.Query().Get("force") != "true" {
			t.Errorf("unexpected runtime request: %s %s", r.Method, r.URL)
			http.Error(w, "lookup unavailable", http.StatusConflict)
			return
		}
		deletes.Add(1)
		w.WriteHeader(http.StatusNoContent)
	})
	if err := client.Destroy(t.Context(), "public"); err != nil || deletes.Load() != 1 {
		t.Fatalf("Destroy returned %v, got %d forced deletes, want one", err, deletes.Load())
	}
}

func TestCheckpointClientLifecycleUsesNativeRESTUnderTargetLease(t *testing.T) {
	for _, action := range []string{"start", "stop", "export"} {
		for _, scenario := range []string{"success", "lookup-error", "native-error"} {
			t.Run(action+"/"+scenario, func(t *testing.T) {
				var nativeCalls atomic.Int32
				client := checkpointRESTClient(t, func(w http.ResponseWriter, r *http.Request) {
					w.Header().Set("Content-Type", "application/json")
					if r.URL.Path == "/v1/config" {
						_, _ = io.WriteString(w, `{"capabilities":{"export_enabled":true}}`)
						return
					}
					if r.Method == http.MethodGet {
						if scenario == "lookup-error" {
							w.WriteHeader(http.StatusNotFound)
							_, _ = io.WriteString(w, `{"error":{"code":"not_found","message":"missing"}}`)
						} else {
							_, _ = io.WriteString(w, checkpointWireBox("target", "target", "stopped", "alpine:latest"))
						}
						return
					}
					nativeCalls.Add(1)
					if r.Method != http.MethodPost || r.URL.Path != "/v1/boxes/target/"+action {
						t.Errorf("unexpected lifecycle request: %s %s", r.Method, r.URL)
					}
					if scenario == "native-error" {
						w.WriteHeader(http.StatusConflict)
						_, _ = io.WriteString(w, `{"error":{"code":"invalid_state","message":"operation rejected"}}`)
						return
					}
					if action == "export" {
						w.Header().Set("Content-Type", "application/octet-stream")
						_, _ = io.WriteString(w, "exported bytes")
					} else {
						_, _ = io.WriteString(w, checkpointWireBox("target", "target", "stopped", "alpine:latest"))
					}
				})
				var err error
				switch action {
				case "start":
					_, err = client.Start(t.Context(), "target", dto.StartBoxOptions{})
				case "stop":
					err = client.Stop(t.Context(), "target", false)
					if client.boxes["target"] != nil {
						t.Fatal("stopped or failed native handle remained cached")
					}
				case "export":
					var path string
					path, err = client.ExportBox(t.Context(), "target", t.TempDir())
					if scenario == "success" {
						data, readErr := os.ReadFile(path)
						if readErr != nil || string(data) != "exported bytes" {
							t.Fatalf("export lost its bytes: %q %v", data, readErr)
						}
					}
				}
				if (err == nil) != (scenario == "success") {
					t.Fatalf("%s: %v", scenario, err)
				}
				wantNative := int32(1)
				if scenario == "lookup-error" {
					wantNative = 0
				}
				if got := nativeCalls.Load(); got != wantNative {
					t.Fatalf("native lifecycle calls: got %d, want %d; result: %v", got, wantNative, err)
				}
			})
		}
	}
}

func checkpointWireBox(id, name, state, image string) string {
	return fmt.Sprintf(`{"box_id":%q,"name":%q,"status":%q,"image":%q,"cpus":1,"memory_mib":128,"created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-01T00:00:00Z"}`, id, name, state, image)
}

func TestMigrationReportsBlockedNativeState(t *testing.T) {
	for _, state := range []string{"running", "paused", "configured", "stopping", "unknown"} {
		t.Run(state, func(t *testing.T) {
			client := checkpointRESTClient(t, func(w http.ResponseWriter, r *http.Request) {
				if r.Method != http.MethodGet || r.URL.Path != "/v1/boxes/source" {
					t.Errorf("unexpected request for blocked source: %s %s", r.Method, r.URL.Path)
					w.WriteHeader(http.StatusBadRequest)
					return
				}
				w.Header().Set("Content-Type", "application/json")
				_, _ = io.WriteString(w, checkpointWireBox("native", "source", state, "app"))
			})
			result, err := client.ExportMigration(t.Context(), checkpoint.Reference{SourceBoxID: "source"}, t.TempDir(), nil)
			if err == nil || !strings.Contains(err.Error(), state) || result.ArchivePath != "" || result.SourceNativeID != "" {
				t.Fatalf("expected refusal naming %s, got %+v, %v", state, result, err)
			}
		})
	}
}

func TestMigrationPrefersTheBuildRecordedForTheDisk(t *testing.T) {
	digest := "sha256:" + strings.Repeat("d", 64)
	info := &sdk.BoxInfo{Image: "registry:5000/app:latest", ResolvedImage: &sdk.ResolvedImage{ManifestDigest: digest}}
	if pin, err := checkpointImage(info); err != nil || pin != "registry:5000/app@"+digest {
		t.Fatalf("disk image pin = %q, %v", pin, err)
	}
}

func TestMigrationPreflightNeedsTheSameNativeBoxForMounts(t *testing.T) {
	pin := "app@sha256:" + strings.Repeat("a", 64)
	// The REST backend can return a Box handle but cannot attest local export mounts.
	for _, missing := range []string{"source", "native", "local mounts"} {
		t.Run(missing, func(t *testing.T) {
			var reads atomic.Int32
			client := checkpointRESTClient(t, func(w http.ResponseWriter, r *http.Request) {
				if r.Method != http.MethodGet {
					t.Errorf("preflight mutated the source: %s", r.Method)
				}
				w.Header().Set("Content-Type", "application/json")
				logicalOrNative := filepath.Base(r.URL.Path)
				if reads.Add(1) == 2 && logicalOrNative != "native" {
					t.Errorf("mount check followed %q instead of the original native ID", logicalOrNative)
				}
				if logicalOrNative == missing {
					w.WriteHeader(http.StatusNotFound)
					_, _ = io.WriteString(w, `{"error":{"code":"not_found","message":"gone"}}`)
					return
				}
				_, _ = io.WriteString(w, checkpointWireBox("native", "source", "running", pin))
			})
			check, err := client.MigrationSource(t.Context(), "source", nil)
			image, mounts := check.PinnedImage, check.AgentMounts
			if err == nil || image != "" || mounts != "" {
				t.Fatalf("preflight approved an unverifiable source: %q %q %v", image, mounts, err)
			}
			if missing == "source" && reads.Load() != 1 || missing != "source" && reads.Load() != 2 {
				t.Errorf("unexpected lookup count %d", reads.Load())
			}
		})
	}
}

func TestMigrationRejectsTagWithoutCachedBuild(t *testing.T) {
	if _, err := checkpointImage(&sdk.BoxInfo{Image: "alpine:3.21"}); !errors.Is(err, checkpoint.ErrImageDigest) {
		t.Fatalf("tag alone supplied a digest: %v", err)
	}
}

func removeMigrationCandidate(ctx context.Context, client *Client, target, id string) error {
	lease, err := client.checkpointOperations().Lock(ctx, target)
	if err != nil {
		return err
	}
	defer lease.Close()
	return client.cleanupMigrationDisk(ctx, lease, target, id, nil)
}

func TestMigrationDiskWaitsForPhysicalCleanup(t *testing.T) {
	const captured = "old-native"
	var removed atomic.Bool
	client := checkpointRESTClient(t, func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		if r.Method == http.MethodDelete {
			removed.Store(true)
			w.WriteHeader(http.StatusNoContent)
			return
		}
		if removed.Load() {
			w.WriteHeader(http.StatusNotFound)
			_, _ = io.WriteString(w, `{"error":{"code":"not_found","message":"gone"}}`)
			return
		}
		_, _ = io.WriteString(w, checkpointWireBox(captured, "target", "stopped", "app"))
	})
	dir := filepath.Join(client.homeDir, "boxes", captured)
	disks := filepath.Join(dir, "disks")
	if err := os.MkdirAll(disks, 0700); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(disks, "disk.qcow2"), []byte("old disk"), 0600); err != nil {
		t.Fatal(err)
	}
	discard := func() error { return removeMigrationCandidate(t.Context(), client, "target", captured) }
	if os.Geteuid() != 0 {
		if err := os.Chmod(disks, 0500); err != nil {
			t.Fatal(err)
		}
		err := discard()
		if restoreErr := os.Chmod(disks, 0700); restoreErr != nil {
			t.Fatal(restoreErr)
		}
		if err == nil || !removed.Load() {
			t.Fatalf("read-only source must remain pending after native removal: %v", err)
		}
	}
	if err := discard(); err != nil {
		t.Fatalf("retry did not reclaim orphaned source: %v", err)
	}
	if _, err := os.Lstat(dir); !os.IsNotExist(err) {
		t.Fatalf("source directory remains after cleanup: %v", err)
	}
	if err := discard(); err != nil {
		t.Fatalf("duplicate discard: %v", err)
	}
}

func TestMigrationCleanupStopsAtAnUnverifiedDisk(t *testing.T) {
	const id = "captured"
	for _, failure := range []string{"delete", "unreadable directory", "still registered"} {
		t.Run(failure, func(t *testing.T) {
			var deletes atomic.Int32
			client := checkpointRESTClient(t, func(w http.ResponseWriter, r *http.Request) {
				w.Header().Set("Content-Type", "application/json")
				if r.Method == http.MethodDelete {
					deletes.Add(1)
					if failure == "delete" {
						w.WriteHeader(http.StatusConflict)
						_, _ = io.WriteString(w, `{"error":{"code":"invalid_state","message":"disk busy"}}`)
						return
					}
					w.WriteHeader(http.StatusNoContent)
					return
				}
				_, _ = io.WriteString(w, checkpointWireBox(id, "target", "stopped", "app"))
			})
			root := filepath.Join(client.homeDir, "boxes")
			disk := filepath.Join(root, id, "disk.qcow2")
			if failure == "unreadable directory" {
				// A regular file in place of the root makes Lstat fail even as root.
				disk = root
			}
			if err := os.MkdirAll(filepath.Dir(disk), 0700); err != nil {
				t.Fatal(err)
			}
			if err := os.WriteFile(disk, []byte("keep"), 0600); err != nil {
				t.Fatal(err)
			}
			if err := client.recordBoxVolumeMounts(t.Context(), "target", []volumeMount{
				{rootPath: root, hostPath: root, mountPath: "/data", backend: volumeBackendS3},
			}); err != nil {
				t.Fatal(err)
			}
			err := removeMigrationCandidate(t.Context(), client, "target", id)
			if err == nil || deletes.Load() != 1 {
				t.Fatalf("unverified cleanup: deletes=%d err=%v", deletes.Load(), err)
			}
			if record, err := client.readBoxVolumeMountRecord("target"); err != nil || len(record.Entries) != 1 {
				t.Fatalf("cleanup dropped the mount record before confirming disk removal: %#v, %v", record, err)
			}
			if data, err := os.ReadFile(disk); err != nil || string(data) != "keep" {
				t.Fatalf("cleanup changed unverified data: %q %v", data, err)
			}
		})
	}
}

func TestMigrationDiscardPreservesLiveDisksAndReplacementMounts(t *testing.T) {
	for _, state := range []string{"running", "replaced", "absent"} {
		t.Run(state, func(t *testing.T) {
			client := checkpointRESTClient(t, func(w http.ResponseWriter, r *http.Request) {
				if r.Method != http.MethodGet {
					t.Errorf("unexpected mutation %s", r.Method)
				}
				w.Header().Set("Content-Type", "application/json")
				if state == "running" {
					_, _ = io.WriteString(w, checkpointWireBox("captured", "target", "running", "app"))
				} else if state == "replaced" && filepath.Base(r.URL.Path) == "target" {
					_, _ = io.WriteString(w, checkpointWireBox("new-disk", "target", "stopped", "app"))
				} else {
					w.WriteHeader(http.StatusNotFound)
					_, _ = io.WriteString(w, `{"error":{"code":"not_found","message":"gone"}}`)
				}
			})
			root := t.TempDir()
			if err := client.recordBoxVolumeMounts(t.Context(), "target", []volumeMount{
				{rootPath: root, hostPath: root, mountPath: "/data", backend: volumeBackendS3},
			}); err != nil {
				t.Fatal(err)
			}
			if err := client.DiscardMigrationSource(t.Context(), checkpoint.Reference{SourceBoxID: "target"}, "captured"); (err != nil) != (state == "running") {
				t.Fatalf("discard: %v", err)
			}
			record, err := client.readBoxVolumeMountRecord("target")
			if err != nil || (len(record.Entries) == 0) != (state == "absent") {
				t.Fatalf("unexpected mount ownership: %#v, %v", record, err)
			}
		})
	}
}

func TestMigrationDiscardNeverDeletesAReusedName(t *testing.T) {
	var removed atomic.Bool
	client := checkpointRESTClient(t, func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		if r.Method == http.MethodDelete {
			removed.Store(true)
			w.WriteHeader(http.StatusNoContent)
			return
		}
		_, _ = io.WriteString(w, checkpointWireBox("new-native", "old-native", "stopped", "app"))
	})
	if err := client.DiscardMigrationSource(t.Context(), checkpoint.Reference{SourceBoxID: "target"}, "old-native"); err != nil || removed.Load() {
		t.Fatalf("discard affected another disk with the captured ID as its name: removed=%t err=%v", removed.Load(), err)
	}
}

func TestMigrationCleanupRemovesOnlyTheIdentifiedDisk(t *testing.T) {
	ctx := t.Context()
	operation := uuid.NewString()
	target := uuid.NewString()
	req := checkpoint.RestoreRequest{
		Target: target, OperationID: operation, Sequence: 1, Mode: "create",
		PlatformEnv: map[string]string{"BOXLITE_BOX_ID": target},
		Archive: checkpoint.Artifact{
			Reference:      checkpoint.Reference{CheckpointID: operation, ExportJobID: uuid.NewString(), SourceBoxID: target, ArcPath: "gs://bucket/disk"},
			SourceNativeID: "source", SizeBytes: 1, SHA256: strings.Repeat("a", 64), PinnedImage: "app@sha256:" + strings.Repeat("b", 64),
		},
	}
	var removed atomic.Int32
	client := checkpointRESTClient(t, func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		switch r.Method + " " + r.URL.Path {
		case "GET /v1/boxes/candidate":
			_, _ = io.WriteString(w, checkpointWireBox("candidate", "checkpoint-"+operation, "stopped", "app"))
		case "DELETE /v1/boxes/candidate":
			removed.Add(1)
			w.WriteHeader(http.StatusNoContent)
		case "GET /v1/boxes/" + target:
			_, _ = io.WriteString(w, checkpointWireBox(target, "source", "stopped", "app"))
		case "DELETE /v1/boxes/" + target:
			removed.Add(1)
			w.WriteHeader(http.StatusNoContent)
		case "GET /v1/boxes/absent":
			w.WriteHeader(http.StatusNotFound)
			_, _ = io.WriteString(w, `{"error":{"code":"not_found","message":"gone"}}`)
		case "GET /v1/boxes/unavailable":
			w.WriteHeader(http.StatusConflict)
			_, _ = io.WriteString(w, `{"error":{"code":"invalid_state","message":"lookup failed"}}`)
		default:
			t.Errorf("unexpected cleanup request: %s %s", r.Method, r.URL.Path)
			w.WriteHeader(http.StatusBadRequest)
		}
	})
	// Cancel an accepted import by its recorded native ID.
	root := client.checkpointOperations().Root
	if err := os.MkdirAll(root, 0700); err != nil {
		t.Fatal(err)
	}
	intent, err := json.Marshal(map[string]any{"version": 1, "request": req, "stage": "accepted", "acceptedId": "candidate", "publishedId": "candidate"})
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(root, fmt.Sprintf("%x.json", sha256.Sum256([]byte(target)))), intent, 0600); err != nil {
		t.Fatal(err)
	}
	if err := client.CancelMigration(ctx, req); err != nil || removed.Load() != 1 {
		t.Fatalf("candidate cleanup: removed=%d, err=%v", removed.Load(), err)
	}
	if err := client.DiscardMigrationSource(ctx, req.Archive.Reference, "absent"); err != nil {
		t.Fatalf("repeated discard: %v", err)
	}
	if err := client.DiscardMigrationSource(ctx, req.Archive.Reference, "unavailable"); err == nil {
		t.Fatal("lookup failure was treated as absence")
	}
	req.Sequence = 0
	if err := client.CancelMigration(ctx, req); err == nil || removed.Load() != 1 {
		t.Fatalf("invalid cancellation: removed=%d, err=%v", removed.Load(), err)
	}
	if err := client.DiscardMigrationSource(ctx, req.Archive.Reference, target); err == nil || removed.Load() != 1 {
		t.Fatalf("discard accepted a source without native protection: removed=%d, err=%v", removed.Load(), err)
	}
	cancelled, cancel := context.WithCancel(ctx)
	cancel()
	if err := client.CancelMigration(cancelled, req); !errors.Is(err, context.Canceled) {
		t.Fatalf("cancelled rollback: %v", err)
	}
	if err := client.DiscardMigrationSource(cancelled, req.Archive.Reference, "candidate"); !errors.Is(err, context.Canceled) {
		t.Fatalf("cancelled discard: %v", err)
	}
}

func TestCheckpointNativeAdapterLookupAndRemoval(t *testing.T) {
	for _, status := range []int{http.StatusOK, http.StatusNotFound, http.StatusInternalServerError} {
		t.Run(fmt.Sprint(status), func(t *testing.T) {
			client := checkpointRESTClient(t, func(w http.ResponseWriter, r *http.Request) {
				w.Header().Set("Content-Type", "application/json")
				if status != http.StatusOK {
					w.WriteHeader(status)
					code := "internal_error"
					if status == http.StatusNotFound {
						code = "not_found"
					}
					fmt.Fprintf(w, `{"error":{"code":%q,"message":"lookup failed"}}`, code)
					return
				}
				if r.Method == http.MethodDelete {
					w.WriteHeader(http.StatusNoContent)
					return
				}
				_, _ = io.WriteString(w, checkpointWireBox("native-target", "target", "stopped", "alpine:latest"))
			})
			native := nativeCheckpointRecovery{client: client, target: "target"}
			info, err := native.Lookup(t.Context(), "target", "")
			switch status {
			case http.StatusOK:
				if err != nil || info == nil || info.ID != "native-target" || info.State != "stopped" {
					t.Fatalf("lookup: %#v %v", info, err)
				}
			case http.StatusNotFound:
				if info != nil || err != nil {
					t.Fatalf("missing target: %#v %v", info, err)
				}
			default:
				if err == nil {
					t.Fatal("lookup error was swallowed")
				}
			}
			client.boxes["target"] = &sdk.Box{}
			if status == http.StatusOK {
				cached, err := client.runtime.Get(t.Context(), "native-target")
				if err != nil {
					t.Fatal(err)
				}
				client.boxes["target"] = cached
			}
			err = native.Remove(t.Context(), "native-target")
			_, retained := client.boxes["target"]
			if status == http.StatusOK {
				if err != nil || retained {
					t.Fatalf("successful removal retained a handle: %v", err)
				}
			} else if err == nil || !retained {
				t.Fatalf("failed removal changed the cache: %v", err)
			}
		})
	}
}

func TestCheckpointNativeAdapterImport(t *testing.T) {
	for _, fail := range []bool{false, true} {
		t.Run(fmt.Sprint(fail), func(t *testing.T) {
			root := t.TempDir()
			client := checkpointRESTClient(t, func(w http.ResponseWriter, r *http.Request) {
				w.Header().Set("Content-Type", "application/json")
				if r.URL.Path == "/v1/config" {
					_, _ = io.WriteString(w, `{"capabilities":{"import_enabled":true}}`)
					return
				}
				if r.Method != http.MethodPost || r.URL.Path != "/v1/boxes/import" || r.URL.Query().Get("name") != "checkpoint-test" {
					t.Errorf("unexpected import request: %s %s", r.Method, r.URL)
				}
				reader := tar.NewReader(r.Body)
				header, err := reader.Next()
				if err != nil || header.Name != "manifest.json" {
					t.Errorf("adapted archive: %#v %v", header, err)
					return
				}
				data, err := io.ReadAll(reader)
				if err != nil || !bytes.Contains(data, []byte(`["BOXLITE_BOX_ID","target"]`)) {
					t.Errorf("missing target identity: %s %v", data, err)
				}
				checkImportedAgent(t, data, root)
				if fail {
					w.WriteHeader(http.StatusConflict)
					_, _ = io.WriteString(w, `{"error":{"code":"invalid_state","message":"import rejected"}}`)
					return
				}
				_, _ = io.WriteString(w, checkpointWireBox("native-target", "checkpoint-test", "stopped", "alpine:latest"))
			})
			client.testAgentRoot = root
			path := legacyAgentArchive(t, root)
			native := nativeCheckpointRecovery{client: client, target: "target"}
			source := &checkpoint.DownloadedArchive{Path: path, RestoreKey: "target/1/op", Artifact: checkpoint.Artifact{PinnedImage: "alpine@sha256:" + strings.Repeat("a", 64)}}
			id, err := native.Import(t.Context(), source, map[string]string{"BOXLITE_BOX_ID": "target"}, "checkpoint-test")
			if fail {
				if err == nil {
					t.Fatal("failed import reported success")
				}
			} else if err != nil || id != "native-target" {
				t.Fatalf("candidate import: %q %v", id, err)
			}
			if len(client.boxes) != 0 {
				t.Fatal("unpublished candidate entered the public cache")
			}
		})
	}
}

func TestCheckpointClientExportKindAndSourceState(t *testing.T) {
	for _, tc := range []struct{ kind, state, wantError string }{
		{checkpoint.KindDisk, "running", "must be stopped"},
		{checkpoint.KindFull, "stopped", "must be running"},
		{checkpoint.KindFull, "running", ""},
		{"invalid", "running", "invalid checkpoint kind"},
	} {
		t.Run(tc.kind+"/"+tc.state, func(t *testing.T) {
			client := checkpointRESTClient(t, func(w http.ResponseWriter, r *http.Request) {
				w.Header().Set("Content-Type", "application/json")
				if r.URL.Path == "/v1/config" {
					_, _ = io.WriteString(w, `{"capabilities":{"export_enabled":true}}`)
					return
				}
				if r.Method != http.MethodGet || tc.kind == "invalid" {
					t.Errorf("unexpected request: %s %s", r.Method, r.URL)
				}
				_, _ = io.WriteString(w, checkpointWireBox("source", "source", tc.state, "alpine@sha256:"+strings.Repeat("a", 64)))
			})
			_, err := client.ExportCheckpoint(t.Context(), "source", t.TempDir(), tc.kind)
			if tc.wantError != "" {
				if err == nil || !strings.Contains(err.Error(), tc.wantError) {
					t.Fatalf("want error containing %q, got %v", tc.wantError, err)
				}
				return
			}
			// REST rejects IncludeMemory before issuing an export request. A disk
			// export would POST to the server instead.
			var nativeErr *sdk.Error
			if !errors.As(err, &nativeErr) || nativeErr.Code != sdk.ErrUnsupported {
				t.Fatalf("expected SDK to reject IncludeMemory over REST, got %v", err)
			}
		})
	}
}

func TestCheckpointClientExportThroughNativeREST(t *testing.T) {
	for _, tc := range []struct{ scenario, kind, wantError string }{
		{"disk", checkpoint.KindDisk, ""},
		{"default disk", "", ""},
		{"lookup-error", checkpoint.KindDisk, "native operation rejected"},
		{"unrecorded-image", checkpoint.KindDisk, "requires a recorded SHA-256 image build"},
		{"export-error", checkpoint.KindDisk, "native operation rejected"},
		{"invalid-destination", checkpoint.KindDisk, "failed to create export directory"},
	} {
		t.Run(tc.scenario, func(t *testing.T) {
			image := "alpine@sha256:" + strings.Repeat("a", 64)
			client := checkpointRESTClient(t, func(w http.ResponseWriter, r *http.Request) {
				w.Header().Set("Content-Type", "application/json")
				switch {
				case r.URL.Path == "/v1/config":
					_, _ = io.WriteString(w, `{"capabilities":{"export_enabled":true}}`)
				case tc.scenario == "lookup-error" || (tc.scenario == "export-error" && r.Method == http.MethodPost):
					w.WriteHeader(http.StatusConflict)
					_, _ = io.WriteString(w, `{"error":{"code":"invalid_state","message":"native operation rejected"}}`)
				case r.Method == http.MethodGet:
					selected := image
					if tc.scenario == "unrecorded-image" {
						selected = "alpine:latest"
					}
					_, _ = io.WriteString(w, checkpointWireBox("source", "source", "stopped", selected))
				case r.Method == http.MethodPost && r.URL.Path == "/v1/boxes/source/export":
					w.Header().Set("Content-Type", "application/octet-stream")
					_, _ = io.WriteString(w, "captured disk")
				default:
					t.Errorf("unexpected export request: %s %s", r.Method, r.URL)
				}
			})
			destination := t.TempDir()
			if tc.scenario == "invalid-destination" {
				destination = filepath.Join(destination, "file")
				if err := os.WriteFile(destination, []byte("existing file"), 0600); err != nil {
					t.Fatal(err)
				}
			}
			result, err := client.ExportCheckpoint(t.Context(), "source", destination, tc.kind)
			if tc.wantError != "" {
				if err == nil || !strings.Contains(err.Error(), tc.wantError) || result != (checkpoint.CaptureResult{}) {
					t.Fatalf("expected %q and no result, got %+v, %v", tc.wantError, result, err)
				}
				return
			}
			data, readErr := os.ReadFile(result.ArchivePath)
			if err != nil || readErr != nil || filepath.Dir(result.ArchivePath) != destination || string(data) != "captured disk" || result.PinnedImage != image || result.MemorySizeBytes != nil {
				t.Fatalf("export: %+v %v %v", result, err, readErr)
			}
		})
	}
}

func TestLegacyAgentImportRequiresDestinationInstallation(t *testing.T) {
	path := legacyAgentArchive(t, t.TempDir())
	client := checkpointRESTClient(t, func(w http.ResponseWriter, r *http.Request) {
		if r.Method != http.MethodGet {
			t.Errorf("unexpected native import: %s %s", r.Method, r.URL)
		}
		w.Header().Set("Content-Type", "application/json")
		w.WriteHeader(http.StatusNotFound)
		_, _ = io.WriteString(w, `{"error":{"code":"not_found","message":"missing"}}`)
	})
	client.testAgentRoot = t.TempDir()
	source := &checkpoint.DownloadedArchive{Path: path, RestoreKey: "target/1/op", Artifact: checkpoint.Artifact{PinnedImage: "alpine@sha256:" + strings.Repeat("a", 64)}}
	recovery := nativeCheckpointRecovery{client: client, target: "target"}
	for _, kind := range []string{"migration", "checkpoint"} {
		t.Run(kind, func(t *testing.T) {
			var err error
			if kind == "migration" {
				err = client.ImportBox(t.Context(), "target", path)
			} else {
				_, err = recovery.Import(t.Context(), source, map[string]string{"BOXLITE_BOX_ID": "target"}, "target")
			}
			if err == nil || !strings.Contains(err.Error(), "requires a destination installation") {
				t.Fatalf("expected missing destination installation, got %v", err)
			}
			if len(client.boxes) != 0 {
				t.Fatal("failed import published a Box")
			}
			files, err := os.ReadDir(filepath.Dir(path))
			if err != nil || len(files) != 1 || files[0].Name() != filepath.Base(path) {
				t.Fatalf("unexpected archive directory after failure: %v, %v", files, err)
			}
		})
	}
}
