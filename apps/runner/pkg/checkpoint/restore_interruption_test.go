// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package checkpoint

import (
	"context"
	"errors"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/google/uuid"
)

type interruptedLookup struct {
	*recoveryNative
	name string
	err  error
}

func (n interruptedLookup) Lookup(ctx context.Context, name, key string) (*NativeBox, error) {
	if name == n.name && (name != n.target || n.imports != 0) {
		return nil, n.err
	}
	return n.recoveryNative.Lookup(ctx, name, key)
}

func TestRestoreInterruptedLookupRetriesFromDurableStage(t *testing.T) {
	for _, stage := range []string{"candidate", "published", "predecessor"} {
		t.Run(stage, func(t *testing.T) {
			r, req, native, store := recoveryHarness(t)
			old := native.current.ID
			failure := errors.New("lookup unavailable")
			name := map[string]string{"candidate": "checkpoint-" + req.OperationID, "published": req.Target, "predecessor": old}[stage]
			r.Backend = interruptedLookup{native, name, failure}
			_, err := r.Restore(t.Context(), req, uuid.NewString())
			if !errors.Is(err, failure) {
				t.Fatalf("lookup failure lost: %v", err)
			}
			if native.removes != 0 || native.current.ID != old {
				t.Fatal("removed predecessor without confirming both identities")
			}
			id, err := r.Operations.Resolve(req.Target)
			if err != nil {
				t.Fatal(err)
			}
			if stage == "candidate" {
				if id != req.Target || store.calls.Load() != 0 {
					t.Fatal("failed candidate lookup treated as absence")
				}
			} else if candidate := native.candidates["checkpoint-"+req.OperationID]; candidate == nil || id != candidate.ID {
				t.Fatalf("published %q, want imported candidate %+v", id, candidate)
			}
			r.Backend = native
			result, err := r.Restore(t.Context(), req, uuid.NewString())
			if err != nil || result.NativeID != native.current.ID || native.removes != 1 || native.imports != 1 || store.calls.Load() != 1 {
				t.Fatalf("retry: %+v, %v; downloads=%d imports=%d removes=%d", result, err, store.calls.Load(), native.imports, native.removes)
			}
		})
	}
}

type journalInterrupt struct {
	*downloadStore
	*recoveryNative
	stage string
}

func (j journalInterrupt) Download(ctx context.Context, key, path string) error {
	if err := j.downloadStore.Download(ctx, key, path); err != nil {
		return err
	}
	if j.stage == "importing" {
		return os.Rename(j.operations.Root, j.operations.Root+".offline")
	}
	return nil
}

func (j journalInterrupt) Remove(ctx context.Context, id string) error {
	if err := j.recoveryNative.Remove(ctx, id); err != nil {
		return err
	}
	return os.Rename(j.operations.Root, j.operations.Root+".offline")
}

func TestRestoreInterruptedJournalWrite(t *testing.T) {
	for _, stage := range []string{"importing", "accepted"} {
		t.Run(stage, func(t *testing.T) {
			r, req, native, store := recoveryHarness(t)
			fault := journalInterrupt{store, native, stage}
			r.Store, r.Backend = fault, fault
			_, err := r.Restore(t.Context(), req, uuid.NewString())
			if !errors.Is(err, os.ErrNotExist) {
				t.Fatalf("missing journal directory: %v", err)
			}
			root := r.Operations.Root
			if err := os.Rename(root+".offline", root); err != nil {
				t.Fatal(err)
			}
			left, err := filepath.Glob(filepath.Join(r.Artifacts.Root, req.Archive.CheckpointID, ".download-*"))
			if err != nil || len(left) != 0 {
				t.Fatalf("download not released: %v, %v", left, err)
			}
			wantDownloads := int32(1)
			if stage == "importing" {
				wantDownloads++
				if native.imports != 0 || native.removes != 0 {
					t.Fatal("native work started before durable import intent")
				}
			} else if native.removes != 1 {
				t.Fatal("expected failure recording completion after removal")
			}
			r.Store, r.Backend = store, native
			result, err := r.Restore(t.Context(), req, uuid.NewString())
			if err != nil || result.NativeID != native.current.ID || native.imports != 1 || native.removes != 1 || store.calls.Load() != wantDownloads {
				t.Fatalf("retry: %+v, %v; downloads=%d imports=%d removes=%d", result, err, store.calls.Load(), native.imports, native.removes)
			}
		})
	}
}

func TestRestoreRejectsUnusableJournalBeforeDownload(t *testing.T) {
	for _, scenario := range []string{"directory", "oversized predecessor"} {
		t.Run(scenario, func(t *testing.T) {
			r, req, native, store := recoveryHarness(t)
			lease, err := r.Operations.Lock(t.Context(), req.Target)
			if err != nil {
				t.Fatal(err)
			}
			if err := lease.Close(); err != nil {
				t.Fatal(err)
			}
			want := "exceeds 64 KiB"
			if scenario == "directory" {
				want = "regular file"
				if err := os.Mkdir(lease.path, 0700); err != nil {
					t.Fatal(err)
				}
			} else {
				native.current.ID = strings.Repeat("x", 64*1024)
			}
			_, err = r.Restore(t.Context(), req, uuid.NewString())
			if err == nil || !strings.Contains(err.Error(), want) || store.calls.Load() != 0 || native.imports != 0 || native.removes != 0 {
				t.Fatalf("expected %q before transfer or native changes: %v", want, err)
			}
		})
	}
}
