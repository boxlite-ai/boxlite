// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package checkpoint

import (
	"context"
	"errors"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"github.com/google/uuid"
	"golang.org/x/sys/unix"
)

// Cancel on a particular admission check, without racing a timer against flock.
type admissionContext struct {
	context.Context
	cancel context.CancelFunc
	checks atomic.Int32
}

func (c *admissionContext) Err() error {
	if c.checks.Add(-1) == 0 {
		c.cancel()
	}
	return c.Context.Err()
}

func TestCheckpointAdmissionCancellationReleasesLease(t *testing.T) {
	// The first check is before opening the lock, then one on either side of flock.
	for _, check := range []int32{2, 3} {
		r, req, native, store := recoveryHarness(t)
		ctx, cancel := context.WithCancel(t.Context())
		admission := &admissionContext{Context: ctx, cancel: cancel}
		admission.checks.Store(check)
		_, err := r.Restore(admission, req, uuid.NewString())
		cancel()
		if !errors.Is(err, context.Canceled) || native.imports != 0 || store.calls.Load() != 0 {
			t.Fatalf("check %d: work admitted despite cancellation: %v", check, err)
		}
		retry, stop := context.WithTimeout(t.Context(), 5*time.Second)
		lease, err := r.Operations.Lock(retry, req.Target)
		stop()
		if err != nil {
			t.Fatalf("check %d: lease not released: %v", check, err)
		}
		if err := lease.Close(); err != nil {
			t.Fatal(err)
		}
	}
	a := Artifacts{Root: t.TempDir()}
	ref := reference()
	ctx, cancel := context.WithCancel(t.Context())
	cancel()
	if _, err := a.Export(ctx, ref, noCapture(t)); !errors.Is(err, context.Canceled) {
		t.Fatalf("canceled export: %v", err)
	}
	mustExport(t, a, ref, captureBytes("first capture"))
}

func TestCheckpointUnsafeWorkRoots(t *testing.T) {
	root := t.TempDir()
	link := filepath.Join(root, "operations")
	if err := os.Symlink(t.TempDir(), link); err != nil {
		t.Fatal(err)
	}
	if lease, err := (Operations{Root: link}).Lock(t.Context(), "target"); err == nil || lease != nil {
		t.Fatalf("leased through symlink: %v, %v", lease, err)
	}
	dangling := filepath.Join(root, "dangling")
	if err := os.Symlink(filepath.Join(root, "missing"), dangling); err != nil {
		t.Fatal(err)
	}
	file := filepath.Join(root, "file")
	if err := os.WriteFile(file, nil, 0600); err != nil {
		t.Fatal(err)
	}
	for path, want := range map[string]error{dangling: os.ErrNotExist, filepath.Join(file, "subdir"): unix.ENOTDIR} {
		if _, err := (Artifacts{Root: path}).Export(t.Context(), reference(), noCapture(t)); !errors.Is(err, want) {
			t.Errorf("work root %q: want %v, got %v", path, want, err)
		}
	}
}

func TestCheckpointPrivateDirectoryFailures(t *testing.T) {
	if os.Geteuid() == 0 {
		t.Skip("requires directory permission checks")
	}
	for _, tc := range []struct {
		name   string
		mode   os.FileMode
		intent bool
	}{
		{"create intent", 0500, false},
		{"sync intent directory", 0300, true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			a := Artifacts{Root: t.TempDir()}
			ref := reference()
			dir := filepath.Join(a.Root, ref.CheckpointID, ref.ExportJobID)
			if err := os.MkdirAll(dir, 0700); err != nil {
				t.Fatal(err)
			}
			if err := os.Chmod(dir, tc.mode); err != nil {
				t.Fatal(err)
			}
			_, err := a.Export(t.Context(), ref, noCapture(t))
			if restoreErr := os.Chmod(dir, 0700); restoreErr != nil {
				t.Fatal(restoreErr)
			}
			if !errors.Is(err, os.ErrPermission) {
				t.Fatalf("expected permission error before capture: %v", err)
			}
			if tc.intent {
				if _, err := a.Export(t.Context(), ref, noCapture(t)); err == nil || !strings.Contains(err.Error(), "refusing to recapture") {
					t.Fatalf("intent did not fence retry: %v", err)
				}
			} else {
				mustExport(t, a, ref, captureBytes("retry"))
			}
		})
	}

	a, record, store := uploaded(t)
	dir := filepath.Join(a.Root, record.CheckpointID)
	if err := os.Chmod(dir, 0500); err != nil {
		t.Fatal(err)
	}
	defer os.Chmod(dir, 0700)
	if _, err := a.Download(t.Context(), record, uuid.NewString(), store); !errors.Is(err, os.ErrPermission) || store.calls.Load() != 0 {
		t.Fatalf("download without writable staging: %v", err)
	}
	ref := reference()
	ref.CheckpointID = record.CheckpointID
	if _, err := a.Export(t.Context(), ref, noCapture(t)); !errors.Is(err, os.ErrPermission) {
		t.Fatalf("export without private directory: %v", err)
	}
	if err := writeRecord(dir, record); !errors.Is(err, os.ErrPermission) {
		t.Fatalf("record without writable staging: %v", err)
	}
}

func TestCheckpointPartialMetadataWrites(t *testing.T) {
	// A process-wide file limit would also truncate the parent's test log.
	if os.Getenv("CHECKPOINT_PARTIAL_WRITE_CHILD") != "1" {
		cmd := exec.CommandContext(t.Context(), os.Args[0], "-test.run=^TestCheckpointPartialMetadataWrites$")
		cmd.Env = append(os.Environ(), "CHECKPOINT_PARTIAL_WRITE_CHILD=1")
		if dir := os.Getenv("GOCOVERDIR"); dir != "" && testing.CoverMode() != "" {
			cmd.Args = append(cmd.Args, "-test.gocoverdir="+dir)
		}
		if out, err := cmd.CombinedOutput(); err != nil {
			t.Fatalf("partial metadata writes: %v\n%s", err, out)
		}
		return
	}
	r, req, native, store := recoveryHarness(t)
	ref := reference()
	ref.ArcPath = strings.Repeat("a", 48*1024)
	req.PlatformEnv["BOXLITE_TRACESTATE"] = ref.ArcPath
	var original unix.Rlimit
	if err := unix.Getrlimit(unix.RLIMIT_FSIZE, &original); err != nil {
		t.Fatal(err)
	}
	limit := original
	limit.Cur = 32 * 1024
	if err := unix.Setrlimit(unix.RLIMIT_FSIZE, &limit); err != nil {
		t.Fatal(err)
	}
	defer func() {
		if err := unix.Setrlimit(unix.RLIMIT_FSIZE, &original); err != nil {
			t.Fatal(err)
		}
	}()
	if _, err := r.Artifacts.Export(t.Context(), ref, noCapture(t)); !errors.Is(err, unix.EFBIG) {
		t.Fatalf("partial capture intent: %v", err)
	}
	if _, err := r.Artifacts.Export(t.Context(), ref, noCapture(t)); err == nil || !strings.Contains(err.Error(), "refusing to recapture") {
		t.Fatalf("partial intent did not fence retry: %v", err)
	}
	if err := writeRecord(r.Artifacts.Root, Artifact{Reference: ref}); !errors.Is(err, unix.EFBIG) {
		t.Fatalf("partial artifact metadata: %v", err)
	}
	if _, err := r.Restore(t.Context(), req, uuid.NewString()); !errors.Is(err, unix.EFBIG) || native.imports != 0 || store.calls.Load() != 0 {
		t.Fatalf("partial journal: %v", err)
	}
	for _, root := range []string{r.Artifacts.Root, r.Operations.Root} {
		entries, err := os.ReadDir(root)
		if err != nil {
			t.Fatal(err)
		}
		for _, entry := range entries {
			if !entry.IsDir() && !strings.HasSuffix(entry.Name(), ".lock") {
				t.Errorf("partial metadata leaked: %s", entry.Name())
			}
		}
	}
}
