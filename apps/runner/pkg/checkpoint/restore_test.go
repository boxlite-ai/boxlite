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
	"testing"
	"time"

	"github.com/google/uuid"
	"go.opentelemetry.io/otel"
	"go.opentelemetry.io/otel/codes"
	sdktrace "go.opentelemetry.io/otel/sdk/trace"
	"go.opentelemetry.io/otel/sdk/trace/tracetest"
)

type recoveryCandidate struct {
	*NativeBox
	key string
}

type recoveryNative struct {
	mu            sync.Mutex
	current       *NativeBox
	importErr     error
	commitThenErr bool
	importState   string
	removes       int
	imports       int
	candidates    map[string]*recoveryCandidate
	operations    Operations
	target        string
	entered       chan struct{}
	resume        chan struct{}
	importPath    string
	downloadPath  string
	env           map[string]string
}

func (n *recoveryNative) Lookup(_ context.Context, target, key string) (*NativeBox, error) {
	n.mu.Lock()
	defer n.mu.Unlock()
	id, err := n.operations.Resolve(target)
	if err != nil {
		return nil, err
	}
	for name, candidate := range n.candidates {
		if id == name || id == candidate.ID {
			if key != "" && (id != name || key != candidate.key) {
				return nil, fmt.Errorf("cannot verify checkpoint candidate %s for this restore", candidate.ID)
			}
			copy := *candidate.NativeBox
			return &copy, nil
		}
	}
	if n.current != nil && (id == n.target || id == n.current.ID) {
		copy := *n.current
		return &copy, nil
	}
	return nil, nil
}

func (n *recoveryNative) Remove(_ context.Context, id string) error {
	n.mu.Lock()
	defer n.mu.Unlock()
	if n.current == nil || n.current.ID != id {
		return errors.New("wrong predecessor removed")
	}
	n.removes++
	n.current = nil
	published, err := n.operations.Resolve(n.target)
	if err != nil {
		return err
	}
	for name, candidate := range n.candidates {
		if candidate.ID == id {
			delete(n.candidates, name)
		} else if candidate.ID == published {
			n.current = candidate.NativeBox
		}
	}
	return nil
}

func (n *recoveryNative) Import(ctx context.Context, source *DownloadedArchive, env map[string]string, name string) (string, error) {
	path := source.Path
	n.mu.Lock()
	n.imports++
	n.importPath, n.downloadPath, n.env = path, path, env
	entered, resume := n.entered, n.resume
	n.mu.Unlock()
	if entered != nil {
		close(entered)
		select {
		case <-resume:
		case <-ctx.Done():
			return "", ctx.Err()
		}
	}
	if _, err := os.ReadFile(path); err != nil {
		return "", fmt.Errorf("import lost its archive: %w", err)
	}
	n.mu.Lock()
	defer n.mu.Unlock()
	if n.importErr != nil && !n.commitThenErr {
		return "", n.importErr
	}
	state := n.importState
	if state == "" {
		state = "stopped"
	}
	candidate := &NativeBox{ID: uuid.NewString(), State: state}
	n.candidates[name] = &recoveryCandidate{NativeBox: candidate, key: source.RestoreKey}
	if n.current == nil {
		n.current = candidate
	}
	return candidate.ID, n.importErr
}

func recoveryHarness(t *testing.T) (Restorer, RestoreRequest, *recoveryNative, *downloadStore) {
	t.Helper()
	artifacts, artifact, store := uploaded(t)
	native := &recoveryNative{current: &NativeBox{ID: uuid.NewString(), State: "stopped"}, candidates: make(map[string]*recoveryCandidate)}
	target := uuid.NewString()
	request := RestoreRequest{
		OperationID: uuid.NewString(), Sequence: 1, Target: target, Mode: "recover", Archive: artifact,
		PlatformEnv: map[string]string{"BOXLITE_BOX_ID": target},
	}
	operations := Operations{Root: filepath.Join(t.TempDir(), "operations")}
	native.operations, native.target = operations, target
	return Restorer{Operations: operations, Artifacts: artifacts, Store: store, Backend: native}, request, native, store
}

func TestCheckpointRestoreKindValidation(t *testing.T) {
	_, request, _, _ := recoveryHarness(t)
	zero, negative := int64(0), int64(-1)
	for _, tc := range []struct {
		kind, archiveKind string
		size              *int64
		valid             bool
	}{
		{"", "", nil, true},
		{KindDisk, "", nil, true},
		{KindFull, KindFull, &zero, true},
		{"", KindFull, &zero, true},
		{"invalid", "", nil, false},
		{"", "invalid", nil, false},
		{KindDisk, KindFull, &zero, false},
		{KindFull, KindDisk, nil, false},
		{KindFull, "", nil, false},
		{KindFull, KindFull, nil, false},
		{KindFull, KindFull, &negative, false},
		{"", KindDisk, &zero, false},
	} {
		request.Kind, request.Archive.Kind, request.Archive.MemorySizeBytes = tc.kind, tc.archiveKind, tc.size
		if err := request.validate(); (err == nil) != tc.valid {
			t.Errorf("validate(%+v): %v", tc, err)
		}
	}
}

func TestCheckpointRestoreRejectsConfiguredCandidateAndPredecessor(t *testing.T) {
	t.Run("candidate after lost receipt", func(t *testing.T) {
		r, request, native, _ := recoveryHarness(t)
		predecessor := native.current.ID
		native.importState, native.commitThenErr = "configured", true
		native.importErr = errors.New("lost import receipt")
		if _, err := r.Restore(t.Context(), request, uuid.NewString()); !errors.Is(err, native.importErr) {
			t.Fatalf("expected first attempt to lose the import receipt, got %v", err)
		}
		if _, err := r.Restore(t.Context(), request, uuid.NewString()); err == nil || err.Error() != "checkpoint import returned an invalid native identity" {
			t.Fatalf("expected retry to reject the configured candidate, got %v", err)
		}
		published, err := r.Operations.Resolve(request.Target)
		if err != nil || published != request.Target {
			t.Fatalf("retry changed the public mapping: %q, %v", published, err)
		}
		if native.imports != 1 || native.removes != 0 || native.current == nil || native.current.ID != predecessor {
			t.Fatal("retry reimported the candidate or removed the predecessor")
		}
	})
	t.Run("recovery predecessor", func(t *testing.T) {
		r, request, native, _ := recoveryHarness(t)
		predecessor := native.current
		predecessor.State = "configured"
		if _, err := r.Restore(t.Context(), request, uuid.NewString()); err == nil || err.Error() != "checkpoint recovery requires a stopped or failed target" {
			t.Fatalf("expected recovery to reject the configured predecessor, got %v", err)
		}
		if native.imports != 0 || native.removes != 0 || native.current != predecessor {
			t.Fatal("recovery imported a candidate or removed the predecessor")
		}
	})
}

func TestCheckpointRestoreRetryNormalizesDiskKinds(t *testing.T) {
	for _, tc := range []struct {
		name, firstKind, retryKind string
	}{
		{"legacy to explicit disk", "", KindDisk},
		{"explicit disk to legacy", KindDisk, ""},
		{"disk to full", KindDisk, KindFull},
	} {
		t.Run(tc.name, func(t *testing.T) {
			r, request, native, _ := recoveryHarness(t)
			request.Kind, request.Archive.Kind = tc.firstKind, tc.firstKind
			first, err := r.Restore(t.Context(), request, uuid.NewString())
			if err != nil {
				t.Fatal(err)
			}
			retry := request
			retry.Kind, retry.Archive.Kind = tc.retryKind, tc.retryKind
			if tc.retryKind == KindFull {
				zero := int64(0)
				retry.Archive.MemorySizeBytes = &zero
			}
			got, err := r.Restore(t.Context(), retry, uuid.NewString())
			if tc.retryKind == KindFull {
				if err == nil || err.Error() != "checkpoint operation changed or was invalidated" {
					t.Fatalf("retry changing disk to full: got %+v, %v", got, err)
				}
			} else if err != nil || got != first {
				t.Fatalf("retry: got %+v, %v; want original result %+v", got, err, first)
			}
			if native.imports != 1 || native.removes != 1 {
				t.Fatalf("retry repeated native work: %d imports, %d removals", native.imports, native.removes)
			}
		})
	}
}

func TestCheckpointRestoreFullRetryComparesMemorySizeByValue(t *testing.T) {
	r, request, native, _ := recoveryHarness(t)
	size := int64(4096)
	request.Kind, request.Archive.Kind, request.Archive.MemorySizeBytes = KindFull, KindFull, &size
	native.importErr = errors.New("transient import failure")
	if _, err := r.Restore(t.Context(), request, uuid.NewString()); err == nil {
		t.Fatal("expected transient import failure")
	}
	retry := request
	sameSize := int64(4096)
	retry.Archive.MemorySizeBytes = &sameSize
	native.importErr = nil
	if _, err := r.Restore(t.Context(), retry, uuid.NewString()); err != nil {
		t.Fatalf("full checkpoint retry with equal memorySizeBytes failed: %v", err)
	}
}

func TestCheckpointRestoreImportFailurePreservesPredecessor(t *testing.T) {
	r, request, native, _ := recoveryHarness(t)
	predecessor := native.current.ID
	native.importErr = errors.New("native import failed")
	if _, err := r.Restore(t.Context(), request, uuid.NewString()); err == nil {
		t.Fatal("import failure was hidden")
	}
	if native.current == nil || native.current.ID != predecessor || native.removes != 0 {
		t.Fatal("import failure removed the predecessor")
	}
}

func TestCheckpointRestoreImportFailureAllowsOriginalLifecycleAndRetry(t *testing.T) {
	r, request, native, _ := recoveryHarness(t)
	native.importErr = errors.New("native import is unavailable")
	predecessor := native.current.ID
	if _, err := r.Restore(context.Background(), request, uuid.NewString()); err == nil {
		t.Fatal("import failure allowed replacement")
	}
	if native.current.ID != predecessor || native.removes != 0 || native.imports != 1 {
		t.Fatal("import failure changed the target")
	}
	lease, err := r.Operations.Lock(context.Background(), request.Target)
	if err != nil {
		t.Fatal(err)
	}
	if err := lease.CheckIdle(); err != nil {
		t.Fatalf("non-destructive import failure blocked ordinary start: %v", err)
	}
	lease.Close()
	native.importErr = nil
	completed, err := r.Restore(context.Background(), request, uuid.NewString())
	if err != nil {
		t.Fatal(err)
	}
	if completed.NativeID == predecessor || completed.NativeID != native.current.ID || native.removes != 1 || native.imports != 2 {
		t.Fatalf("replacement result/counters: %#v %#v", completed, native)
	}
	if native.env["BOXLITE_BOX_ID"] != request.Target {
		t.Fatal("target identity did not reach preparation")
	}
	for _, path := range []string{native.downloadPath, native.importPath} {
		if _, err := os.Stat(path); !errors.Is(err, os.ErrNotExist) {
			t.Fatalf("completed attempt leaked temporary archive %s: %v", path, err)
		}
	}
}

func TestCheckpointLockTrace(t *testing.T) {
	recorder := tracetest.NewSpanRecorder()
	provider := sdktrace.NewTracerProvider(sdktrace.WithSpanProcessor(recorder))
	defer provider.Shutdown(t.Context())
	defer otel.SetTracerProvider(otel.GetTracerProvider())
	otel.SetTracerProvider(provider)
	ctx, parent := provider.Tracer("test").Start(t.Context(), "prepare")
	defer parent.End()
	operations := Operations{Root: filepath.Join(t.TempDir(), "operations")}
	lease, err := operations.Lock(ctx, "box")
	if err != nil {
		t.Fatal(err)
	}
	defer lease.Close()
	if len(recorder.Ended()) != 0 {
		t.Fatal("uncontended lock emitted a wait")
	}
	// Let two nonblocking attempts fail before cancelling on the next check.
	cancelCtx, cancel := context.WithCancel(ctx)
	defer cancel()
	waiter := &admissionContext{Context: cancelCtx, cancel: cancel}
	waiter.checks.Store(4)
	if _, err := operations.Lock(waiter, "box"); !errors.Is(err, context.Canceled) {
		t.Fatalf("waiting for target lease: %v", err)
	}
	spans := recorder.Ended()
	if len(spans) != 1 || spans[0].Name() != "box.checkpoint_lock" ||
		spans[0].Parent().SpanID() != parent.SpanContext().SpanID() || spans[0].Status().Code != codes.Error {
		t.Fatal("expected one failed lock wait under prepare")
	}
	// Release the first lease just before the third attempt.
	retry, stop := context.WithTimeout(ctx, 2*time.Second)
	defer stop()
	release := &admissionContext{Context: retry, cancel: func() {
		if err := lease.Close(); err != nil {
			t.Fatal(err)
		}
	}}
	release.checks.Store(4)
	acquired, err := operations.Lock(release, "box")
	if err != nil {
		t.Fatal(err)
	}
	defer acquired.Close()
	spans = recorder.Ended()
	if len(spans) != 2 || spans[1].Name() != "box.checkpoint_lock" ||
		spans[1].Parent().SpanID() != parent.SpanContext().SpanID() || spans[1].Status().Code == codes.Error {
		t.Fatal("expected one successful wait across all attempts")
	}
}

func TestCheckpointRestoreTrace(t *testing.T) {
	for _, damage := range []string{"", "corrupt"} {
		t.Run("archive-"+damage, func(t *testing.T) {
			recorder := tracetest.NewSpanRecorder()
			provider := sdktrace.NewTracerProvider(sdktrace.WithSpanProcessor(recorder))
			defer provider.Shutdown(t.Context())
			defer otel.SetTracerProvider(otel.GetTracerProvider())
			otel.SetTracerProvider(provider)
			r, request, _, store := recoveryHarness(t)
			store.damage = damage
			ctx, parent := provider.Tracer("test").Start(t.Context(), "restore")
			defer parent.End()
			_, err := r.Restore(ctx, request, uuid.NewString())
			want := []string{"box.checkpoint_download", "box.checkpoint_checksum"}
			if damage == "" {
				want = append(want, "box.checkpoint_import")
			}
			if (err != nil) != (damage != "") || len(recorder.Ended()) != len(want) {
				t.Fatalf("error=%v, got %d stages, want %v", err, len(recorder.Ended()), want)
			}
			for i, s := range recorder.Ended() {
				if s.Name() != want[i] || s.Parent().SpanID() != parent.SpanContext().SpanID() ||
					(s.Status().Code == codes.Error) != (damage != "" && i == 1) {
					t.Fatalf("stage %d: %s %v", i, s.Name(), s.Status())
				}
			}
		})
	}
}

func TestCheckpointRestoreRejectsSameLengthCorruptionBeforeNativePreparation(t *testing.T) {
	r, request, native, store := recoveryHarness(t)
	store.damage = "corrupt"
	predecessor := native.current.ID
	if _, err := r.Restore(t.Context(), request, uuid.NewString()); err == nil || !strings.Contains(err.Error(), "SHA-256") {
		t.Fatalf("corrupted download reached native restore: %v", err)
	}
	if native.removes != 0 || native.imports != 0 || native.current.ID != predecessor {
		t.Fatal("cloud integrity failure changed native state")
	}
}

func TestCheckpointRestoreRetainsLateNativeSuccessAfterCallerCancellation(t *testing.T) {
	r, request, native, store := recoveryHarness(t)
	native.entered, native.resume = make(chan struct{}), make(chan struct{})
	var release sync.Once
	defer release.Do(func() { close(native.resume) })
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	done := make(chan error, 1)
	go func() {
		_, err := r.Restore(ctx, request, uuid.NewString())
		done <- err
	}()
	select {
	case <-native.entered:
	case <-time.After(5 * time.Second):
		t.Fatal("native import was not reached")
	}
	cancel()
	select {
	case err := <-done:
		if !errors.Is(err, context.Canceled) {
			t.Fatalf("cancelled waiter: %v", err)
		}
	case <-time.After(5 * time.Second):
		t.Fatal("cancelled caller remained blocked")
	}
	// Cancellation occurred before the native result. The accepted worker
	// still holds the target lease and both actual staging files.
	contender, stop := context.WithTimeout(context.Background(), 100*time.Millisecond)
	defer stop()
	if lease, err := r.Operations.Lock(contender, request.Target); err == nil {
		lease.Close()
		t.Fatal("caller cancellation released native operation ownership")
	} else if !errors.Is(err, context.DeadlineExceeded) {
		t.Fatal(err)
	}
	for _, path := range []string{native.downloadPath, native.importPath} {
		if _, err := os.Stat(path); err != nil {
			t.Fatalf("native operation lost %s: %v", path, err)
		}
	}
	release.Do(func() { close(native.resume) })
	joined, stopJoin := context.WithTimeout(context.Background(), 5*time.Second)
	defer stopJoin()
	lease, err := r.Operations.Lock(joined, request.Target)
	if err != nil {
		t.Fatal(err)
	}
	record, err := lease.read()
	lease.Close()
	if err != nil || record == nil || record.Stage != "accepted" {
		t.Fatalf("late native completion was not recorded: %#v %v", record, err)
	}
	current, err := native.Lookup(context.Background(), request.Target, "")
	if err != nil || current == nil || current.ID != record.AcceptedID {
		t.Fatalf("accepted child did not survive cancellation: %#v %v", current, err)
	}
	// A replay after restart must not need the object store or import again,
	// even after the already accepted box has subsequently been started.
	native.mu.Lock()
	native.current.State = "running"
	native.mu.Unlock()
	store.mu.Lock()
	delete(store.uploaded, request.Archive.ArcPath)
	store.mu.Unlock()
	r.Operations = Operations{Root: r.Operations.Root}
	result, err := r.Restore(context.Background(), request, uuid.NewString())
	if err != nil || result.NativeID != current.ID || native.imports != 1 || native.removes != 1 {
		t.Fatalf("late success replay: %#v %v", result, err)
	}
}

func TestCheckpointRestoreResumesPredecessorCleanupWithoutImportingAgain(t *testing.T) {
	r, request, native, store := recoveryHarness(t)
	predecessor := native.current.ID
	r.Backend = restoreBoundaryBackend{recoveryNative: native, removeErr: errors.New("cleanup failed")}
	if _, err := r.Restore(t.Context(), request, uuid.NewString()); err == nil {
		t.Fatal("cleanup failure was hidden")
	}
	published, err := native.Lookup(t.Context(), request.Target, "")
	if err != nil || published == nil || published.ID == predecessor || native.current.ID != predecessor {
		t.Fatalf("candidate was not published before cleanup: %#v %v", published, err)
	}
	store.mu.Lock()
	delete(store.uploaded, request.Archive.ArcPath)
	store.mu.Unlock()
	r.Backend = native
	result, err := r.Restore(t.Context(), request, uuid.NewString())
	if err != nil || result.NativeID != published.ID || native.removes != 1 || native.imports != 1 {
		t.Fatalf("cleanup retry imported again: %#v %v", result, err)
	}
}

func TestCheckpointRestoreAdoptsNativeCommittedBeforeReceipt(t *testing.T) {
	r, request, native, store := recoveryHarness(t)
	native.importErr, native.commitThenErr = errors.New("native result was lost"), true
	if _, err := r.Restore(context.Background(), request, uuid.NewString()); err == nil {
		t.Fatal("missing native result should leave a retryable operation")
	}
	accepted := native.candidates["checkpoint-"+request.OperationID].ID
	store.mu.Lock()
	delete(store.uploaded, request.Archive.ArcPath)
	store.mu.Unlock()
	r.Operations = Operations{Root: r.Operations.Root}
	result, err := r.Restore(context.Background(), request, uuid.NewString())
	if err != nil || result.NativeID != accepted || native.removes != 1 || native.imports != 1 {
		t.Fatalf("native acceptance was not reconciled: %#v %v", result, err)
	}
}

func TestCheckpointRestoreFencesInvalidatedAndOlderOperations(t *testing.T) {
	r, request, native, _ := recoveryHarness(t)
	if _, err := r.Restore(context.Background(), request, uuid.NewString()); err != nil {
		t.Fatal(err)
	}
	lease, err := r.Operations.Lock(context.Background(), request.Target)
	if err != nil {
		t.Fatal(err)
	}
	if err := lease.Invalidate(); err != nil {
		t.Fatal(err)
	}
	lease.Close()
	if _, err := r.Restore(context.Background(), request, uuid.NewString()); err == nil {
		t.Fatal("invalidated checkpoint operation was replayed")
	}
	next := request
	next.OperationID, next.Sequence = uuid.NewString(), 2
	if _, err := r.Restore(context.Background(), next, uuid.NewString()); err != nil {
		t.Fatal(err)
	}
	accepted := native.current.ID
	if _, err := r.Restore(context.Background(), request, uuid.NewString()); err == nil {
		t.Fatal("old sequence replaced a newer checkpoint result")
	}
	if native.current.ID != accepted || native.removes != 2 || native.imports != 2 {
		t.Fatal("stale operation had a native effect")
	}
}

func TestCheckpointDeletedTargetRejectsLateDeliveryEvenBeforeItsFirstImport(t *testing.T) {
	for _, delivered := range []bool{false, true} {
		t.Run(fmt.Sprint(delivered), func(t *testing.T) {
			r, request, native, _ := recoveryHarness(t)
			request.Mode, native.current = "create", nil
			if delivered {
				if _, err := r.Restore(context.Background(), request, uuid.NewString()); err != nil {
					t.Fatal(err)
				}
			}
			lease, err := r.Operations.Lock(context.Background(), request.Target)
			if err != nil {
				t.Fatal(err)
			}
			if err := lease.Retire(); err != nil {
				t.Fatal(err)
			}
			lease.Close()
			native.current = nil
			before := native.imports
			for _, sequence := range []int64{request.Sequence, request.Sequence + 1} {
				request.Sequence = sequence
				if _, err := r.Restore(context.Background(), request, uuid.NewString()); err == nil {
					t.Fatal("deleted public Box ID accepted a late checkpoint create")
				}
			}
			if native.current != nil || native.imports != before {
				t.Fatal("late delivery recreated a deleted Box")
			}
		})
	}
}

func TestCheckpointRestoreCreateAndInputBoundaries(t *testing.T) {
	for _, scenario := range []string{"create", "existing create", "running recovery", "live stopped target", "changed archive", "wrong identity"} {
		t.Run(scenario, func(t *testing.T) {
			r, request, native, _ := recoveryHarness(t)
			switch scenario {
			case "create":
				request.Mode, native.current = "create", nil
			case "existing create":
				request.Mode = "create"
			case "running recovery":
				native.current.State = "running"
			case "live stopped target":
				native.current.PID = 1
			case "changed archive":
				request.Archive.SHA256 = "bad"
			case "wrong identity":
				request.PlatformEnv["BOXLITE_BOX_ID"] = "source"
			}
			result, err := r.Restore(context.Background(), request, uuid.NewString())
			if scenario == "create" {
				if err != nil || native.current == nil || result.NativeID != native.current.ID || native.removes != 0 || native.imports != 1 {
					t.Fatalf("checkpoint create: %#v %v", result, err)
				}
			} else if err == nil || native.removes != 0 || native.imports != 0 {
				t.Fatalf("invalid replacement had an effect: %#v %v", result, err)
			}
		})
	}
}

func TestCheckpointRejectsCandidateFromAnotherSequence(t *testing.T) {
	r, request, native, store := recoveryHarness(t)
	original := native.current
	native.importErr, native.commitThenErr = errors.New("native reply lost"), true
	if _, err := r.Restore(t.Context(), request, uuid.NewString()); !errors.Is(err, native.importErr) {
		t.Fatalf("expected interrupted import: %v", err)
	}
	// The same native store is visible after the Runner loses its journal.
	r.Operations = Operations{Root: filepath.Join(t.TempDir(), "operations")}
	native.operations = r.Operations
	request.Sequence++
	if _, err := r.Restore(t.Context(), request, uuid.NewString()); err == nil || !strings.Contains(err.Error(), "cannot verify checkpoint candidate") {
		t.Fatalf("expected a restore key conflict, got %v", err)
	}
	if native.current != original || native.removes != 0 || native.imports != 1 || store.calls.Load() != 1 {
		t.Fatal("retry changed the predecessor or repeated the transfer")
	}
}

func TestCheckpointRejectsCandidateBeforeImport(t *testing.T) {
	r, request, native, store := recoveryHarness(t)
	original := native.current
	native.candidates[request.CandidateName()] = &recoveryCandidate{
		NativeBox: &NativeBox{ID: uuid.NewString(), State: "stopped"},
		key:       request.RestoreKey(),
	}
	_, err := r.Restore(t.Context(), request, uuid.NewString())
	if err == nil || !strings.Contains(err.Error(), "before import") {
		t.Fatalf("accepted a candidate without a recorded import: %v", err)
	}
	if native.current != original || native.removes != 0 || native.imports != 0 || store.calls.Load() != 0 {
		t.Fatal("unexpected transfer or replacement on candidate conflict")
	}
}

func TestMigrationCancellationPreservesPublishedDiskAndRejectsConflictingDelivery(t *testing.T) {
	restorer, req, native, _ := recoveryHarness(t)
	native.current = nil
	req.Mode, req.OperationID = "create", req.Archive.CheckpointID
	accepted, err := restorer.Restore(t.Context(), req, uuid.NewString())
	if err != nil {
		t.Fatal(err)
	}
	lease, err := restorer.Operations.Lock(t.Context(), req.Target)
	if err != nil {
		t.Fatal(err)
	}
	defer lease.Close()

	for _, change := range []string{"sequence", "mode", "operation", "collision"} {
		invalid := req
		switch change {
		case "sequence":
			invalid.Sequence = 0
		case "mode":
			invalid.Mode = "recover"
		case "operation":
			invalid.OperationID = uuid.NewString()
		case "collision":
			invalid.OperationID = uuid.NewString()
			invalid.Archive.CheckpointID = invalid.OperationID
		}
		if _, err := lease.CancelMigration(invalid, nil); err == nil {
			t.Fatalf("accepted invalid cancellation: %s", change)
		}
	}
	next := req
	next.Sequence++
	next.OperationID = uuid.NewString()
	next.Archive.CheckpointID = next.OperationID
	for _, cancel := range []RestoreRequest{next, next, req} {
		if _, err := lease.CancelMigration(cancel, nil); err != nil {
			t.Fatal(err)
		}
		if id, err := restorer.Operations.Resolve(req.Target); err != nil || id != accepted.NativeID {
			t.Fatalf("cancellation lost the published disk: %s %v", id, err)
		}
	}
	if err := os.WriteFile(lease.path, []byte("corrupt"), 0600); err != nil {
		t.Fatal(err)
	}
	if _, err := lease.CancelMigration(next, nil); err == nil {
		t.Fatal("cancellation replaced a corrupt journal")
	}
	if err := lease.FinishMigrationRollback(req); err == nil {
		t.Fatal("rollback completion ignored a corrupt journal")
	}
}

func TestMigrationRollbackFencesDelayedCreateBeforeItReachesTheRunner(t *testing.T) {
	restorer, req, native, _ := recoveryHarness(t)
	native.current = nil
	req.Mode = "create"
	req.OperationID = req.Archive.CheckpointID
	lease, err := restorer.Operations.Lock(t.Context(), req.Target)
	if err != nil {
		t.Fatal(err)
	}
	_, err = lease.CancelMigration(req, nil)
	lease.Close()
	if err != nil {
		t.Fatal(err)
	}
	if _, err := restorer.Restore(t.Context(), req, uuid.NewString()); err == nil || native.imports != 0 {
		t.Fatalf("cancelled import reached runtime: %v", err)
	}
	next := req
	next.Sequence++
	next.OperationID = uuid.NewString()
	result, err := restorer.Restore(t.Context(), next, uuid.NewString())
	if err != nil {
		t.Fatal(err)
	}
	lease, err = restorer.Operations.Lock(t.Context(), req.Target)
	if err != nil {
		t.Fatal(err)
	}
	_, err = lease.CancelMigration(req, nil)
	lease.Close()
	if err != nil {
		t.Fatal(err)
	}
	if got, err := restorer.Operations.Resolve(req.Target); err != nil || got != result.NativeID {
		t.Fatalf("late rollback unbound newer disk: %s %v", got, err)
	}
}
