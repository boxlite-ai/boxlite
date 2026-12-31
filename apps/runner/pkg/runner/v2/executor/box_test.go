// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package executor

import (
	"context"
	"encoding/json"
	"errors"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	apiclient "github.com/boxlite-ai/boxlite/libs/api-client-go"
	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/pkg/api/dto"
	"github.com/boxlite-ai/runner/pkg/checkpoint"
	"github.com/google/uuid"
	"go.opentelemetry.io/otel"
	"go.opentelemetry.io/otel/codes"
	sdktrace "go.opentelemetry.io/otel/sdk/trace"
	"go.opentelemetry.io/otel/sdk/trace/tracetest"
	"go.opentelemetry.io/otel/trace"
)

type startErrorBackend struct {
	*fakeBackend
	err      error
	metadata map[string]string
}

type migrationStartBackend struct {
	*fakeBackend
	held bool
	key  string
}

func (b *migrationStartBackend) Start(ctx context.Context, _ string, opts dto.StartBoxOptions) (string, error) {
	if !b.held {
		return "boxlite", nil
	}
	key, err := opts.AuthorizeMigrationStart(ctx)
	b.key = key
	return "boxlite", err
}

func TestMigrationStartAuthorization(t *testing.T) {
	key := uuid.NewString() + ":" + uuid.NewString()
	for _, name := range []string{
		"ordinary", "authorized", "wrong-job", "wrong-box", "wrong-type", "wrong-resource",
		"finished", "missing", "malformed", "mixed", "echo", "denied", "canceled",
	} {
		t.Run(name, func(t *testing.T) {
			job := apiclient.NewJob(testJobId, apiclient.JOBTYPE_START_BOX, apiclient.JOBSTATUS_IN_PROGRESS, "BOX", testBoxId, time.Now().Format(time.RFC3339Nano))
			job.SetPayload(`{"bootLimits":{"cpus":1},"migrationKey":"untrusted","authorizeMigrationStart":"untrusted"}`)
			reply := *job
			reply.SetPayload(`{"migrationKey":"` + key + `"}`)
			ctx, cancel := context.WithCancel(t.Context())
			defer cancel()
			switch name {
			case "wrong-job":
				reply.Id = "other"
			case "wrong-box":
				reply.ResourceId = "other"
			case "wrong-type":
				reply.Type = apiclient.JOBTYPE_CREATE_BOX
			case "wrong-resource":
				reply.ResourceType = "BACKUP"
			case "finished":
				reply.Status = apiclient.JOBSTATUS_COMPLETED
			case "missing":
				reply.Payload = nil
			case "malformed":
				reply.SetPayload(`{"migrationKey":1}`)
			case "mixed":
				reply.SetPayload(`{"migrationKey":"` + key + `","other":"unexpected"}`)
			case "echo":
				job.SetPayload(`{"migrationKey":"` + key + `"}`)
				reply.Payload = job.Payload
			case "canceled":
				cancel()
			}
			var requests atomic.Int32
			caps := strings.Join(append(dto.LiveCapabilities(dto.CompiledCapabilities()), "migration-start"), ",")
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				requests.Add(1)
				if r.Method != http.MethodGet || r.URL.Path != "/jobs/"+testJobId || r.URL.Query().Get("capabilities") != caps {
					t.Errorf("unexpected authorization request %s %s", r.Method, r.URL)
				}
				if name == "denied" {
					w.WriteHeader(http.StatusNotFound)
					return
				}
				w.Header().Set("Content-Type", "application/json")
				json.NewEncoder(w).Encode(reply)
			}))
			defer server.Close()
			cfg := apiclient.NewConfiguration()
			cfg.Servers = apiclient.ServerConfigurations{{URL: server.URL}}
			backend := &migrationStartBackend{held: name != "ordinary"}
			e := Executor{client: apiclient.NewAPIClient(cfg), backend: backend}
			_, err := e.startBox(ctx, job)
			wantKey, wantRequests := "", int32(1)
			if name == "ordinary" || name == "canceled" {
				wantRequests = 0
			}
			if name == "authorized" {
				wantKey = key
			}
			if (err == nil) != (name == "ordinary" || name == "authorized") || backend.key != wantKey || requests.Load() != wantRequests {
				t.Fatalf("requests=%d key=%q err=%v", requests.Load(), backend.key, err)
			}
		})
	}
}

type migrationCheckBackend struct {
	*fakeBackend
	sourceErr   error
	pinnable    bool
	agentsReady bool
}

func (b *migrationCheckBackend) MigrationSource(_ context.Context, id string, _ *checkpoint.MigrationBindings) (checkpoint.MigrationSource, error) {
	b.calls.record("check:%s", id)
	if b.sourceErr != nil {
		return checkpoint.MigrationSource{}, b.sourceErr
	}
	if b.pinnable {
		return checkpoint.MigrationSource{PinnedImage: "app@sha256:" + strings.Repeat("a", 64), AgentMounts: "required"}, nil
	}
	return checkpoint.MigrationSource{}, nil
}

func (b *migrationCheckBackend) CheckMigrationTarget(context.Context, bool, string, *checkpoint.MigrationBindings) error {
	b.calls.record("prepare-agents")
	if !b.agentsReady {
		return errors.New("unavailable")
	}
	return nil
}

func TestMigrationProbesRejectInvalidJobsBeforeCallingBackend(t *testing.T) {
	h := newHarness(t, nil)
	h.executor.backend = &migrationCheckBackend{fakeBackend: h.backend, agentsReady: true, pinnable: true}
	source := migrateJob(apiclient.JOBTYPE_EXPORT_BOX, `{"checkImageAt":"2026-01-01T00:00:00.000Z"}`)
	source.ResourceType = "BOX"
	if _, err := h.executor.exportBox(t.Context(), source); err == nil {
		t.Error("source check accepted the lifecycle slot")
	}
	target := migrateJob(apiclient.JOBTYPE_IMPORT_BOX, `{"checkAgentsFor":"source-check"}`)
	target.ResourceType, target.ResourceId = "BACKUP", ""
	if _, err := h.executor.importBox(t.Context(), target); err == nil {
		t.Error("target check accepted a missing Box ID")
	}
	if calls := h.backend.calls.snapshot(); len(calls) != 0 {
		t.Fatalf("invalid probes reached the backend: %v", calls)
	}
}

func TestMigrationFailedImageCheckDoesNotAuthorizeStop(t *testing.T) {
	h := newHarness(t, nil)
	failure := errors.New("native lookup unavailable")
	h.executor.backend = &migrationCheckBackend{fakeBackend: h.backend, sourceErr: failure}
	job := migrateJob(apiclient.JOBTYPE_EXPORT_BOX, `{"checkImageAt":"2026-01-01T00:00:00.000Z"}`)
	job.ResourceType = "BACKUP"
	if result, err := h.executor.exportBox(t.Context(), job); result != nil || !errors.Is(err, failure) {
		t.Fatalf("source check returned %v, %v", result, err)
	}
	if calls := h.backend.calls.snapshot(); !equalCalls(calls, []string{"check:box-1"}) {
		t.Fatalf("unexpected work after lookup failure: %v", calls)
	}
}

func TestMigrationTargetProbeDoesNotRestore(t *testing.T) {
	for _, ready := range []bool{false, true} {
		h := newHarness(t, nil)
		h.executor.backend = &migrationCheckBackend{fakeBackend: h.backend, agentsReady: ready}
		job := migrateJob(apiclient.JOBTYPE_IMPORT_BOX, `{"checkAgentsFor":"source-check"}`)
		job.ResourceType = "BACKUP"
		h.executor.Execute(t.Context(), job)
		report := h.lastReport(t).body
		if report.Status != apiclient.JOBSTATUS_COMPLETED || report.ResultMetadata == nil {
			t.Fatalf("target probe failed: %+v", report)
		}
		var result struct{ AgentsReady *bool }
		if err := json.Unmarshal([]byte(*report.ResultMetadata), &result); err != nil || result.AgentsReady == nil || *result.AgentsReady != ready {
			t.Fatalf("target readiness %s", *report.ResultMetadata)
		}
		if calls := h.backend.calls.snapshot(); !equalCalls(calls, []string{"prepare-agents"}) {
			t.Fatalf("unexpected probe work: %v", calls)
		}
	}
}

func TestMigrationImageCheckDoesNotStopOrExport(t *testing.T) {
	for _, pinnable := range []bool{false, true} {
		h := newHarness(t, nil)
		h.executor.backend = &migrationCheckBackend{fakeBackend: h.backend, pinnable: pinnable}
		job := migrateJob(apiclient.JOBTYPE_EXPORT_BOX, `{"checkImageAt":"2026-01-01T00:00:00.000Z"}`)
		job.ResourceType = "BACKUP"
		h.executor.Execute(t.Context(), job)
		report := h.lastReport(t).body
		if report.Status != apiclient.JOBSTATUS_COMPLETED || report.ResultMetadata == nil {
			t.Fatalf("read-only check failed: %+v", report)
		}
		var result struct {
			PinnedImage *string
			AgentMounts string
		}
		if err := json.Unmarshal([]byte(*report.ResultMetadata), &result); err != nil || result.PinnedImage == nil || (*result.PinnedImage != "") != pinnable || (result.AgentMounts == "required") != pinnable {
			t.Fatalf("invalid preflight result %s", *report.ResultMetadata)
		}
		if calls := h.backend.calls.snapshot(); !equalCalls(calls, []string{"check:box-1"}) {
			t.Fatalf("unexpected preflight work: %v", calls)
		}
	}
}

type stopBackend struct {
	*fakeBackend
	err error
}

func (b *stopBackend) Stop(_ context.Context, id string, force bool) error {
	b.calls.record("stop:%s:%t", id, force)
	return b.err
}

func (b *stopBackend) StopForMigration(_ context.Context, id string, check checkpoint.DrainStop) error {
	b.calls.record("drain:%s:%s", id, check.Source.NativeID)
	return checkpoint.ErrDrainChanged
}

func TestMigrationStopReportsChangedSourceWithoutOrdinaryStop(t *testing.T) {
	h := newHarness(t, nil)
	h.executor.backend = &stopBackend{fakeBackend: h.backend}
	job := migrateJob(apiclient.JOBTYPE_STOP_BOX, `{"force":true,"reason":"runner_drain","source":{"sourceNativeId":"first"}}`)
	job.ResourceType = "BOX"
	h.executor.Execute(t.Context(), job)
	report := h.lastReport(t).body
	if report.Status != apiclient.JOBSTATUS_FAILED || !strings.Contains(report.GetResultMetadata(), `"drainSkipped":true`) ||
		!equalCalls(h.calls.snapshot(), []string{"drain:box-1:first"}) {
		t.Fatalf("unexpected stop: %+v, calls %v", report, h.calls.snapshot())
	}
}

func TestStopBoxDefaultsToGracefulUnlessForceRequested(t *testing.T) {
	for _, tc := range []struct{ payload, want string }{
		{"", "stop:box-1:false"},
		{`{"force":true}`, "stop:box-1:true"},
		{`{`, "stop:box-1:false"},
	} {
		calls := &callLog{}
		e := Executor{backend: &stopBackend{fakeBackend: &fakeBackend{calls: calls}}}
		job := migrateJob(apiclient.JOBTYPE_STOP_BOX, tc.payload)
		job.ResourceType = "BOX"
		result, err := e.executeJob(t.Context(), job)
		if got := calls.snapshot(); err != nil || result != nil || !equalCalls(got, []string{tc.want}) {
			t.Fatalf("stop payload %q: calls=%v result=%v err=%v", tc.payload, got, result, err)
		}
	}
}

func TestStopAndDestroyReportRecoverableStorageErrors(t *testing.T) {
	for _, typ := range []apiclient.JobType{apiclient.JOBTYPE_STOP_BOX, apiclient.JOBTYPE_DESTROY_BOX} {
		t.Run(string(typ), func(t *testing.T) {
			h := newHarness(t, nil)
			quota := errors.New("disk quota exceeded")
			h.backend.destroyErr = quota
			h.executor.backend = &stopBackend{fakeBackend: h.backend, err: quota}
			h.executor.Execute(t.Context(), migrateJob(typ, ""))
			report := h.lastReport(t)
			assertFailedWith(t, report, quota.Error())
			var reason struct {
				ErrorReason string
				Recoverable bool
			}
			if err := json.Unmarshal([]byte(*report.body.ErrorMessage), &reason); err != nil || !reason.Recoverable || reason.ErrorReason != quota.Error() {
				t.Fatalf("expected recoverable storage failure, got %s", *report.body.ErrorMessage)
			}
		})
	}
}

func TestJobDispatchRejectsMissingStartPayloadAndUnknownType(t *testing.T) {
	e := Executor{}
	for _, tc := range []struct {
		typ  apiclient.JobType
		want string
	}{
		{apiclient.JOBTYPE_START_BOX, "payload is required"},
		{"UNKNOWN", "unknown job type: UNKNOWN"},
	} {
		result, err := e.executeJob(t.Context(), migrateJob(tc.typ, ""))
		if result != nil || err == nil || !strings.Contains(err.Error(), tc.want) {
			t.Fatalf("%s: got %v, %v; want %q", tc.typ, result, err, tc.want)
		}
	}
}

func TestJobTraceContextAcceptsOnlyValidRemoteParents(t *testing.T) {
	h := newHarness(t, nil)
	job := directCreateJob()
	const traceID = "4bf92f3577b34da6a3ce929d0e0e4736"
	const spanID = "00f067aa0ba902b7"
	job.TraceContext = map[string]any{"traceparent": "00-" + traceID + "-" + spanID + "-01", "ignored": 123}
	parent := trace.SpanContextFromContext(h.executor.extractTraceContext(t.Context(), job))
	if !parent.IsRemote() || !parent.IsSampled() || parent.TraceID().String() != traceID || parent.SpanID().String() != spanID {
		t.Fatalf("unexpected parent: %v", parent)
	}
	job.TraceContext["traceparent"] = "invalid"
	if trace.SpanContextFromContext(h.executor.extractTraceContext(t.Context(), job)).IsValid() {
		t.Fatal("invalid traceparent produced a valid span")
	}
}

func TestJobStatusRejectsUnserializableMetadataBeforeReporting(t *testing.T) {
	e := Executor{}
	err := e.updateJobStatus(t.Context(), &apiclient.Job{Id: testJobId}, &jobResult{status: apiclient.JOBSTATUS_COMPLETED, resultMetadata: make(chan int)})
	var unsupported *json.UnsupportedTypeError
	if !errors.As(err, &unsupported) {
		t.Fatalf("expected wrapped metadata encoding error, got %v", err)
	}
}

func (b *startErrorBackend) Start(_ context.Context, _ string, opts dto.StartBoxOptions) (string, error) {
	b.metadata = opts.Metadata
	return "", b.err
}

type createSuccessBackend struct {
	*fakeBackend
	createParent trace.SpanContext
}

func (b *createSuccessBackend) Create(ctx context.Context, _ dto.CreateBoxDTO) (string, string, error) {
	b.createParent = trace.SpanFromContext(ctx).SpanContext()
	return "box-1", "boxlite", nil
}

func TestCreateBoxJobTracesWaitPreparationAndCompletionReport(t *testing.T) {
	recorder := tracetest.NewSpanRecorder()
	provider := sdktrace.NewTracerProvider(sdktrace.WithSpanProcessor(recorder))
	previous := otel.GetTracerProvider()
	otel.SetTracerProvider(provider)
	defer func() {
		otel.SetTracerProvider(previous)
		_ = provider.Shutdown(context.Background())
	}()

	h := newHarness(t, nil)
	backend := &createSuccessBackend{fakeBackend: h.backend}
	h.executor.backend = backend
	job := apiclient.NewJob(testJobId, apiclient.JOBTYPE_CREATE_BOX, apiclient.JOBSTATUS_IN_PROGRESS, "BOX", testBoxId, time.Now().Add(-time.Second).Format(time.RFC3339Nano))
	job.SetPayload(`{"id":"box-1","image":"base"}`)

	h.executor.Execute(context.Background(), job)
	assertCompleted(t, h.lastReport(t))

	ended := make(map[string]sdktrace.ReadOnlySpan)
	for _, span := range recorder.Ended() {
		ended[span.Name()] = span
	}
	for _, name := range []string{"job", "job.wait", "job.prepare", "execute_CREATE_BOX", "update_job_status"} {
		if ended[name] == nil {
			t.Errorf("missing %s span; ended spans = %v", name, recorder.Ended())
		}
	}
	if ended["execute_CREATE_BOX"] != nil && backend.createParent.SpanID() != ended["execute_CREATE_BOX"].SpanContext().SpanID() {
		t.Errorf("backend.Create parent = %v, want execute_CREATE_BOX %v", backend.createParent, ended["execute_CREATE_BOX"].SpanContext())
	}
	if ended["job.wait"] != nil && time.Since(ended["job.wait"].StartTime()) < 500*time.Millisecond {
		t.Errorf("job.wait did not start at the job creation timestamp: %v", ended["job.wait"].StartTime())
	}
	if ended["job.wait"] != nil {
		attributes := make(map[string]string)
		for _, item := range ended["job.wait"].Attributes() {
			attributes[string(item.Key)] = item.Value.AsString()
		}
		if attributes["job.type"] != string(apiclient.JOBTYPE_CREATE_BOX) {
			t.Errorf("job.wait job.type = %q", attributes["job.type"])
		}
		for _, name := range []string{"job.id", "box_id", "job.enqueued_at"} {
			if _, present := attributes[name]; present {
				t.Errorf("job.wait repeats high-cardinality attribute %s: %v", name, attributes)
			}
		}
	}
	if ended["job"] != nil && ended["job.wait"] != nil && ended["job"].StartTime().After(ended["job.wait"].StartTime()) {
		t.Errorf("job parent starts after job.wait: job=%v wait=%v", ended["job"].StartTime(), ended["job.wait"].StartTime())
	}
	if ended["update_job_status"] != nil && ended["job"] != nil && ended["update_job_status"].Parent().SpanID() != ended["job"].SpanContext().SpanID() {
		t.Error("completion report is not a child of the job span")
	}
}

func TestJobWaitStartedAtRejectsInvalidAndFutureValues(t *testing.T) {
	now := time.Now()
	for _, value := range []string{"not-a-time", now.Add(time.Hour).Format(time.RFC3339Nano)} {
		if _, ok := jobWaitStartedAt(value, now); ok {
			t.Errorf("jobWaitStartedAt(%q) accepted an invalid wait start", value)
		}
	}
	if started, ok := jobWaitStartedAt(now.Add(-time.Second).Format(time.RFC3339Nano), now); !ok || !started.Equal(now.Add(-time.Second)) {
		t.Fatalf("valid job wait start = %v, %v", started, ok)
	}
}

func TestStartBoxJobReportsFilestorePreparationFailure(t *testing.T) {
	recorder := tracetest.NewSpanRecorder()
	provider := sdktrace.NewTracerProvider(sdktrace.WithSpanProcessor(recorder))
	previous := otel.GetTracerProvider()
	otel.SetTracerProvider(provider)
	defer func() {
		otel.SetTracerProvider(previous)
		_ = provider.Shutdown(context.Background())
	}()

	h := newHarness(t, nil)
	backend := &startErrorBackend{fakeBackend: h.backend, err: errors.New("filestore ml-scratch mount target mismatch; credential=super-secret")}
	h.executor.backend = backend
	metadata := map[string]string{
		"volumes": `[{"volumeId":"vol-a","mountPath":"/data","filestore":{"instance":"ml-scratch","server":"10.0.0.8","export":"/vol2"}}]`,
	}
	payload, err := json.Marshal(dto.StartBoxOptions{Metadata: metadata})
	if err != nil {
		t.Fatal(err)
	}
	job := apiclient.NewJob(uuid.NewString(), apiclient.JOBTYPE_START_BOX, apiclient.JOBSTATUS_IN_PROGRESS, "BOX", testBoxId, "2026-11-06T00:00:00Z")
	job.SetPayload(string(payload))

	h.executor.Execute(context.Background(), job)

	report := h.lastReport(t)
	if report.body.Status != apiclient.JOBSTATUS_FAILED || !strings.Contains(report.body.GetErrorMessage(), "mount target mismatch") {
		t.Fatalf("START_BOX status = %#v, want failed with the target mismatch", report.body)
	}
	if backend.metadata["volumes"] != metadata["volumes"] {
		t.Fatalf("Start metadata = %v, want %v", backend.metadata, metadata)
	}
	for _, span := range recorder.Ended() {
		if span.Name() == "job" && span.Status().Code != codes.Error {
			t.Errorf("job span status = %v, want error", span.Status())
		}
		for _, attr := range span.Attributes() {
			if strings.Contains(attr.Value.AsString(), "super-secret") {
				t.Errorf("%s exports a sensitive job error attribute: %v", span.Name(), span.Attributes())
			}
		}
		for _, event := range span.Events() {
			for _, attr := range event.Attributes {
				if strings.Contains(attr.Value.AsString(), "super-secret") {
					t.Errorf("%s exports a sensitive job error event: %v", span.Name(), event.Attributes)
				}
			}
		}
	}
}

type resizeBackend struct {
	*fakeBackend
	resizeErr error
	actual    boxlite.BoxResources
	queryErr  error
	calls     []boxlite.ResizeOptions
}

func (b *resizeBackend) Resize(_ context.Context, _ string, opts boxlite.ResizeOptions) (boxlite.BoxResources, error) {
	b.calls = append(b.calls, opts)
	if opts.CPUs == nil && opts.MemoryMiB == nil && opts.DiskSizeGB == nil {
		if b.queryErr != nil {
			return boxlite.BoxResources{}, b.queryErr
		}
		return b.actual, nil
	}
	if b.resizeErr != nil {
		return boxlite.BoxResources{}, b.resizeErr
	}
	return b.actual, nil
}

func TestResizeBoxFailureReportsActualResourcesInMetadata(t *testing.T) {
	actualCPUs := 4.0
	actualMem := uint32(2048)

	t.Run("partial failure returns actual resources metadata", func(t *testing.T) {
		h := newHarness(t, nil)
		rb := &resizeBackend{
			fakeBackend: h.backend,
			resizeErr:   errors.New("disk grow failed"),
			actual: boxlite.BoxResources{
				CPUs:       &actualCPUs,
				MemoryMiB:  &actualMem,
				DiskSizeGB: 10,
			},
		}
		h.executor.backend = rb

		job := apiclient.NewJob(uuid.NewString(), apiclient.JOBTYPE_RESIZE_BOX, apiclient.JOBSTATUS_IN_PROGRESS, "BOX", testBoxId, "2026-11-06T00:00:00Z")
		job.SetPayload(`{"cpus":4,"memoryMib":2048,"diskSizeGb":20}`)
		h.executor.Execute(context.Background(), job)

		if len(rb.calls) != 2 {
			t.Fatalf("Resize call count = %d, want 2 (mutation + empty fallback query)", len(rb.calls))
		}
		if rb.calls[1].CPUs != nil || rb.calls[1].MemoryMiB != nil || rb.calls[1].DiskSizeGB != nil {
			t.Fatalf("second Resize call must be empty query, got %+v", rb.calls[1])
		}
		report := h.lastReport(t)
		assertFailedWith(t, report, "disk grow failed")
		if report.body.ResultMetadata == nil {
			t.Fatal("expected ResultMetadata with actual resources on partial resize failure")
		}
		var meta map[string]any
		if err := json.Unmarshal([]byte(*report.body.ResultMetadata), &meta); err != nil {
			t.Fatalf("unmarshal ResultMetadata: %v", err)
		}
		if meta["cpus"] != float64(4) || meta["memory_mib"] != float64(2048) || meta["disk_size_gb"] != float64(10) {
			t.Fatalf("unexpected failure ResultMetadata: %#v", meta)
		}
	})

	t.Run("fallback query failure preserves original resize error", func(t *testing.T) {
		h := newHarness(t, nil)
		rb := &resizeBackend{
			fakeBackend: h.backend,
			resizeErr:   errors.New("disk grow failed"),
			queryErr:    errors.New("query unavailable"),
		}
		h.executor.backend = rb

		job := apiclient.NewJob(uuid.NewString(), apiclient.JOBTYPE_RESIZE_BOX, apiclient.JOBSTATUS_IN_PROGRESS, "BOX", testBoxId, "2026-11-06T00:00:00Z")
		job.SetPayload(`{"diskSizeGb":20}`)
		h.executor.Execute(context.Background(), job)

		report := h.lastReport(t)
		assertFailedWith(t, report, "disk grow failed")
		if report.body.ResultMetadata != nil {
			t.Fatalf("expected nil ResultMetadata when fallback query fails, got %s", *report.body.ResultMetadata)
		}
	})
}
