/*
 * Copyright 2025 BoxLite AI (originally Daytona Platforms Inc.
 * SPDX-License-Identifier: AGPL-3.0
 */

package executor

import (
	"context"
	"encoding/json"
	"fmt"
	"log/slog"
	"os"
	"sync"
	"time"

	"go.opentelemetry.io/otel"
	"go.opentelemetry.io/otel/attribute"
	"go.opentelemetry.io/otel/codes"
	"go.opentelemetry.io/otel/propagation"
	"go.opentelemetry.io/otel/trace"

	apiclient "github.com/boxlite-ai/boxlite/libs/api-client-go"
	"github.com/boxlite-ai/runner/internal/metrics"
	runnerapiclient "github.com/boxlite-ai/runner/pkg/apiclient"
	"github.com/boxlite-ai/runner/pkg/backend"
	"github.com/boxlite-ai/runner/pkg/storage"
)

type ExecutorConfig struct {
	Backend   backend.BoxBackend
	Collector *metrics.Collector
	Logger    *slog.Logger
	// ArchiveStore and MigrateWorkDir are only needed for box migration. A
	// runner deployed without object-store credentials leaves ArchiveStore nil
	// and fails migration jobs explicitly instead of failing to start.
	ArchiveStore      storage.ArchiveStore
	MigrateWorkDir    string
	CheckpointWorkDir string
}

// Executor handles job execution
type Executor struct {
	log               *slog.Logger
	client            *apiclient.APIClient
	reportCtx         context.Context
	backend           backend.BoxBackend
	collector         *metrics.Collector
	archiveStore      storage.ArchiveStore
	migrateWorkDir    string
	checkpointWorkDir string
	operationMu       sync.Mutex
	boxOperations     map[string]*boxOperation
	secretFetcher     *secretFetcher
	jobcache          *jobCache
}

type boxOperation struct {
	mutex sync.Mutex
	users int
}

func (e *Executor) lockBox(id string) func() {
	e.operationMu.Lock()
	if e.boxOperations == nil {
		e.boxOperations = make(map[string]*boxOperation)
	}
	operation := e.boxOperations[id]
	if operation == nil {
		operation = &boxOperation{}
		e.boxOperations[id] = operation
	}
	operation.users++
	e.operationMu.Unlock()
	operation.mutex.Lock()
	return func() {
		operation.mutex.Unlock()
		e.operationMu.Lock()
		defer e.operationMu.Unlock()
		operation.users--
		if operation.users == 0 {
			delete(e.boxOperations, id)
		}
	}
}

// NewExecutor uses reportCtx for terminal callbacks until runner shutdown begins.
func NewExecutor(reportCtx context.Context, cfg *ExecutorConfig) (*Executor, error) {
	apiClient, err := runnerapiclient.GetApiClient()
	if err != nil {
		return nil, fmt.Errorf("failed to create API client: %w", err)
	}

	return &Executor{
		log:               cfg.Logger.With(slog.String("component", "executor")),
		client:            apiClient,
		reportCtx:         reportCtx,
		backend:           cfg.Backend,
		collector:         cfg.Collector,
		archiveStore:      cfg.ArchiveStore,
		migrateWorkDir:    cfg.MigrateWorkDir,
		checkpointWorkDir: cfg.CheckpointWorkDir,
		secretFetcher:     newSecretFetcher(os.Getenv("SECRET_SERVER_URL"), os.Getenv("BOXLITE_RUNNER_ATTESTOR")),
		jobcache:          newJobCache(defaultJobCacheTTL, defaultJobCacheCapacity, time.Now),
	}, nil
}

func (e *Executor) directJobCache() *jobCache {
	e.operationMu.Lock()
	defer e.operationMu.Unlock()
	if e.jobcache == nil {
		e.jobcache = newJobCache(defaultJobCacheTTL, defaultJobCacheCapacity, time.Now)
	}
	return e.jobcache
}

// AcceptDirectCreate atomically registers a direct CREATE_BOX and returns without waiting for native work.
// Like the poller, it refuses new work once shutdown has begun; the HTTP listener
// outlives intake, so the request context alone does not carry that signal.
func (e *Executor) AcceptDirectCreate(ctx context.Context, job *apiclient.Job) error {
	if e.reportCtx.Err() != nil {
		return ErrDirectCreateShuttingDown
	}
	ctx = context.WithoutCancel(ctx)
	cache := e.directJobCache()
	entry, isNew, err := cache.register(job.GetId())
	if err != nil {
		return err
	}
	if isNew {
		go e.execute(ctx, job, entry)
		return nil
	}

	done, result, reported := cache.snapshot(entry)
	if done && !reported {
		// The retry only reports the cached result; the payload's memory is
		// no longer needed once the job has finished executing.
		job.Payload = nil
		go e.retryDirectReport(ctx, job, entry, result)
	}
	return nil
}

func (e *Executor) retryDirectReport(ctx context.Context, job *apiclient.Job, entry *jobCacheEntry, result *jobResult) {
	// One report loop per entry: a duplicate accept racing a startup replay
	// must not send overlapping report attempts for the same result.
	if !e.directJobCache().beginReport(entry) {
		return
	}
	// The report lives on the executor's context like every other terminal
	// callback: an HTTP request that already returned, or a startup sequence
	// that has moved on, must not own the retry's lifetime.
	ctx = trace.ContextWithSpan(e.reportCtx, trace.SpanFromContext(e.extractTraceContext(ctx, job)))
	if err := e.updateJobStatus(ctx, job, result.status, result.resultMetadata, result.errorMessage); err != nil {
		e.log.ErrorContext(ctx, "Failed to retry direct job status", "job_id", job.GetId(), "error", err)
		e.directJobCache().abandonReport(entry)
		return
	}
	e.directJobCache().markReported(entry)
}

type startupRecoveryKey struct{}

// Recover executes a job listed as in progress on runner startup.
// The job may have run before the previous process exited, or it may be a
// direct dispatch the previous process accepted mid-flight. The replay
// registers through the same dedupe cache as the HTTP intake, so a job the
// intake already accepted (or reported) executes — and reports — exactly
// once; a cache at capacity falls back to the ordinary path rather than
// strand a mid-flight job.
func (e *Executor) Recover(ctx context.Context, job *apiclient.Job) {
	ctx = context.WithValue(ctx, startupRecoveryKey{}, true)
	cache := e.directJobCache()
	entry, isNew, err := cache.register(job.GetId())
	if err != nil {
		e.log.WarnContext(ctx, "Startup replay could not register in the direct cache", "job_id", job.GetId(), "error", err)
		go e.execute(ctx, job, nil)
		return
	}
	if !isNew {
		done, result, reported := cache.snapshot(entry)
		if done && !reported {
			job.Payload = nil
			go e.retryDirectReport(ctx, job, entry, result)
		}
		return
	}
	go e.execute(ctx, job, entry)
}

// Execute processes a job and updates its status.
func (e *Executor) Execute(ctx context.Context, job *apiclient.Job) {
	e.execute(ctx, job, nil)
}

func (e *Executor) execute(ctx context.Context, job *apiclient.Job, directEntry *jobCacheEntry) {
	if job.Type == apiclient.JOBTYPE_EXPORT_CHECKPOINT || job.Type == apiclient.JOBTYPE_UPLOAD_CHECKPOINT || job.Type == apiclient.JOBTYPE_IMPORT_CHECKPOINT {
		// Native export cancellation stops waiting, not capture. The accepted
		// job owns its files and BOX slot until native work actually returns.
		ctx = context.WithoutCancel(ctx)
	}
	// Extract trace context from job to continue distributed trace
	ctx = e.extractTraceContext(ctx, job)
	jobAttributes := []attribute.KeyValue{
		attribute.String("job.id", job.GetId()),
		attribute.String("job.type", string(job.GetType())),
	}
	if job.GetResourceType() == "BOX" {
		jobAttributes = append(jobAttributes, attribute.String("box_id", job.GetResourceId()))
	}
	tracer := otel.Tracer("runner")
	now := time.Now()
	startedAt, hasCreatedAt := jobWaitStartedAt(job.GetCreatedAt(), now)
	jobSpanOptions := []trace.SpanStartOption{trace.WithAttributes(jobAttributes...)}
	if hasCreatedAt {
		jobSpanOptions = append(jobSpanOptions, trace.WithTimestamp(startedAt))
	}
	ctx, jobSpan := tracer.Start(ctx, "job", jobSpanOptions...)
	defer jobSpan.End()
	if hasCreatedAt {
		_, waitSpan := tracer.Start(ctx, "job.wait", trace.WithTimestamp(startedAt), trace.WithAttributes(attribute.String("job.type", string(job.GetType()))))
		waitSpan.End(trace.WithTimestamp(now))
	}

	// Build log fields
	jobLog := e.log.With(
		slog.String("job_id", job.GetId()),
		slog.String("job_type", string(job.GetType())),
	)

	// Add resource info if present
	if resourceType := job.GetResourceType(); resourceType != "" {
		jobLog = jobLog.With(slog.String("resource_type", resourceType))
	}
	if resourceId := job.GetResourceId(); resourceId != "" {
		jobLog = jobLog.With(slog.String("resource_id", resourceId))
	}

	// Add trace info to logs if available
	if spanCtx := trace.SpanContextFromContext(ctx); spanCtx.IsValid() {
		jobLog = jobLog.With(
			slog.String("trace_id", spanCtx.TraceID().String()),
			slog.String("span_id", spanCtx.SpanID().String()),
		)
	}

	jobLog.InfoContext(ctx, "Executing job")

	// Execute the job based on type
	resultMetadata, err := e.executeJob(ctx, job)

	// Update job status
	status := apiclient.JOBSTATUS_COMPLETED
	var errorMessage *string
	if err != nil {
		status = apiclient.JOBSTATUS_FAILED
		errMsg := err.Error()
		errorMessage = &errMsg
		jobSpan.SetStatus(codes.Error, "job execution failed")
		jobLog.ErrorContext(ctx, "Job failed", "error", err)
	} else {
		jobLog.InfoContext(ctx, "Job completed successfully")
	}

	if directEntry != nil {
		e.directJobCache().complete(directEntry, &jobResult{
			status:         status,
			resultMetadata: resultMetadata,
			errorMessage:   errorMessage,
		})
	}

	if e.reportCtx.Err() != nil {
		return
	}
	// The primary report claims the entry's single report loop, the same
	// claim retryDirectReport uses: a duplicate accept that snapshots the
	// completed result while this report is in flight must not spawn an
	// overlapping report attempt for the same job.
	if directEntry != nil && !e.directJobCache().beginReport(directEntry) {
		return
	}
	reportCtx := trace.ContextWithSpan(e.reportCtx, trace.SpanFromContext(ctx))
	reportErr := e.updateJobStatus(reportCtx, job, status, resultMetadata, errorMessage)
	if reportErr != nil {
		if directEntry != nil {
			e.directJobCache().abandonReport(directEntry)
		}
		jobSpan.RecordError(reportErr)
		jobSpan.SetStatus(codes.Error, "update job status failed")
		jobLog.ErrorContext(ctx, "Failed to update job status", "error", reportErr)
	} else {
		if directEntry != nil {
			e.directJobCache().markReported(directEntry)
		}
		e.acknowledgeCheckpointUpload(ctx, job)
	}
}

// executeJob dispatches to the appropriate handler based on job type
func (e *Executor) executeJob(ctx context.Context, job *apiclient.Job) (any, error) {
	if job.ResourceType == "BOX" {
		unlock := e.lockBox(job.ResourceId)
		defer unlock()
	}
	// Create a span for the job execution
	tracer := otel.Tracer("runner")
	ctx, span := tracer.Start(ctx, fmt.Sprintf("execute_%s", job.GetType()),
		trace.WithAttributes(
			attribute.String("job.id", job.GetId()),
			attribute.String("job.type", string(job.GetType())),
			attribute.String("job.status", string(job.GetStatus())),
		),
	)
	defer span.End()

	// Add resource attributes if present
	if resourceType := job.GetResourceType(); resourceType != "" {
		span.SetAttributes(attribute.String("resource.type", resourceType))
	}
	if resourceId := job.GetResourceId(); resourceId != "" {
		span.SetAttributes(attribute.String("resource.id", resourceId))
	}

	// Dispatch to handler
	var resultMetadata any
	var err error
	switch job.GetType() {
	case apiclient.JOBTYPE_CREATE_BOX:
		resultMetadata, err = e.createBox(ctx, job)
	case apiclient.JOBTYPE_START_BOX:
		resultMetadata, err = e.startBox(ctx, job)
	case apiclient.JOBTYPE_STOP_BOX:
		resultMetadata, err = e.stopBox(ctx, job)
	case apiclient.JOBTYPE_DESTROY_BOX:
		resultMetadata, err = e.destroyBox(ctx, job)
	case apiclient.JOBTYPE_EXPORT_BOX:
		resultMetadata, err = e.exportBox(ctx, job)
	case apiclient.JOBTYPE_IMPORT_BOX:
		resultMetadata, err = e.importBox(ctx, job)
	case apiclient.JOBTYPE_ROLLBACK_EXPORT_BOX:
		resultMetadata, err = e.rollbackExportBox(ctx, job)
	case apiclient.JOBTYPE_ROLLBACK_IMPORT_BOX:
		resultMetadata, err = e.rollbackImportBox(ctx, job)
	case apiclient.JOBTYPE_DISCARD_EXPORTED_BOX:
		resultMetadata, err = e.discardExportedBox(ctx, job)
	case apiclient.JOBTYPE_EXPORT_CHECKPOINT:
		resultMetadata, err = e.exportCheckpoint(ctx, job)
	case apiclient.JOBTYPE_UPLOAD_CHECKPOINT:
		resultMetadata, err = e.uploadCheckpoint(ctx, job)
	case apiclient.JOBTYPE_IMPORT_CHECKPOINT:
		resultMetadata, err = e.importCheckpoint(ctx, job)
	default:
		err = fmt.Errorf("unknown job type: %s", job.GetType())
	}

	// Record error in span if present
	if err != nil {
		span.SetAttributes(attribute.Bool("error", true))
		span.SetStatus(codes.Error, "job execution failed")
	}

	return resultMetadata, err
}

// updateJobStatus reports job completion status to the API
func (e *Executor) updateJobStatus(ctx context.Context, job *apiclient.Job, status apiclient.JobStatus, resultMetadata any, errorMessage *string) error {
	// Create a span for the API call - otelhttp will create a child span for the HTTP request
	tracer := otel.Tracer("runner")
	ctx, span := tracer.Start(ctx, "update_job_status",
		trace.WithSpanKind(trace.SpanKindClient),
		trace.WithAttributes(
			attribute.String("job.id", job.GetId()),
			attribute.String("job.status", string(status)),
		),
	)
	defer span.End()

	updateStatus := apiclient.NewUpdateJobStatus(status)
	if errorMessage != nil {
		updateStatus.SetErrorMessage(*errorMessage)
	}

	// A completed CREATE_BOX reports the digest its image resolved to, so the
	// control plane can pin the build for this runner even when the box dies
	// before the BoxSync tick could carry the report. Read at report time, not
	// execution time: the pending report is the single source of truth. A tick
	// that delivered first clears it — the pin is already written and the
	// callback adds nothing — and a report retry after a failed callback
	// re-reads it while it is still owed.
	//
	// The digest rides the generated model's AdditionalProperties door. The
	// reportedImage field is a first-class optional property of the API's
	// UpdateJobStatus schema; the Go client is generated outside this repo, so
	// the typed field will materialize on its next regeneration — switch this
	// assignment and the wire-shape assertions in reported_image_test.go to
	// the typed getters at that point (the tests fail loudly, not silently).
	if status == apiclient.JOBSTATUS_COMPLETED && job.GetType() == apiclient.JOBTYPE_CREATE_BOX {
		if reporter, ok := e.backend.(backend.ImageDigestReporter); ok {
			if pulled, pending := reporter.PendingImageReport(job.GetResourceId()); pending && pulled.Digest != "" {
				updateStatus.AdditionalProperties = map[string]interface{}{
					"reportedImage": map[string]string{"digest": pulled.Digest},
				}
			}
		}
	}

	if resultMetadata != nil {
		resultMetadataJSON, err := json.Marshal(resultMetadata)
		if err != nil {
			return fmt.Errorf("failed to marshal result metadata: %w", err)
		}
		updateStatus.SetResultMetadata(string(resultMetadataJSON))
	}

	err := e.reportJobStatus(ctx, job, updateStatus)

	if err != nil {
		span.RecordError(err)
		span.SetAttributes(attribute.Bool("error", true))
		span.SetStatus(codes.Error, "update job status failed")
	}

	return err
}

func jobWaitStartedAt(createdAt string, now time.Time) (time.Time, bool) {
	startedAt, err := time.Parse(time.RFC3339Nano, createdAt)
	if err != nil || startedAt.After(now) {
		return time.Time{}, false
	}
	return startedAt, true
}

// parsePayload is a helper to parse job payload into a specific type
func (e *Executor) parsePayload(payload *string, target interface{}) error {
	if payload == nil || *payload == "" {
		return fmt.Errorf("payload is required")
	}

	if err := json.Unmarshal([]byte(*payload), target); err != nil {
		return fmt.Errorf("failed to unmarshal payload: %w", err)
	}

	return nil
}

// extractTraceContext extracts OpenTelemetry trace context from the job
// and returns a new context with the trace information to continue distributed tracing
func (e *Executor) extractTraceContext(ctx context.Context, job *apiclient.Job) context.Context {
	traceContext := job.GetTraceContext()
	if len(traceContext) == 0 {
		e.log.DebugContext(ctx, "no trace context in job", "job_id", job.GetId())
		return ctx
	}

	// Convert map[string]interface{} to map[string]string for propagation
	carrier := make(propagation.MapCarrier)
	for k, v := range traceContext {
		if strVal, ok := v.(string); ok {
			carrier[k] = strVal
		}
	}

	// Use W3C Trace Context propagator to extract trace info
	propagator := propagation.TraceContext{}
	ctx = propagator.Extract(ctx, carrier)

	// Log trace information if extracted successfully
	if spanCtx := trace.SpanContextFromContext(ctx); spanCtx.IsValid() {
		e.log.DebugContext(ctx, "extracted trace context from job",
			slog.String("job_id", job.GetId()),
			slog.String("trace_id", spanCtx.TraceID().String()),
			slog.String("span_id", spanCtx.SpanID().String()),
			slog.Bool("sampled", spanCtx.IsSampled()),
		)
	} else {
		e.log.WarnContext(ctx, "trace context present but invalid",
			slog.String("job_id", job.GetId()),
			slog.Any("trace_context", traceContext),
		)
	}

	return ctx
}
