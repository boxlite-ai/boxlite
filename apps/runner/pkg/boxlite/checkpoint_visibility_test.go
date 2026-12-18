// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package boxlite

import (
	"archive/tar"
	"bytes"
	"crypto/sha256"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"

	"github.com/boxlite-ai/runner/pkg/checkpoint"
	"github.com/google/uuid"
	"golang.org/x/sys/unix"
)

func TestCheckpointVisibilityDuringReplacement(t *testing.T) {
	image := "example/app@sha256:" + strings.Repeat("a", 64)
	op := uuid.NewString()
	candidate := checkpointWireBox("new", "checkpoint-"+op, "stopped", image)
	old := checkpointWireBox("old", "public", "stopped", image)
	ordinary := checkpointWireBox("ordinary", "other", "stopped", image)
	pending := checkpointWireBox("pending", "checkpoint-pending", "stopped", image)
	client := checkpointRESTClient(t, func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		switch r.URL.Path {
		case "/v1/boxes":
			fmt.Fprintf(w, `{"boxes":[%s,%s,%s,%s]}`, old, pending, candidate, ordinary)
		case "/v1/boxes/public":
			_, _ = io.WriteString(w, old)
		case "/v1/boxes/new", "/v1/boxes/checkpoint-" + op:
			_, _ = io.WriteString(w, candidate)
		case "/v1/boxes/old":
			if r.Method == http.MethodDelete {
				w.WriteHeader(http.StatusConflict)
				_, _ = io.WriteString(w, `{"error":{"code":"invalid_state","message":"busy"}}`)
				return
			}
			_, _ = io.WriteString(w, old)
		default:
			t.Errorf("unexpected request: %s %s", r.Method, r.URL)
			w.WriteHeader(http.StatusBadRequest)
		}
	})
	// Resume a published replacement whose predecessor is still busy.
	req := checkpoint.RestoreRequest{
		OperationID: op, Sequence: 1, Target: "public", Mode: "recover",
		PlatformEnv: map[string]string{"BOXLITE_BOX_ID": "public"},
		Archive: checkpoint.Artifact{
			Reference: checkpoint.Reference{CheckpointID: uuid.NewString(), ExportJobID: uuid.NewString(), SourceBoxID: "source", ArcPath: "object"},
			SizeBytes: 1, SHA256: strings.Repeat("b", 64), PinnedImage: image,
		},
	}
	ctx := t.Context()
	root := client.checkpointOperations().Root
	if err := os.MkdirAll(root, 0700); err != nil {
		t.Fatal(err)
	}
	record, err := json.Marshal(map[string]any{
		"version": 1, "request": req, "stage": "removing",
		"acceptedId": "new", "publishedId": "new", "predecessorId": "old",
	})
	if err != nil {
		t.Fatal(err)
	}
	path := filepath.Join(root, fmt.Sprintf("%x.json", sha256.Sum256([]byte(req.Target))))
	if err := os.WriteFile(path, record, 0600); err != nil {
		t.Fatal(err)
	}
	_, err = client.RestoreCheckpoint(ctx, req, uuid.NewString(), checkpoint.Artifacts{}, nil)
	if err == nil || !strings.Contains(err.Error(), "predecessor cleanup failed") {
		t.Fatalf("expected pending cleanup: %v", err)
	}
	info, err := client.nativeBoxInfo(ctx, req.Target)
	if err != nil || info.ID != "new" || info.Name != req.Target {
		t.Fatalf("public lookup: %+v, %v", info, err)
	}
	boxes, err := client.listPublicBoxes(ctx)
	if err != nil || len(boxes) != 2 || boxes[0].ID != info.ID || boxes[0].Name != info.Name || boxes[1].ID != "ordinary" || boxes[1].Name != "other" {
		t.Fatalf("public inventory: %+v, %v", boxes, err)
	}
	paths, err := filepath.Glob(filepath.Join(client.checkpointOperations().Root, "*.json"))
	if err != nil || len(paths) != 1 {
		t.Fatalf("journal: %v, %v", paths, err)
	}
	if err := os.WriteFile(paths[0], []byte("{"), 0600); err != nil {
		t.Fatal(err)
	}
	if info, err := client.nativeBoxInfo(ctx, req.Target); err == nil || info != nil {
		t.Fatalf("corrupt journal exposed predecessor: %+v, %v", info, err)
	}
	if boxes, err := client.listPublicBoxes(ctx); err == nil || boxes != nil {
		t.Fatalf("corrupt journal exposed inventory: %+v, %v", boxes, err)
	}
}

func TestCheckpointVisibilityPropagatesInventoryError(t *testing.T) {
	client := checkpointRESTClient(t, func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		w.WriteHeader(http.StatusConflict)
		_, _ = io.WriteString(w, `{"error":{"code":"invalid_state","message":"inventory unavailable"}}`)
	})
	if boxes, err := client.listPublicBoxes(t.Context()); err == nil || !strings.Contains(err.Error(), "inventory unavailable") || len(boxes) != 0 {
		t.Fatalf("inventory: %+v, %v", boxes, err)
	}
}

func TestCheckpointRejectedImportLeavesOnlySource(t *testing.T) {
	for _, scenario := range []string{"identity", "invalid mode", "read-only staging", "short-write"} {
		t.Run(scenario, func(t *testing.T) {
			// Isolate the file size limit from the test runner and its logs.
			if scenario == "short-write" && os.Getenv("CHECKPOINT_TAR_WRITE_CHILD") != "1" {
				cmd := exec.CommandContext(t.Context(), os.Args[0], "-test.run=^TestCheckpointRejectedImportLeavesOnlySource$/^short-write$")
				cmd.Env = append(os.Environ(), "CHECKPOINT_TAR_WRITE_CHILD=1")
				if dir := os.Getenv("GOCOVERDIR"); dir != "" && testing.CoverMode() != "" {
					cmd.Args = append(cmd.Args, "-test.gocoverdir="+dir)
				}
				if out, err := cmd.CombinedOutput(); err != nil {
					t.Fatalf("short archive write: %v\n%s", err, out)
				}
				return
			}
			const manifest = `{"box_options":{}}`
			var data bytes.Buffer
			writer := tar.NewWriter(&data)
			if err := writer.WriteHeader(&tar.Header{Name: "manifest.json", Mode: 0600, Size: int64(len(manifest))}); err != nil {
				t.Fatal(err)
			}
			if _, err := io.WriteString(writer, manifest); err != nil {
				t.Fatal(err)
			}
			if err := writer.Close(); err != nil {
				t.Fatal(err)
			}
			dir := t.TempDir()
			env := map[string]string{"BOXLITE_BOX_ID": "target"}
			if scenario == "identity" {
				env["APP_KEY"] = "unexpected"
			}
			if scenario == "invalid mode" {
				// A base-256 mode wider than 56 bits can be read but not re-encoded.
				header := data.Bytes()[:512]
				header[100] = 0x81
				copy(header[148:156], "        ")
				sum := 0
				for _, b := range header {
					sum += int(b)
				}
				copy(header[148:156], fmt.Sprintf("%06o\x00 ", sum))
			}
			source := &checkpoint.DownloadedArchive{Path: filepath.Join(dir, "source.boxlite"), Artifact: checkpoint.Artifact{PinnedImage: "app@sha256:" + strings.Repeat("a", 64)}}
			if err := os.WriteFile(source.Path, data.Bytes(), 0600); err != nil {
				t.Fatal(err)
			}
			if scenario == "read-only staging" {
				if os.Geteuid() == 0 {
					t.Skip("requires directory permission checks")
				}
				if err := os.Chmod(dir, 0500); err != nil {
					t.Fatal(err)
				}
				defer os.Chmod(dir, 0700)
			}
			native := nativeCheckpointRecovery{client: checkpointRESTClient(t, func(w http.ResponseWriter, r *http.Request) {
				t.Errorf("rejected archive reached runtime: %s", r.URL)
			})}
			if scenario == "short-write" {
				var original unix.Rlimit
				if err := unix.Getrlimit(unix.RLIMIT_FSIZE, &original); err != nil {
					t.Fatal(err)
				}
				// Only the tar header fits, not the rewritten manifest.
				if err := unix.Setrlimit(unix.RLIMIT_FSIZE, &unix.Rlimit{Cur: 512, Max: original.Max}); err != nil {
					t.Fatal(err)
				}
				defer unix.Setrlimit(unix.RLIMIT_FSIZE, &original)
			}
			id, err := native.Import(t.Context(), source, env, "checkpoint-target")
			if id != "" || err == nil {
				t.Fatalf("unexpected import: %q, %v", id, err)
			}
			switch scenario {
			case "identity":
				if !strings.Contains(err.Error(), "reserved identity keys") {
					t.Fatal(err)
				}
			case "invalid mode":
				if !strings.Contains(err.Error(), "cannot encode header") {
					t.Fatal(err)
				}
			case "read-only staging":
				if !errors.Is(err, os.ErrPermission) {
					t.Fatal(err)
				}
			case "short-write":
				if !errors.Is(err, unix.EFBIG) {
					t.Fatal(err)
				}
			}
			entries, err := os.ReadDir(dir)
			if err != nil || len(entries) != 1 || entries[0].Name() != "source.boxlite" {
				t.Fatalf("unexpected staging contents: %v, %v", entries, err)
			}
		})
	}
}
