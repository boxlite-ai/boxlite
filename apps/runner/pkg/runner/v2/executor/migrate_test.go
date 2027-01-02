/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

package executor

import (
	"context"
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
	"sync"
	"testing"

	apiclient "github.com/boxlite-ai/boxlite/libs/api-client-go"
	"github.com/boxlite-ai/runner/pkg/api/dto"
	"github.com/boxlite-ai/runner/pkg/checkpoint"
	"github.com/boxlite-ai/runner/pkg/models"
	"github.com/boxlite-ai/runner/pkg/storage"
	"github.com/google/uuid"
)

const (
	testBoxId = "box-1"
	testJobId = "job-1"
)

// --- fakes -------------------------------------------------------------------

// callLog records the order in which the backend and the object store were
// used, so a test can assert the sequence a job is required to follow.
type callLog struct {
	mu      sync.Mutex
	entries []string
}

func (c *callLog) record(format string, args ...any) {
	c.mu.Lock()
	defer c.mu.Unlock()
	c.entries = append(c.entries, fmt.Sprintf(format, args...))
}

func (c *callLog) snapshot() []string {
	c.mu.Lock()
	defer c.mu.Unlock()
	return append([]string(nil), c.entries...)
}

// fakeBackend stands in for the boxlite runtime. Every method the migration
// jobs must not touch fails loudly rather than returning a zero value.
type fakeBackend struct {
	calls *callLog

	exportedArchiveName string
	exportErr           error

	importErr error
	// archivePresentOnImport records whether the downloaded archive was on disk
	// at the moment the import ran — the import is worthless without it.
	archivePresentOnImport bool

	destroyErr error
}

func (f *fakeBackend) ExportBox(_ context.Context, boxId, destDir string) (string, error) {
	f.calls.record("export:%s", boxId)
	if f.exportErr != nil {
		return "", f.exportErr
	}

	archivePath := filepath.Join(destDir, f.exportedArchiveName)
	if err := os.WriteFile(archivePath, []byte("archive"), 0600); err != nil {
		return "", err
	}
	return archivePath, nil
}

func (f *fakeBackend) ImportBox(_ context.Context, boxId, archivePath string) error {
	f.calls.record("import:%s", boxId)
	_, statErr := os.Stat(archivePath)
	f.archivePresentOnImport = statErr == nil
	return f.importErr
}

func (f *fakeBackend) Create(context.Context, dto.CreateBoxDTO) (string, string, error) {
	return "", "", fmt.Errorf("Create must not be called by a migration job")
}

func (f *fakeBackend) Start(context.Context, string, dto.StartBoxOptions) (string, error) {
	return "", fmt.Errorf("Start must not be called by a migration job")
}

func (f *fakeBackend) Stop(context.Context, string, bool) error {
	return fmt.Errorf("Stop must not be called by a migration job")
}

func (f *fakeBackend) Destroy(_ context.Context, boxId string) error {
	f.calls.record("destroy:%s", boxId)
	return f.destroyErr
}

func (f *fakeBackend) RecoverBox(context.Context, string, dto.RecoverBoxDTO) error {
	return fmt.Errorf("RecoverBox must not be called by a migration job")
}

func (f *fakeBackend) UpdateNetworkSettings(context.Context, string, dto.UpdateNetworkSettingsDTO) error {
	return fmt.Errorf("UpdateNetworkSettings must not be called by a migration job")
}

func (f *fakeBackend) GetBoxInfo(context.Context, string) (models.BoxInfo, error) {
	return models.BoxInfo{}, fmt.Errorf("GetBoxInfo must not be called by a migration job")
}

func (f *fakeBackend) Ping(context.Context) error {
	return fmt.Errorf("Ping must not be called by a migration job")
}

// fakeArchiveStore records transfers without contacting cloud storage.
type fakeArchiveStore struct {
	calls *callLog

	uploadErr   error
	onUpload    func()
	downloadErr error
	removeErr   error

	uploadedKey   string
	uploadedBytes []byte
	downloadedKey string
	removedKeys   []string
}

func (f *fakeArchiveStore) Upload(_ context.Context, key, localPath string) error {
	f.calls.record("upload:%s", key)
	if f.onUpload != nil {
		f.onUpload()
	}
	if f.uploadErr != nil {
		return f.uploadErr
	}

	content, err := os.ReadFile(localPath)
	if err != nil {
		return err
	}
	f.uploadedKey = key
	f.uploadedBytes = content
	return nil
}

func (f *fakeArchiveStore) Download(_ context.Context, key, localPath string) error {
	f.calls.record("download:%s", key)
	if f.downloadErr != nil {
		return f.downloadErr
	}

	f.downloadedKey = key
	return os.WriteFile(localPath, []byte("archive"), 0600)
}

func (f *fakeArchiveStore) Remove(_ context.Context, key string) error {
	f.calls.record("remove:%s", key)
	if f.removeErr != nil {
		return f.removeErr
	}

	f.removedKeys = append(f.removedKeys, key)
	return nil
}

// --- harness -----------------------------------------------------------------

// reportedStatus is what the runner POSTed to /jobs/{jobId}/status.
type reportedStatus struct {
	method string
	path   string
	body   apiclient.UpdateJobStatus
}

type harness struct {
	executor      *Executor
	stopReporting context.CancelFunc
	backend       *fakeBackend
	store         *fakeArchiveStore
	calls         *callLog
	workDir       string

	mu           sync.Mutex
	reported     []reportedStatus
	reportStatus int
	// reportHook, when set, runs in the status handler after a report is
	// recorded; tests hold a report in flight through it.
	reportHook func()
}

func newHarness(t *testing.T, configure func(*harness)) *harness {
	t.Helper()

	calls := &callLog{}
	reportCtx, stopReporting := context.WithCancel(t.Context())
	t.Cleanup(stopReporting)
	h := &harness{
		stopReporting: stopReporting,
		backend:       &fakeBackend{calls: calls, exportedArchiveName: testBoxId + ".boxlite"},
		store:         &fakeArchiveStore{calls: calls},
		calls:         calls,
		workDir:       t.TempDir(),
	}
	if configure != nil {
		configure(h)
	}

	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		var body apiclient.UpdateJobStatus
		if err := json.NewDecoder(r.Body).Decode(&body); err != nil {
			t.Errorf("status callback body is not UpdateJobStatus JSON: %v", err)
		}

		h.mu.Lock()
		h.reported = append(h.reported, reportedStatus{method: r.Method, path: r.URL.Path, body: body})
		reportStatus := h.reportStatus
		reportHook := h.reportHook
		h.mu.Unlock()
		if reportHook != nil {
			reportHook()
		}
		if reportStatus >= http.StatusBadRequest {
			w.WriteHeader(reportStatus)
			return
		}

		// The status endpoint returns the persisted job.
		id := strings.TrimSuffix(strings.TrimPrefix(r.URL.Path, "/jobs/"), "/status")
		w.Header().Set("Content-Type", "application/json")
		w.WriteHeader(http.StatusOK)
		_, _ = fmt.Fprintf(w, `{"id":%q,"type":"EXPORT_BOX","status":%q,"resourceType":"BACKUP","resourceId":%q,"createdAt":"2026-01-01T00:00:00Z"}`,
			id, body.Status, testBoxId)
	}))
	t.Cleanup(server.Close)

	clientConfig := apiclient.NewConfiguration()
	clientConfig.Servers = apiclient.ServerConfigurations{{URL: server.URL}}

	h.executor = &Executor{
		reportCtx:         reportCtx,
		log:               slog.New(slog.NewTextHandler(io.Discard, nil)),
		client:            apiclient.NewAPIClient(clientConfig),
		backend:           h.backend,
		checkpointWorkDir: filepath.Join(h.workDir, "checkpoints"),
	}
	// Assigned only when set, so a test that drops the store leaves the executor
	// holding a nil interface rather than a typed nil the guard would miss.
	if h.store != nil {
		h.executor.archiveStore = h.store
	}

	return h
}

func (h *harness) lastReport(t *testing.T) reportedStatus {
	t.Helper()

	h.mu.Lock()
	defer h.mu.Unlock()

	if len(h.reported) != 1 {
		t.Fatalf("expected exactly one status callback, got %d", len(h.reported))
	}
	return h.reported[0]
}

func assertCompleted(t *testing.T, report reportedStatus) {
	t.Helper()

	if report.method != http.MethodPost || report.path != "/jobs/"+testJobId+"/status" {
		t.Fatalf("status callback = %s %s, want POST /jobs/%s/status", report.method, report.path, testJobId)
	}
	if report.body.Status != apiclient.JOBSTATUS_COMPLETED {
		t.Fatalf("status = %s (error %v), want COMPLETED", report.body.Status, report.body.ErrorMessage)
	}
}

func (b *checkpointBackend) CancelMigration(_ context.Context, req checkpoint.RestoreRequest) error {
	b.calls.record("cancel:%s", req.OperationID)
	return nil
}

func (b *checkpointBackend) ReleaseMigrationSource(_ context.Context, ref checkpoint.Reference) error {
	b.calls.record("release:%s:%s:%s", ref.SourceBoxID, ref.CheckpointID, ref.ExportJobID)
	return nil
}

func (b *checkpointBackend) CheckMigrationSource(_ context.Context, archive checkpoint.Artifact) error {
	b.calls.record("check:%s:%s:%s", archive.SourceNativeID, archive.CheckpointID, archive.ExportJobID)
	return b.guardErr
}

func (b *checkpointBackend) DiscardMigrationSource(_ context.Context, ref checkpoint.Reference, native string) error {
	b.calls.record("discard:%s:%s:%s", ref.SourceBoxID, native, ref.MigrationKey())
	return nil
}

func migrationJob(t *testing.T, typ apiclient.JobType, payload any) *apiclient.Job {
	t.Helper()
	job := apiclient.NewJob(uuid.NewString(), typ, apiclient.JOBSTATUS_IN_PROGRESS, "BACKUP", testBoxId, "2026-01-01T00:00:00Z")
	data, err := json.Marshal(payload)
	if err != nil {
		t.Fatal(err)
	}
	job.SetPayload(string(data))
	return job
}

func (b *checkpointBackend) ExportMigration(ctx context.Context, ref checkpoint.Reference, dir string, _ *checkpoint.MigrationBindings) (checkpoint.CaptureResult, error) {
	return b.ExportCheckpoint(ctx, ref.SourceBoxID, dir, checkpoint.KindDisk)
}

func TestMigrationReportRequiresMatchingJob(t *testing.T) {
	// The server replies 200 with a different job's terminal status.
	e, _, _ := newJobStatusExecutor(t, t.Context(), func(req *http.Request, _ int) (*http.Response, error) {
		return jobStatusResponse(req, http.StatusOK, "")
	})
	job := migrationJob(t, apiclient.JOBTYPE_EXPORT_BOX, checkpoint.Reference{CheckpointID: uuid.NewString()})
	if err := e.updateJobStatus(t.Context(), job, &jobResult{status: apiclient.JOBSTATUS_COMPLETED}); err == nil {
		t.Fatal("another job's terminal status acknowledged the migration export")
	}
}

func TestMigrationJobsUseOneSealedCaptureAndDiscardItsNativeDisk(t *testing.T) {
	h, b, _ := checkpointHarness(t)
	b.capture = func(ctx context.Context, id, directory, kind string) (checkpoint.CaptureResult, error) {
		path, err := b.fakeBackend.ExportBox(ctx, id, directory)
		return checkpoint.CaptureResult{ArchivePath: path, SourceNativeID: "source-native", PinnedImage: "example/app@sha256:" + strings.Repeat("b", 64)}, err
	}
	ref := checkpoint.Reference{CheckpointID: uuid.NewString(), ArcPath: "gs://bucket/migrations/one.boxlite", SourceBoxID: testBoxId, Kind: checkpoint.KindDisk}
	export := migrationJob(t, apiclient.JOBTYPE_EXPORT_BOX, ref)
	// A lost callback leaves the original capture available for the same job.
	h.reportStatus = http.StatusConflict
	h.executor.Execute(t.Context(), export)
	archive := capturedArtifact(t, h, export)
	h.mu.Lock()
	h.reportStatus = http.StatusOK
	h.reported = nil
	h.mu.Unlock()
	h.executor.Execute(t.Context(), export)
	if replay := capturedArtifact(t, h, export); replay != archive {
		t.Fatalf("replay changed the sealed capture: %+v", replay)
	}
	if archive.SourceNativeID != "source-native" || archive.SHA256 == "" || archive.SizeBytes != 7 || string(h.store.uploadedBytes) != "archive" {
		t.Fatalf("incomplete capture: %+v", archive)
	}
	local := filepath.Join(h.executor.checkpointWorkDir, archive.CheckpointID, export.Id, "archive.boxlite")
	if _, err := os.Stat(local); !errors.Is(err, os.ErrNotExist) {
		t.Errorf("local archive survived the API acknowledgement: %v", err)
	}
	if _, err := h.executor.exportBox(t.Context(), export); err == nil {
		t.Error("acknowledged capture could be uploaded again")
	}
	if strings.Count(strings.Join(h.calls.snapshot(), " "), "export:") != 1 {
		t.Fatal("replay captured the source twice")
	}
	discard := migrationJob(t, apiclient.JOBTYPE_DISCARD_EXPORTED_BOX, archive.Reference)
	h.store.removeErr = errors.New("remote storage unavailable")
	if _, err := h.executor.discardExportedBox(t.Context(), discard); err == nil || strings.Contains(strings.Join(h.calls.snapshot(), " "), "discard:") {
		t.Fatal("discard must wait for remote cleanup")
	}
	h.store.removeErr = nil
	h.executor.backend = h.backend
	if _, err := h.executor.discardExportedBox(t.Context(), discard); err == nil || !strings.Contains(err.Error(), "backend cannot discard") {
		t.Fatalf("discard without migration support: %v", err)
	}
	h.executor.backend = b
	if _, err := h.executor.discardExportedBox(t.Context(), discard); err != nil {
		t.Fatal(err)
	}
	if got := h.calls.snapshot(); got[len(got)-1] != "discard:"+testBoxId+":source-native:"+ref.CheckpointID+":"+export.Id {
		t.Fatal(got)
	}
	if _, err := h.executor.exportBox(t.Context(), export); err == nil {
		t.Fatal("retired export was redelivered")
	}
}

func TestMigrationImportPassesOriginalBoxAndOperationToCheckpointRestore(t *testing.T) {
	h, b, _ := checkpointHarness(t)
	id := uuid.NewString()
	req := checkpoint.RestoreRequest{OperationID: id, Sequence: 7, Target: testBoxId, Mode: "create", Archive: checkpoint.Artifact{Reference: checkpoint.Reference{CheckpointID: id, SourceBoxID: testBoxId, ArcPath: "gs://bucket/migrations/one.boxlite"}}}
	job := migrationJob(t, apiclient.JOBTYPE_IMPORT_BOX, req)
	b.restore = func(_ context.Context, r checkpoint.RestoreRequest, attempt string, _ checkpoint.Artifacts, _ storage.ArchiveStore) (checkpoint.RestoreResult, error) {
		if r.Target != testBoxId || r.OperationID != id || attempt != job.Id || r.Sequence != 7 {
			t.Fatalf("unexpected request %+v", r)
		}
		return checkpoint.RestoreResult{OperationID: r.OperationID, Sequence: r.Sequence, NativeID: "target-native"}, nil
	}
	result, err := h.executor.importBox(t.Context(), job)
	if err != nil || result.(checkpoint.RestoreResult).NativeID != "target-native" {
		t.Fatalf("%v %v", result, err)
	}
	if _, err := h.executor.rollbackImportBox(t.Context(), migrationJob(t, apiclient.JOBTYPE_ROLLBACK_IMPORT_BOX, req)); err != nil {
		t.Fatal(err)
	}
	req.Target = "unrelated"
	if _, err := h.executor.importBox(t.Context(), migrationJob(t, apiclient.JOBTYPE_IMPORT_BOX, req)); err == nil {
		t.Fatal("accepted wrong target")
	}
}

func TestMigrationSecretsReachOnlyAuthorizedNativeImport(t *testing.T) {
	for _, scenario := range []string{"inline", "credential", "wrong box", "wrong name", "missing credential", "mixed delivery", "probe", "recovery"} {
		t.Run(scenario, func(t *testing.T) {
			h, backend, _ := checkpointHarness(t)
			id := uuid.NewString()
			useServer := scenario != "inline"
			payload := struct {
				checkpoint.RestoreRequest
				Inline     []dto.SecretDTO   `json:"secrets,omitempty"`
				Credential map[string]string `json:"secretCredential,omitempty"`
				Check      string            `json:"checkAgentsFor,omitempty"`
			}{
				RestoreRequest: checkpoint.RestoreRequest{
					OperationID: id, Sequence: 1, Target: testBoxId, Mode: "create",
					Bindings: &checkpoint.MigrationBindings{SecretNames: []string{"B", "A"}, SecretServer: useServer},
					Archive: checkpoint.Artifact{SourceNativeID: "native", Reference: checkpoint.Reference{
						CheckpointID: id, SourceBoxID: testBoxId, ArcPath: "gs://bucket/migrations/one.boxlite",
					}},
				},
			}
			if useServer && scenario != "missing credential" {
				payload.Credential = map[string]string{"token": credentialMarker}
			}
			if !useServer || scenario == "mixed delivery" {
				payload.Inline = returnedSecrets()
			}
			if scenario == "probe" {
				payload.Check = id
			}
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				var body map[string]string
				if r.Header.Get("Authorization") != "Bearer "+identityMarker || json.NewDecoder(r.Body).Decode(&body) != nil || body["credential"] != credentialMarker {
					t.Error("migration identity or credential missing")
				}
				if scenario != "credential" && scenario != "wrong box" && scenario != "wrong name" {
					t.Error("unexpected credential exchange")
				}
				box := testBoxId
				secrets := returnedSecrets()
				if scenario == "wrong box" {
					box = "other"
				}
				if scenario == "wrong name" {
					secrets[0].Name = "unexpected"
				}
				_ = json.NewEncoder(w).Encode(map[string]any{"box_id": box, "secrets": secrets})
			}))
			defer server.Close()
			fetcher := newSecretFetcher(server.URL, "gcp_iit")
			fetcher.metadata = metadataFunc(func(context.Context, string) (string, error) { return identityMarker, nil })
			h.executor.secretFetcher = fetcher
			called := false
			backend.restore = func(_ context.Context, r checkpoint.RestoreRequest, _ string, _ checkpoint.Artifacts, _ storage.ArchiveStore) (checkpoint.RestoreResult, error) {
				called = true
				data, _ := json.Marshal(r)
				if len(r.Secrets) != 2 || r.Secrets[0].Value != "VALUE_B_MARKER" || r.Secrets[1].Value != "VALUE_A_MARKER" ||
					strings.Contains(string(data), "MARKER") {
					t.Error("wrong ephemeral values or journal leakage")
				}
				return checkpoint.RestoreResult{OperationID: id, Sequence: 1, NativeID: "dest"}, nil
			}
			ctx := t.Context()
			if scenario == "recovery" {
				ctx = context.WithValue(ctx, startupRecoveryKey{}, true)
			}
			job := migrationJob(t, apiclient.JOBTYPE_IMPORT_BOX, payload)
			result, err := h.executor.importBox(ctx, job)
			allowed := scenario == "credential" || scenario == "inline"
			if called != allowed || (err == nil) != allowed || job.Payload != nil || strings.Contains(fmt.Sprint(result, err), "MARKER") {
				t.Fatalf("unsafe import or result, called=%v allowed=%v error=%v", called, allowed, err != nil)
			}
		})
	}
}

func TestMigrationImportFailureReceipt(t *testing.T) {
	for _, tc := range []struct {
		name     string
		err      error
		nativeID string
		receipt  bool
	}{
		{name: "staging", err: errors.New("no space left on device"), receipt: true},
		{name: "timeout", err: context.DeadlineExceeded},
		{name: "canceled", err: context.Canceled},
		{name: "published", err: errors.New("download cleanup failed"), nativeID: "restored"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			h, b, _ := checkpointHarness(t)
			id := uuid.NewString()
			req := checkpoint.RestoreRequest{
				OperationID: id, Sequence: 7, Target: testBoxId, Mode: "create",
				Archive: checkpoint.Artifact{Reference: checkpoint.Reference{
					CheckpointID: id, SourceBoxID: testBoxId, ArcPath: "gs://bucket/migrations/one.boxlite",
				}},
			}
			b.restore = func(context.Context, checkpoint.RestoreRequest, string, checkpoint.Artifacts, storage.ArchiveStore) (checkpoint.RestoreResult, error) {
				return checkpoint.RestoreResult{NativeID: tc.nativeID}, fmt.Errorf("restore: %w", tc.err)
			}
			h.executor.Execute(t.Context(), migrationJob(t, apiclient.JOBTYPE_IMPORT_BOX, req))
			report := h.lastReport(t).body
			if report.Status != apiclient.JOBSTATUS_FAILED {
				t.Fatalf("expected failed import, got %s", report.Status)
			}
			if !tc.receipt {
				if report.HasResultMetadata() {
					t.Fatalf("ambiguous import returned a failure receipt: %s", report.GetResultMetadata())
				}
				return
			}
			var receipt checkpoint.RestoreResult
			if err := json.Unmarshal([]byte(report.GetResultMetadata()), &receipt); err != nil {
				t.Fatal(err)
			}
			if receipt.OperationID != id || receipt.Sequence != req.Sequence || receipt.NativeID != "" {
				t.Fatalf("failed import did not identify its operation: %+v", receipt)
			}
		})
	}
}

func TestMigrationRollbackFencesExportThatHasNotArrived(t *testing.T) {
	h, _, _ := checkpointHarness(t)
	ref := checkpoint.Reference{CheckpointID: uuid.NewString(), SourceBoxID: testBoxId, ArcPath: "gs://bucket/migrations/test.boxlite"}
	job := migrationJob(t, apiclient.JOBTYPE_EXPORT_BOX, ref)
	ref.ExportJobID = job.Id
	if _, err := h.executor.rollbackExportBox(t.Context(), migrationJob(t, apiclient.JOBTYPE_ROLLBACK_EXPORT_BOX, ref)); err != nil {
		t.Fatal(err)
	}
	if _, err := h.executor.exportBox(t.Context(), job); err == nil {
		t.Fatal("delayed export recreated the archive")
	}
}

func TestMigrationRollbackReleasesSourceAfterArchiveCleanupWithoutReceipt(t *testing.T) {
	h, _, _ := checkpointHarness(t)
	ref := checkpoint.Reference{CheckpointID: uuid.NewString(), ExportJobID: uuid.NewString(), SourceBoxID: testBoxId, ArcPath: "gs://bucket/migrations/interrupted.boxlite"}
	rollback := migrationJob(t, apiclient.JOBTYPE_ROLLBACK_EXPORT_BOX, ref)
	h.store.removeErr = errors.New("cleanup interrupted")
	if _, err := h.executor.rollbackExportBox(t.Context(), rollback); !errors.Is(err, h.store.removeErr) {
		t.Fatalf("unexpected rollback result: %v", err)
	}
	h.store.removeErr = nil
	if _, err := h.executor.rollbackExportBox(t.Context(), rollback); err != nil {
		t.Fatal(err)
	}
	remove := "remove:" + ref.ArcPath
	release := "release:" + testBoxId + ":" + ref.CheckpointID + ":" + ref.ExportJobID
	if got := h.calls.snapshot(); !equalCalls(got, []string{remove, remove, release}) {
		t.Fatalf("expected release for the matching operation only after cleanup, got %v", got)
	}
}

func TestMigrationReplayRejectsUnprotectedSourceBeforeUpload(t *testing.T) {
	h, b, _ := checkpointHarness(t)
	ref := checkpoint.Reference{CheckpointID: uuid.NewString(), SourceBoxID: testBoxId, ArcPath: "gs://bucket/migrations/replayed.boxlite"}
	job := migrationJob(t, apiclient.JOBTYPE_EXPORT_BOX, ref)
	ref.ExportJobID = job.Id
	artifacts := checkpoint.Artifacts{Root: h.executor.checkpointWorkDir}
	_, err := artifacts.Export(t.Context(), ref, func(ctx context.Context, dir string) (checkpoint.CaptureResult, error) {
		capture, err := b.ExportCheckpoint(ctx, testBoxId, dir, checkpoint.KindDisk)
		capture.SourceNativeID = "original"
		return capture, err
	})
	if err != nil {
		t.Fatal(err)
	}
	b.guardErr = errors.New("source protection missing")
	if _, err := h.executor.exportBox(t.Context(), job); !errors.Is(err, b.guardErr) || h.store.uploadedKey != "" {
		t.Fatalf("unprotected replay reached upload: key=%q err=%v", h.store.uploadedKey, err)
	}
	want := "check:original:" + ref.CheckpointID + ":" + job.Id
	if got := h.calls.snapshot(); !equalCalls(got, []string{"export:" + testBoxId, want}) {
		t.Fatalf("wrong captured identity on replay: %v", got)
	}
}

func TestMigrationRejectsInvalidJobsBeforeSideEffects(t *testing.T) {
	for _, kind := range []apiclient.JobType{
		apiclient.JOBTYPE_EXPORT_BOX, apiclient.JOBTYPE_IMPORT_BOX,
		apiclient.JOBTYPE_ROLLBACK_IMPORT_BOX, apiclient.JOBTYPE_ROLLBACK_EXPORT_BOX,
		apiclient.JOBTYPE_DISCARD_EXPORTED_BOX,
	} {
		t.Run(string(kind), func(t *testing.T) {
			h, backend, _ := checkpointHarness(t)
			ref := checkpoint.Reference{CheckpointID: uuid.NewString(), ExportJobID: uuid.NewString(), SourceBoxID: testBoxId, ArcPath: "gs://bucket/migrations/capture.boxlite"}
			var payload any = ref
			if kind == apiclient.JOBTYPE_IMPORT_BOX || kind == apiclient.JOBTYPE_ROLLBACK_IMPORT_BOX {
				payload = checkpoint.RestoreRequest{OperationID: ref.CheckpointID, Sequence: 1, Target: testBoxId, Mode: "create", Archive: checkpoint.Artifact{Reference: ref}}
			}
			backend.restore = func(context.Context, checkpoint.RestoreRequest, string, checkpoint.Artifacts, storage.ArchiveStore) (checkpoint.RestoreResult, error) {
				t.Fatal("invalid request reached the restorer")
				return checkpoint.RestoreResult{}, nil
			}
			reject := func(job *apiclient.Job, reason string) {
				t.Helper()
				attempt := *job
				if _, err := h.executor.executeJob(t.Context(), &attempt); err == nil || !strings.Contains(err.Error(), reason) {
					t.Fatalf("expected %q, got %v", reason, err)
				}
				if calls := h.calls.snapshot(); len(calls) != 0 {
					t.Fatalf("rejected job had side effects: %v", calls)
				}
			}
			job := migrationJob(t, kind, payload)
			job.Payload = nil
			reject(job, "payload is required")
			job.SetPayload("{")
			reject(job, "unmarshal")
			job = migrationJob(t, kind, payload)
			job.ResourceType = "BOX"
			reject(job, "invalid migration")
			job.ResourceType = "BACKUP"
			if kind != apiclient.JOBTYPE_ROLLBACK_IMPORT_BOX {
				root := h.executor.checkpointWorkDir
				h.executor.checkpointWorkDir = ""
				reject(job, "must be configured")
				h.executor.checkpointWorkDir = root
				h.executor.archiveStore = nil
				reject(job, "must be configured")
				h.executor.archiveStore = h.store
			}
			if kind != apiclient.JOBTYPE_DISCARD_EXPORTED_BOX && kind != apiclient.JOBTYPE_ROLLBACK_EXPORT_BOX {
				h.executor.backend = h.backend
				reject(job, "backend cannot")
			}
		})
	}
}

func TestMigrationSourceReportsPermanentRefusal(t *testing.T) {
	for _, tc := range []struct {
		err   error
		block string
	}{
		{checkpoint.ErrImageDigest, "image"},
		{checkpoint.ErrMigrationMounts, "mounts"},
	} {
		t.Run(tc.block, func(t *testing.T) {
			h, _, _ := checkpointHarness(t)
			h.backend.exportErr = tc.err
			ref := checkpoint.Reference{CheckpointID: uuid.NewString(), SourceBoxID: testBoxId, ArcPath: "gs://bucket/migrations/capture.boxlite"}
			h.executor.Execute(t.Context(), migrationJob(t, apiclient.JOBTYPE_EXPORT_BOX, ref))
			report := h.lastReport(t).body
			var result struct{ OperationID, SourceBlock string }
			if report.Status != apiclient.JOBSTATUS_FAILED || h.store.uploadedKey != "" {
				t.Fatalf("invalid export status %s, upload %q", report.Status, h.store.uploadedKey)
			}
			if err := json.Unmarshal([]byte(report.GetResultMetadata()), &result); err != nil || result.SourceBlock != tc.block || result.OperationID != ref.CheckpointID {
				t.Fatalf("missing source block for %s: %s", ref.CheckpointID, report.GetResultMetadata())
			}
		})
	}
}

func TestMigrationCaptureFailureSkipsUpload(t *testing.T) {
	h, _, _ := checkpointHarness(t)
	h.backend.exportErr = errors.New("disk quota exceeded")
	ref := checkpoint.Reference{CheckpointID: uuid.NewString(), SourceBoxID: testBoxId, ArcPath: "gs://bucket/migrations/capture.boxlite"}
	h.executor.Execute(t.Context(), migrationJob(t, apiclient.JOBTYPE_EXPORT_BOX, ref))
	report := h.lastReport(t)
	assertFailedWith(t, report, h.backend.exportErr.Error())
	if report.body.ResultMetadata != nil || !equalCalls(h.calls.snapshot(), []string{"export:" + testBoxId}) {
		t.Fatalf("failed capture produced a receipt or reached storage: %+v", report)
	}
}

func TestMigrationRequiresNativeIdentityBeforeUpload(t *testing.T) {
	h, _, _ := checkpointHarness(t)
	ref := checkpoint.Reference{CheckpointID: uuid.NewString(), SourceBoxID: testBoxId, ArcPath: "gs://bucket/migrations/capture.boxlite"}
	_, err := h.executor.exportBox(t.Context(), migrationJob(t, apiclient.JOBTYPE_EXPORT_BOX, ref))
	if err == nil || !strings.Contains(err.Error(), "native box ID") || h.store.uploadedKey != "" {
		t.Fatalf("export without identity: upload=%q err=%v", h.store.uploadedKey, err)
	}
}

func migrateJob(jobType apiclient.JobType, payload string) *apiclient.Job {
	job := apiclient.NewJob(testJobId, jobType, apiclient.JOBSTATUS_IN_PROGRESS, "box", testBoxId, "2026-01-01T00:00:00Z")
	if payload != "" {
		job.Payload = &payload
	}
	return job
}

func assertFailedWith(t *testing.T, report reportedStatus, wantErrorFragment string) {
	t.Helper()

	if report.body.Status != apiclient.JOBSTATUS_FAILED {
		t.Fatalf("status = %s, want FAILED", report.body.Status)
	}
	if report.body.ErrorMessage == nil {
		t.Fatal("FAILED status reported without an errorMessage")
	}
	if !strings.Contains(*report.body.ErrorMessage, wantErrorFragment) {
		t.Fatalf("errorMessage = %q, want it to contain %q", *report.body.ErrorMessage, wantErrorFragment)
	}
}

func equalCalls(got, want []string) bool {
	if len(got) != len(want) {
		return false
	}
	for i := range got {
		if got[i] != want[i] {
			return false
		}
	}
	return true
}
