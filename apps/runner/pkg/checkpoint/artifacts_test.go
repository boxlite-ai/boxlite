// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package checkpoint

import (
	"context"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/google/uuid"
)

func reference() Reference {
	return Reference{CheckpointID: uuid.NewString(), ExportJobID: uuid.NewString(), SourceBoxID: "source", ArcPath: "gs://archives/checkpoints/" + uuid.NewString() + ".boxlite"}
}

func TestCheckpointArtifactDurabilityFailurePreventsCapture(t *testing.T) {
	if os.Geteuid() == 0 {
		t.Skip("directory permission failure requires an unprivileged user")
	}
	for _, nested := range []bool{false, true} {
		t.Run(fmt.Sprintf("nested=%v", nested), func(t *testing.T) {
			parent := t.TempDir()
			if err := os.Chmod(parent, 0300); err != nil {
				t.Fatal(err)
			}
			defer os.Chmod(parent, 0700)
			root := parent
			if nested {
				root = filepath.Join(parent, "new", "archives")
			}
			captured := false
			_, err := (Artifacts{Root: root}).Export(context.Background(), reference(), func(ctx context.Context, path string) (CaptureResult, error) {
				captured = true
				return captureBytes("must not capture before parent durability")(ctx, path)
			})
			if captured {
				t.Fatal("capture ran before the parent directory could be synced")
			}
			if !errors.Is(err, os.ErrPermission) {
				t.Fatalf("expected parent sync permission error, got %v", err)
			}
		})
	}
}

func captureBytes(data string) Capture {
	return func(_ context.Context, directory string) (CaptureResult, error) {
		path := filepath.Join(directory, "source.boxlite")
		return CaptureResult{ArchivePath: path, PinnedImage: "registry:5000/app@sha256:" + strings.Repeat("a", 64)}, os.WriteFile(path, []byte(data), 0600)
	}
}

func mustExport(t *testing.T, artifacts Artifacts, ref Reference, capture Capture) Artifact {
	t.Helper()
	record, err := artifacts.Export(context.Background(), ref, capture)
	if err != nil {
		t.Fatal(err)
	}
	return record
}

func noCapture(t *testing.T) Capture {
	t.Helper()
	return func(context.Context, string) (CaptureResult, error) {
		t.Error("source must not be captured again")
		return CaptureResult{}, errors.New("unexpected capture")
	}
}

type transferStore struct {
	mu       sync.Mutex
	uploaded map[string][]byte
	fail     bool
	entered  chan struct{}
	resume   chan struct{}
}

func (s *transferStore) Upload(ctx context.Context, key, path string) error {
	if s.entered != nil {
		close(s.entered)
		select {
		case <-s.resume:
		case <-ctx.Done():
			return ctx.Err()
		}
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.fail {
		return errors.New("upload unavailable")
	}
	data, err := os.ReadFile(path)
	if err != nil {
		return err
	}
	if s.uploaded == nil {
		s.uploaded = map[string][]byte{}
	}
	s.uploaded[key] = data
	return nil
}
func (*transferStore) Download(context.Context, string, string) error {
	return errors.New("download not expected")
}
func (*transferStore) Remove(context.Context, string) error { return errors.New("remove not expected") }

type migrationStore struct {
	transferStore
	removed []string
}

func (s *migrationStore) Remove(_ context.Context, key string) error {
	s.removed = append(s.removed, key)
	delete(s.uploaded, key)
	return nil
}

func TestMigrationRetirementRetriesLocalCleanupBehindFence(t *testing.T) {
	ctx := t.Context()
	artifacts := Artifacts{Root: t.TempDir()}
	store := &migrationStore{}
	ref := reference()
	record := mustExport(t, artifacts, ref, captureBytes(t.Name()))
	if _, err := artifacts.Upload(ctx, record, store); err != nil {
		t.Fatal(err)
	}
	dir := filepath.Join(artifacts.Root, ref.CheckpointID, ref.ExportJobID)
	archive := filepath.Join(dir, "archive.boxlite")
	if err := os.Remove(archive); err != nil {
		t.Fatal(err)
	}
	// A nonempty directory blocks unlink even when tests run as root.
	child := filepath.Join(archive, "busy")
	if err := os.MkdirAll(child, 0700); err != nil {
		t.Fatal(err)
	}
	if _, err := artifacts.RetireMigration(ctx, ref, store, false); err == nil {
		t.Fatal("reported successful retirement with the local archive still present")
	}
	if _, ok := store.uploaded[ref.ArcPath]; ok {
		t.Error("remote archive was not retired")
	}
	if _, err := artifacts.Export(ctx, ref, noCapture(t)); err == nil || !strings.Contains(err.Error(), "retired") {
		t.Fatalf("failed cleanup permitted another export: %v", err)
	}
	if err := os.Remove(child); err != nil {
		t.Fatal(err)
	}
	if _, err := artifacts.RetireMigration(ctx, ref, store, false); err != nil {
		t.Fatalf("cleanup retry: %v", err)
	}
	if _, err := os.Lstat(archive); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("archive survived retirement: %v", err)
	}
}

func TestMigrationRetirementFencesUploadsAndCleansInterruptedCapture(t *testing.T) {
	ctx := t.Context()
	artifacts := Artifacts{Root: filepath.Join(t.TempDir(), "runner[blue")}
	store := &migrationStore{}
	ref := reference()
	if _, err := artifacts.RetireMigration(ctx, Reference{}, store, false); err == nil {
		t.Fatal("accepted a missing capture identity")
	}
	if _, err := artifacts.RetireMigration(ctx, ref, store, true); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("discard without a receipt: %v", err)
	}
	record := mustExport(t, artifacts, ref, captureBytes(t.Name()))
	if _, err := artifacts.RetireMigration(ctx, ref, store, true); err == nil || len(store.removed) != 0 {
		t.Fatalf("discard accepted a capture without a native identity: %v, %v", store.removed, err)
	}
	if _, err := artifacts.Upload(ctx, record, store); err != nil {
		t.Fatal(err)
	}
	dir := filepath.Join(artifacts.Root, ref.CheckpointID, ref.ExportJobID)
	stage := filepath.Join(dir, ".export-interrupted")
	if err := os.Mkdir(stage, 0700); err != nil {
		t.Fatal(err)
	}
	if err := os.Mkdir(filepath.Join(dir, "retired"), 0700); err != nil {
		t.Fatal(err)
	}
	if _, err := artifacts.RetireMigration(ctx, ref, store, false); err == nil || len(store.removed) != 0 {
		t.Fatalf("remote cleanup preceded a durable fence: %v, %v", store.removed, err)
	}
	if err := os.Remove(filepath.Join(dir, "retired")); err != nil {
		t.Fatal(err)
	}
	if _, err := artifacts.RetireMigration(ctx, ref, store, false); err != nil {
		t.Fatal(err)
	}
	for _, path := range []string{stage, filepath.Join(dir, "archive.boxlite")} {
		if _, err := os.Stat(path); !errors.Is(err, os.ErrNotExist) {
			t.Fatalf("local capture survived rollback: %s, %v", path, err)
		}
	}
	if _, err := artifacts.Upload(ctx, record, store); err == nil || !strings.Contains(err.Error(), "retired") {
		t.Fatalf("delayed upload: %v", err)
	}
	if len(store.uploaded) != 0 || len(store.removed) != 1 || store.removed[0] != ref.ArcPath {
		t.Fatalf("unexpected remote cleanup: %v, %v", store.removed, store.uploaded)
	}
}

func TestCheckpointValidatesDiskAtCaptureAndReplay(t *testing.T) {
	blocked := errors.New("wrong policy")
	artifacts := Artifacts{Root: t.TempDir(), CheckDisk: func(string) error { return blocked }}
	if _, err := artifacts.Export(t.Context(), reference(), captureBytes("disk")); !errors.Is(err, blocked) {
		t.Fatalf("capture: %v", err)
	}
	ref := reference()
	mustExport(t, Artifacts{Root: artifacts.Root}, ref, captureBytes("disk"))
	if _, err := artifacts.Export(t.Context(), ref, noCapture(t)); !errors.Is(err, blocked) {
		t.Fatalf("replay: %v", err)
	}
}

func TestCheckpointArtifactReplayDoesNotReadTheSource(t *testing.T) {
	artifacts := Artifacts{Root: t.TempDir()}
	ref := reference()
	first := mustExport(t, artifacts, ref, captureBytes(t.Name()))
	ref.Kind = KindDisk // Explicit disk and legacy omitted kind identify the same capture.
	second := mustExport(t, Artifacts{Root: artifacts.Root}, ref, noCapture(t))
	if second != first {
		t.Fatalf("replay changed the artifact: %#v != %#v", second, first)
	}
	path := filepath.Join(artifacts.Root, ref.CheckpointID, ref.ExportJobID, "archive.boxlite")
	info, err := os.Stat(path)
	if err != nil {
		t.Fatal(err)
	}
	if info.Mode().Perm() != 0400 || info.Size() != first.SizeBytes {
		t.Fatalf("archive mode/size: %v", info)
	}
	size, digest, err := checksum(path)
	if err != nil || size != first.SizeBytes || digest != first.SHA256 {
		t.Fatalf("persisted digest does not describe the actual archive: %v", err)
	}
}

func TestCheckpointArtifactRetainedThroughUploadRetryUntilAcknowledgment(t *testing.T) {
	artifacts := Artifacts{Root: t.TempDir()}
	record := mustExport(t, artifacts, reference(), captureBytes(t.Name()))
	store := &transferStore{fail: true}
	if _, err := artifacts.Upload(context.Background(), record, store); err == nil {
		t.Fatal("failed upload succeeded")
	}
	store.fail = false
	if _, err := artifacts.Upload(context.Background(), record, store); err != nil {
		t.Fatal(err)
	}
	path := filepath.Join(artifacts.Root, record.CheckpointID, record.ExportJobID, "archive.boxlite")
	before, err := os.ReadFile(path)
	if err != nil {
		t.Fatalf("upload removed unacknowledged artifact: %v", err)
	}
	if string(store.uploaded[record.ArcPath]) != string(before) {
		t.Fatal("upload did not use the captured file")
	}
	if err := artifacts.Acknowledge(context.Background(), record); err != nil {
		t.Fatal(err)
	}
	if _, err := os.Stat(path); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("acknowledged archive still exists: %v", err)
	}
	if err := artifacts.Acknowledge(context.Background(), record); err != nil {
		t.Fatal(err)
	}
	if _, err := artifacts.Export(context.Background(), record.Reference, noCapture(t)); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("late export must not recapture: %v", err)
	}
}

func TestCheckpointArtifactUploadDoesNotBlockAnotherCaptureOfTheSameSource(t *testing.T) {
	artifacts := Artifacts{Root: t.TempDir()}
	first := mustExport(t, artifacts, reference(), captureBytes(t.Name()+"/first"))
	store := &transferStore{entered: make(chan struct{}), resume: make(chan struct{})}
	upload := make(chan error, 1)
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	go func() { _, err := artifacts.Upload(ctx, first, store); upload <- err }()
	select {
	case <-store.entered:
	case <-ctx.Done():
		t.Fatal(ctx.Err())
	}
	defer close(store.resume)
	// The first upload remains blocked while another export publishes. Both
	// requests refer to the same source, but never share a local archive path.
	second := mustExport(t, artifacts, reference(), captureBytes(t.Name()+"/second"))
	if first.SHA256 == second.SHA256 {
		t.Fatal("different captures have the same artifact")
	}
	store.resume <- struct{}{}
	if err := <-upload; err != nil {
		t.Fatal(err)
	}
	if err := artifacts.Acknowledge(ctx, first); err != nil {
		t.Fatal(err)
	}
	if _, err := artifacts.Upload(ctx, second, &transferStore{}); err != nil {
		t.Fatalf("first cleanup damaged second capture: %v", err)
	}
}

func TestCheckpointArtifactConcurrentRedeliveryCapturesOnlyOnce(t *testing.T) {
	artifacts := Artifacts{Root: t.TempDir()}
	ref := reference()
	entered, resume := make(chan struct{}), make(chan struct{})
	var count atomic.Int32
	capture := func(ctx context.Context, path string) (CaptureResult, error) {
		if count.Add(1) != 1 {
			return CaptureResult{}, errors.New("duplicate capture")
		}
		close(entered)
		<-resume
		return captureBytes(t.Name())(ctx, path)
	}
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	results := make(chan error, 2)
	go func() { _, err := artifacts.Export(ctx, ref, capture); results <- err }()
	select {
	case <-entered:
	case <-ctx.Done():
		t.Fatal(ctx.Err())
	}
	go func() { _, err := (Artifacts{Root: artifacts.Root}).Export(ctx, ref, capture); results <- err }()
	close(resume)
	for range 2 {
		if err := <-results; err != nil {
			t.Fatal(err)
		}
	}
	if count.Load() != 1 {
		t.Fatalf("captured %d times", count.Load())
	}
}

func TestCheckpointArtifactMissingOrCorruptFilesNeverRecaptureOrUpload(t *testing.T) {
	for _, damage := range []string{"missing", "changed", "metadata", "symlink"} {
		t.Run(damage, func(t *testing.T) {
			artifacts := Artifacts{Root: t.TempDir()}
			record := mustExport(t, artifacts, reference(), captureBytes(t.Name()))
			directory := filepath.Join(artifacts.Root, record.CheckpointID, record.ExportJobID)
			path := filepath.Join(directory, "archive.boxlite")
			switch damage {
			case "missing":
				if err := os.Remove(path); err != nil {
					t.Fatal(err)
				}
			case "changed":
				if err := os.Chmod(path, 0600); err != nil {
					t.Fatal(err)
				}
				if err := os.WriteFile(path, []byte("changed"), 0600); err != nil {
					t.Fatal(err)
				}
			case "metadata":
				if err := os.WriteFile(filepath.Join(directory, "artifact.json"), []byte("{"), 0600); err != nil {
					t.Fatal(err)
				}
			case "symlink":
				if err := os.Remove(path); err != nil {
					t.Fatal(err)
				}
				if err := os.Symlink(filepath.Join(directory, "artifact.json"), path); err != nil {
					t.Fatal(err)
				}
			}
			if _, err := artifacts.Export(context.Background(), record.Reference, noCapture(t)); err == nil {
				t.Fatal("damaged replay succeeded")
			}
			store := &transferStore{}
			if _, err := artifacts.Upload(context.Background(), record, store); err == nil {
				t.Fatal("damaged artifact uploaded")
			}
			if len(store.uploaded) != 0 {
				t.Fatal("upload store was called for damaged archive")
			}
		})
	}
}

func TestCheckpointArtifactFailedCaptureIsNotRepeatedAfterRestart(t *testing.T) {
	artifacts := Artifacts{Root: t.TempDir()}
	ref := reference()
	_, err := artifacts.Export(context.Background(), ref, func(_ context.Context, path string) (CaptureResult, error) {
		if err := os.WriteFile(filepath.Join(path, "partial.boxlite"), []byte("partial"), 0600); err != nil {
			t.Fatal(err)
		}
		return CaptureResult{}, errors.New("capture failed after writing")
	})
	if err == nil {
		t.Fatal("capture unexpectedly succeeded")
	}
	entries, err := os.ReadDir(filepath.Join(artifacts.Root, ref.CheckpointID, ref.ExportJobID))
	if err != nil {
		t.Fatal(err)
	}
	if len(entries) != 1 || entries[0].Name() != "capture.json" {
		t.Fatalf("partial export leaked: %v", entries)
	}
	if _, err := (Artifacts{Root: artifacts.Root}).Export(context.Background(), ref, noCapture(t)); err == nil {
		t.Fatal("failed capture was repeated")
	}
}

func TestCheckpointArtifactRejectsInvalidOwnersBeforeCreatingWork(t *testing.T) {
	for _, id := range []string{"../escape", "", "AAAAAAAA-AAAA-4AAA-8AAA-AAAAAAAAAAAA", "a/b"} {
		t.Run(fmt.Sprintf("%q", id), func(t *testing.T) {
			root := filepath.Join(t.TempDir(), "untouched")
			ref := reference()
			ref.CheckpointID = id
			if _, err := (Artifacts{Root: root}).Export(context.Background(), ref, noCapture(t)); err == nil {
				t.Fatal("invalid owner accepted")
			}
			if _, err := os.Stat(root); !errors.Is(err, os.ErrNotExist) {
				t.Fatalf("invalid request created work directory: %v", err)
			}
		})
	}
}

func TestCheckpointPinsOnlyTheSourcesRecordedBuild(t *testing.T) {
	digest := "sha256:" + strings.Repeat("a", 64)
	for _, reference := range []string{"registry:5000/org/app:tag", "registry:5000/org/app@" + digest} {
		pinned, err := PinImage(reference, digest)
		if err != nil || pinned != "registry:5000/org/app@"+digest {
			t.Fatalf("image pin: %q, %v", pinned, err)
		}
	}
	if _, err := PinImage("registry:5000/org/app:tag", ""); err == nil {
		t.Fatal("mutable tag with no disk build record was accepted")
	}
	if _, err := PinImage("registry:5000/org/app:tag", "sha256:abc"); err == nil {
		t.Fatal("invalid recorded digest was accepted")
	}
}

func TestFullCheckpointArtifactUploadAndAcknowledge(t *testing.T) {
	for _, size := range []int64{0, 4096} {
		t.Run(fmt.Sprint(size), func(t *testing.T) {
			artifacts, ref := Artifacts{Root: t.TempDir()}, reference()
			ref.Kind = KindFull
			record := mustExport(t, artifacts, ref, func(ctx context.Context, dir string) (CaptureResult, error) {
				result, err := captureBytes("archive")(ctx, dir)
				result.MemorySizeBytes = &size
				return result, err
			})
			if record.Kind != KindFull || record.MemorySizeBytes == nil || *record.MemorySizeBytes != size {
				t.Fatalf("incorrect export metadata: %+v", record)
			}
			replayed := mustExport(t, Artifacts{Root: artifacts.Root}, ref, noCapture(t))
			if replayed.MemorySizeBytes == record.MemorySizeBytes || !artifactsEqual(replayed, record) {
				t.Fatalf("full replay should return equal metadata without recapturing: %+v != %+v", replayed, record)
			}
			store := &transferStore{}
			wrong := record
			other := size + 1
			wrong.MemorySizeBytes = &other
			if _, err := artifacts.Upload(t.Context(), wrong, store); err == nil {
				t.Fatal("upload accepted a different memory size")
			}
			if err := artifacts.Acknowledge(t.Context(), wrong); err == nil {
				t.Fatal("acknowledgment accepted a different memory size")
			}
			uploaded, err := artifacts.Upload(t.Context(), record, store)
			if err != nil || uploaded.MemorySizeBytes == record.MemorySizeBytes || !artifactsEqual(uploaded, record) {
				t.Fatalf("upload should compare memory size by value: %+v %v", uploaded, err)
			}
			if string(store.uploaded[ref.ArcPath]) != "archive" {
				t.Fatal("upload did not transfer the captured bytes")
			}
			if err := artifacts.Acknowledge(t.Context(), record); err != nil {
				t.Fatal(err)
			}
			path := filepath.Join(artifacts.Root, ref.CheckpointID, ref.ExportJobID, "archive.boxlite")
			if _, err := os.Stat(path); !errors.Is(err, os.ErrNotExist) {
				t.Fatalf("acknowledgment did not remove the archive: %v", err)
			}
		})
	}
}

func TestCheckpointArtifactRejectsInvalidMemoryMetadata(t *testing.T) {
	negative, zero := int64(-1), int64(0)
	for _, tc := range []struct {
		name, kind string
		size       *int64
	}{
		{"missing", KindFull, nil},
		{"negative", KindFull, &negative},
		{"disk", KindDisk, &zero},
		{"legacy disk", "", &zero},
	} {
		t.Run(tc.name, func(t *testing.T) {
			artifacts, ref := Artifacts{Root: t.TempDir()}, reference()
			ref.Kind = tc.kind
			if _, err := artifacts.Export(t.Context(), ref, func(ctx context.Context, dir string) (CaptureResult, error) {
				result, err := captureBytes("archive")(ctx, dir)
				result.MemorySizeBytes = tc.size
				return result, err
			}); err == nil || !strings.Contains(err.Error(), "memorySizeBytes") {
				t.Fatalf("export validation: %v", err)
			}
			directory := filepath.Join(artifacts.Root, ref.CheckpointID, ref.ExportJobID)
			record := Artifact{Reference: ref, SizeBytes: 1, SHA256: strings.Repeat("a", 64), PinnedImage: "alpine@sha256:" + strings.Repeat("a", 64), MemorySizeBytes: tc.size}
			if err := writeRecord(directory, record); err != nil {
				t.Fatal(err)
			}
			if _, err := artifacts.read(directory, ref); err == nil || !strings.Contains(err.Error(), "memorySizeBytes") {
				t.Fatalf("record validation: %v", err)
			}
		})
	}
}

func TestCheckpointArtifactRefusesUploadOwnershipChanges(t *testing.T) {
	artifacts := Artifacts{Root: t.TempDir()}
	record := mustExport(t, artifacts, reference(), captureBytes(t.Name()))
	record.ArcPath = "gs://other/override"
	store := &transferStore{}
	if _, err := artifacts.Upload(context.Background(), record, store); err == nil {
		t.Fatal("object key was changed")
	}
	if err := artifacts.Acknowledge(context.Background(), record); err == nil {
		t.Fatal("wrong-owner cleanup succeeded")
	}
	if len(store.uploaded) != 0 {
		t.Fatal("wrong owner reached upload store")
	}
}
